import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { SpikeAction, SpikeActionResult } from './engine';
import type { SpikeExecutorDeps, SpikeOrders } from './execute';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createSpikeExecutor } from './execute';

const market = {
  symbol: 'BTCUSDT',
  precision: { amount: 0.1, price: 0.5 },
  contractSize: 1,
  limits: { amount: { min: 0.1 } },
};
const long = {
  id: 'BTCUSDT:long',
  symbol: 'BTCUSDT',
  side: 'long',
  contracts: 1,
  extra: { contractsNative: 1 },
  market,
};
const stop = { id: 'sl-1', symbol: 'BTCUSDT', side: 'sell', type: 'stop_market', status: 'open', reduceOnly: true };

const open = (over: Partial<SpikeAction> = {}) =>
  ({ kind: 'open', symbol: 'BTCUSDT', side: 'buy', size: 1, execution: { style: 'market' }, ...over }) as SpikeAction;
const close = (over: Partial<SpikeAction> = {}) =>
  open({ kind: 'close', positionSide: 'long', side: 'sell', ...over } as Partial<SpikeAction>);
const limit = { style: 'limit', price: 100, restMs: 60_000 } as const;
const chase = { style: 'chase' } as const;
const fill = (orderId: string, qty: number) => ({
  orderId,
  qty,
  price: 100,
  symbol: 'BTCUSDT',
  side: 'buy',
  timestamp: 1,
});
const unknown = () => Object.assign(new Error('timed out'), { outcome: 'unknown' });
const refused = () => Object.assign(new Error('Insufficient margin'), { outcome: 'rejected' });

/** Hyperliquid drops an entry's attached stop when the entry is cancelled partly filled. */
const hyperliquid = (over: Overrides = {}, store: object = {}) => {
  const fills = { now: 0.2 };
  const log: string[] = [];
  const row = { id: 'o1', symbol: 'BTCUSDT', side: 'buy', type: 'limit', status: 'open' };
  const h = setup(
    {
      limit: vi.fn(async () => ({ ids: ['o1'], sent: 1, stopLoss: 90 })),
      stop: vi.fn(async (_s, _side, _p, amount) => {
        log.push(`stop ${amount}`);
        return [`s${log.length}`];
      }),
      cancel: vi.fn(async (orders) => void log.push(`cancel ${orders.map((o: { id: string }) => o.id)}`)),
      readOrderFills: vi.fn(async () => (fills.now ? [fill('o1', fills.now)] : [])),
      ...over,
    },
    { orders: [row], ...store },
  );
  h.exchange.name = 'hyperliquid';
  const expire = async () => {
    void h.send(open({ execution: limit }));
    await pass(1_000);
    void h.cancel({ kind: 'placement', action: 1, clientOrderIds: [], orderIds: ['o1'] });
  };
  return { ...h, fills, log, row, expire };
};

type Overrides = Partial<Record<keyof SpikeExecutorDeps | keyof SpikeOrders, unknown>>;

const setup = (over: Overrides = {}, store: object = {}) => {
  const listeners = new Set<(event: object) => void>();
  const exchange = {
    name: 'bybit',
    isDisposed: false,
    store: {
      orders: [] as object[],
      positions: [long],
      marketsBySymbol: { BTCUSDT: market },
      loaded: { positions: true, positionsComplete: true },
      ...store,
    },
    emitter: {
      on: (_: string, listener: (event: object) => void) => listeners.add(listener),
      off: (_: string, listener: (event: object) => void) => listeners.delete(listener),
    },
  };
  const deps = {
    market: vi.fn(async () => ({ ids: ['o1'], sent: 1 })),
    limit: vi.fn(async () => ({ ids: ['o1'], sent: 1 })),
    stop: vi.fn(async () => ['s1']),
    startChase: vi.fn(async () => 'started'),
    stopChase: vi.fn(() => true),
    refusal: vi.fn(),
    closeRefusal: vi.fn(),
    describeError: (error: Error & { outcome?: string }) => ({
      reason: error.message,
      mayHaveTakenEffect: error.outcome !== 'rejected',
    }),
    cancel: vi.fn(async () => undefined),
    readOrderFills: vi.fn(async () => [fill('o1', 1)]),
    awaitCancelSettled: vi.fn(async (_: unknown, __: unknown, order: object) => ({ kind: 'cancelled', latest: order })),
    ...over,
  };
  const answers: SpikeActionResult[] = [];
  const waits: unknown[] = [];
  const executor = createSpikeExecutor(
    exchange as unknown as Exchange,
    deps as unknown as SpikeOrders,
    (_, result, wait) => {
      answers.push(result);
      if (wait) waits.push(wait);
    },
    deps as unknown as Partial<SpikeExecutorDeps>,
  );
  return {
    exchange,
    deps,
    answers,
    waits,
    executor,
    complete: (event: object) => [...listeners].forEach((listener) => listener(event)),
    listeners,
    send: (action: SpikeAction, id = 1) =>
      executor.send({ step: 'send', id, ruleId: 'r1', firingId: 'f1', account: 'Main', action }),
    cancel: (target: object, id = 1) =>
      executor.cancel({ step: 'cancel', id, ruleId: 'r1', firingId: 'f1', target } as never),
  };
};

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());
const pass = (ms: number) => vi.advanceTimersByTimeAsync(ms);

it('releases the watch of a chase’s start once, when the chase is unknown, over or left behind', async () => {
  for (const how of ['unconfirmed', 'complete', 'dispose', 'refused'] as const) {
    let events = { onUnconfirmed: () => undefined as void };
    const releaseChase = vi.fn();
    const startChase = vi.fn(async (_action: unknown, _job: string, given: typeof events) => {
      events = given;
      if (how === 'refused') throw refused();
      return 'claimed';
    });
    const { send, complete, executor } = setup({ startChase, releaseChase });
    void send(close({ execution: chase }));
    await pass(0);
    const job = startChase.mock.calls[0][1];
    if (how !== 'refused') expect(releaseChase).not.toHaveBeenCalled();
    if (how === 'unconfirmed') events.onUnconfirmed();
    if (how === 'complete') complete({ clientId: job, filled: 1 });
    executor.dispose();
    expect(releaseChase).toHaveBeenCalledExactlyOnceWith(job);
  }
});

it('holds a filled part’s stop and its confirmation as one write', async () => {
  let writing = 0;
  const seen: number[] = [];
  const trackWrites = async (run: () => Promise<unknown>) => {
    writing += 1;
    try {
      return await run();
    } finally {
      writing -= 1;
    }
  };
  const { expire, answers } = hyperliquid({ trackWrites, stop: vi.fn(async () => (seen.push(writing), ['s1'])) });
  await expire();
  await pass(20_000);
  expect(seen[0]).toBeGreaterThan(0);
  expect(writing).toBe(0);
  expect(answers.at(-1)).toMatchObject({ kind: 'ended', filled: 0.2 });
});

describe('a market order', () => {
  it('answers with its proven fill', async () => {
    const { send, deps, answers } = setup();
    void send(open());
    await pass(1_000);
    expect(deps.market).toHaveBeenCalledExactlyOnceWith(open(), 'r1');
    expect(answers).toEqual([{ kind: 'placed', orderIds: ['o1'], sent: 1, filled: 1 }]);
  });

  it('answers with the size the max loss gate let through', async () => {
    const { send, answers } = setup({
      market: vi.fn(async () => ({ ids: ['o1'], sent: 0.4 })),
      readOrderFills: vi.fn(async () => [fill('o1', 0.4)]),
    });
    void send(open());
    await pass(1_000);
    expect(answers).toMatchObject([{ kind: 'placed', sent: 0.4, filled: 0.4 }]);
  });

  it('reports a part only once later reads agree on it', async () => {
    const { send, answers } = setup({ readOrderFills: vi.fn(async () => [fill('o1', 0.3)]) });
    void send(open());
    await pass(1_500);
    expect(answers).toEqual([]);
    await pass(10_000);
    expect(answers).toMatchObject([{ kind: 'placed', sent: 1, filled: 0.3 }]);
  });

  it.each([
    ['the venue has no fill history', undefined],
    ['no fill ever shows', []],
  ])('never assumes a fill when %s', async (_, fills) => {
    const { send, answers } = setup({ readOrderFills: vi.fn(async () => fills) });
    void send(open());
    await pass(29_000);
    expect(answers).toEqual([{ kind: 'placed', orderIds: ['o1'], sent: 1 }]);
  });

  it.each([
    // [exchange, market, sent, price, what its fill of the whole order reports]
    ['bybit', { contractSize: undefined }, 2, 50_000, 2],
    ['kucoin', { contractSize: 0.01 }, 2, 50_000, 0.02],
    ['bybitinverse', { contractSize: undefined, isInverse: true }, 1_000, 50_000, 1_000],
    ['bitgetinverse', { contractSize: undefined, isInverse: true }, 1_000, 50_000, 1_000],
    ['binanceinverse', { contractSize: 100, isInverse: true }, 10, 50_000, 10],
    ['okx', { contractSize: 100, isInverse: true }, 10, 50_000, 0.02],
  ])('counts whole and part fills in contracts on %s: %o', async (name, terms, sent, price, qty) => {
    const contract = { ...market, precision: { amount: 1, price: 0.5 }, ...terms };
    for (const share of [1, 0.5]) {
      const h = setup(
        {
          limit: vi.fn(async () => ({ ids: ['o1'], sent })),
          readOrderFills: vi.fn(async () => [{ ...fill('o1', qty * share), price }]),
        },
        { marketsBySymbol: { BTCUSDT: contract }, orders: [{ id: 'o1', symbol: 'BTCUSDT', status: 'canceled' }] },
      );
      h.exchange.name = name;
      void h.send(open({ size: sent, execution: limit }));
      await pass(3_000);
      expect(h.answers.at(-1)).toEqual({ kind: 'ended', filled: expect.closeTo(sent * share, 9) });
    }
  });

  describe.each([
    ['okx', 100, 10, 0.02],
    ['bybitinverse', undefined, 1_000, 1_000],
  ])('an inverse fill without a usable price on %s', (name, contractSize, sent, qty) => {
    const contract = { ...market, precision: { amount: 1, price: 0.5 }, contractSize, isInverse: true };
    const priced = (orderId: string, size: number, price: unknown) => ({ ...fill(orderId, size), price });
    const run = async (price: unknown, ids: string[], action: SpikeAction, status = 'open') => {
      const rows = ids.map((id) => ({ id, symbol: 'BTCUSDT', status }));
      const h = setup(
        {
          market: vi.fn(async () => ({ ids, sent })),
          limit: vi.fn(async () => ({ ids, sent })),
          // only the last order's fill has the bad price
          readOrderFills: vi.fn(async (_: unknown, { id }: { id: string }) => [
            priced(id, qty / ids.length, id === ids.at(-1) ? price : 50_000),
          ]),
        },
        { marketsBySymbol: { BTCUSDT: contract }, orders: rows },
      );
      h.exchange.name = name;
      void h.send(action);
      return h;
    };

    it.each([[0], [undefined], [NaN], [Infinity]])('is unknown, whole or in one of two orders: %s', async (price) => {
      const whole = await run(price, ['o1'], open({ size: sent }), 'closed');
      await pass(29_000);
      expect(whole.answers).toEqual([{ kind: 'placed', orderIds: ['o1'], sent }]);

      for (const ids of [['o1'], ['o1', 'o2']]) {
        const h = await run(price, ids, open({ size: sent, execution: limit }));
        await pass(1_000);
        void h.cancel({ kind: 'placement', action: 1, clientOrderIds: [], orderIds: ids });
        await pass(5_000);
        expect(h.answers.at(-1)).toEqual({ kind: 'unknown' });
      }
    });

    it('is counted once each order has a price', async () => {
      const h = await run(50_000, ['o1', 'o2'], open({ size: sent, execution: limit }));
      await pass(1_000);
      void h.cancel({ kind: 'placement', action: 1, clientOrderIds: [], orderIds: ['o1', 'o2'] });
      await pass(5_000);
      expect(h.answers.at(-1)).toEqual({ kind: 'ended', filled: sent });
    });
  });

  it('tells a refusal from an outcome nobody confirmed', async () => {
    for (const [error, kind] of [
      [refused(), 'refused'],
      [unknown(), 'unknown'],
    ] as const) {
      const { send, answers } = setup({ market: vi.fn(async () => Promise.reject(error)) });
      await send(open());
      expect(answers).toMatchObject([{ kind }]);
    }
  });

  it('calls an answer without an order id unknown', async () => {
    const { send, answers } = setup({ market: vi.fn(async () => ({ ids: [], sent: 1 })) });
    await send(open());
    expect(answers).toEqual([{ kind: 'unknown' }]);
  });
});

describe('a close', () => {
  it('leaves the stop until the fill is whole and the position is gone', async () => {
    const { send, deps, answers, exchange } = setup({}, { orders: [stop] });
    void send(close());
    await pass(3_000);
    expect(answers).toMatchObject([{ filled: 1 }]);
    expect(deps.cancel).not.toHaveBeenCalled();
    exchange.store.positions = [];
    await pass(1_000);
    expect(deps.cancel).toHaveBeenCalledWith([stop]);
  });

  it.each([
    ['a part of the fill is proven', [fill('o1', 0.5)], 1],
    ['no fill is proven', undefined, 1],
    ['only part of the position is closed', [fill('o1', 0.5)], 0.5],
  ])('keeps the stop when %s', async (_, fills, size) => {
    const { send, deps, exchange } = setup({ readOrderFills: vi.fn(async () => fills) }, { orders: [stop] });
    void send(close({ size }));
    exchange.store.positions = [];
    // the leg was read before the send, so an empty list afterwards is what a flat account shows
    await pass(60_000);
    expect(deps.cancel).not.toHaveBeenCalled();
  });

  const gone = { positions: [] };
  const flatRow = { positions: [{ ...long, contracts: 0, notional: 0 }] };
  const partial = { positions: true, positionsComplete: false };
  it.each([
    ['a partial list has no row for it', { ...gone, loaded: partial }],
    ['the list names it as missing', { ...gone, loaded: partial, positionsCompleteExcept: ['BTCUSDT'] }],
    [
      'an out-of-date list has no row for it',
      { ...gone, loaded: { ...partial, positionsComplete: true, positionsStale: true } },
    ],
    [
      'an out-of-date list shows it flat',
      { ...flatRow, loaded: { ...partial, positionsComplete: true, positionsStale: true } },
    ],
    ['the list is not loaded', { ...gone, loaded: { positions: false } }],
  ])('keeps the stop while %s, and drops it once a current list proves it flat', async (_, after) => {
    const { send, deps, exchange } = setup({}, { orders: [stop] });
    void send(close());
    await pass(1_000);
    Object.assign(exchange.store, after);
    await pass(5_000);
    expect(deps.cancel).not.toHaveBeenCalled();
    Object.assign(exchange.store, gone, { loaded: { positions: true, positionsComplete: true } });
    await pass(1_000);
    expect(deps.cancel).toHaveBeenCalledWith([stop]);
  });

  it('keeps the stop and says so when no list proves the side flat in time', async () => {
    const { send, deps, exchange } = setup({}, { orders: [stop] });
    const told = vi.fn();
    void send(close()).then(told);
    Object.assign(exchange.store, gone, { loaded: partial });
    await pass(9_000);
    expect(told).not.toHaveBeenCalled();
    await pass(51_000);
    expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'unproven', mayOpen: false });
    expect(deps.cancel).not.toHaveBeenCalled();
  });

  it.each([
    ['a current list proved the side flat', { positions: [] }],
    ['the venue ended the stop itself', { ...gone, loaded: partial, orders: [{ ...stop, status: 'canceled' }] }],
    ['a current list no longer has the stop', { ...gone, loaded: { ...partial, orders: true }, orders: [] }],
  ])('says nothing of stops when %s', async (_, after) => {
    const { send, exchange } = setup({}, { orders: [stop] });
    const told = vi.fn();
    void send(close()).then(told);
    await pass(0);
    Object.assign(exchange.store, after);
    await pass(60_000);
    expect(told).toHaveBeenCalledExactlyOnceWith(undefined);
  });

  it.each([
    ['not loaded', { orders: false }],
    ['out of date', { orders: true, ordersStale: true }],
  ])('counts a stop as still there when it is missing from a list that is %s', async (_, orders) => {
    const { send, deps, exchange } = setup({}, { orders: [stop] });
    const told = vi.fn();
    void send(close()).then(told);
    await pass(0);
    Object.assign(exchange.store, gone, { loaded: { ...partial, ...orders }, orders: [] });
    await pass(60_000);
    expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'unproven', mayOpen: false });
    expect(deps.cancel).not.toHaveBeenCalled();
  });

  it('says the position is still open when the list shows it after the close filled', async () => {
    const { send, deps } = setup({}, { orders: [{ ...stop, reduceOnly: false }] });
    const told = vi.fn();
    void send(close()).then(told);
    await pass(60_000);
    expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'open', mayOpen: true });
    expect(deps.cancel).not.toHaveBeenCalled();
  });

  describe('when cancelling the stops of a flat side fails', () => {
    const flat = { positions: [], loaded: { positions: true, positionsComplete: true, orders: true } };
    /** `reads`: what each fresh read of the orders shows; none, where the exchange cannot be asked. */
    const failing = (error: () => Error | undefined, reads?: object[][]) => {
      const log: string[] = [];
      const cancel = vi.fn(async () => {
        log.push('cancel');
        const thrown = error();
        if (thrown) throw thrown;
      });
      const awaitCancelSettled = vi.fn(async () => ({ kind: 'stillOpen' }));
      const h = setup({ cancel, awaitCancelSettled }, { orders: [stop] });
      const covered = new Set<string>();
      if (reads)
        Object.assign(h.exchange, {
          requestOrdersRead: vi.fn(async () => {
            log.push('read');
            const token = `t${covered.size}`;
            h.exchange.store.orders = reads[Math.min(covered.size, reads.length - 1)];
            covered.add(token);
            return token;
          }),
        });
      if (reads)
        Object.assign(h.exchange.store, { hasOrdersReadCover: (_: string, token: string) => covered.has(token) });
      const told = vi.fn();
      void h.send(close()).then(told);
      const run = async () => {
        await pass(0);
        Object.assign(h.exchange.store, flat);
        await pass(90_000);
      };
      return { ...h, log, told, run };
    };

    it('reads the orders again before its one more try, then says why they stay', async () => {
      const { log, told, run } = failing(refused, [[stop]]);
      await run();
      expect(log).toEqual(['cancel', 'read', 'cancel', 'read']);
      expect(told).toHaveBeenCalledExactlyOnceWith({
        cause: 'refused',
        reason: 'Insufficient margin',
        mayOpen: false,
      });
    });

    it.each([
      ['never answered', unknown],
      ['accepted, with the stop still listed', () => undefined],
    ])('says it is not confirmed when the cancel was %s', async (_, error) => {
      const { log, told, run } = failing(error, [[stop]]);
      await run();
      expect(log).toEqual(['cancel', 'read', 'cancel', 'read']);
      expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'unconfirmed', mayOpen: false });
    });

    it('is done, and silent, once the read shows the stop gone', async () => {
      const { log, told, run } = failing(unknown, [[]]);
      await run();
      expect(log).toEqual(['cancel', 'read']);
      expect(told).toHaveBeenCalledExactlyOnceWith(undefined);
    });

    it('never tries again where the orders cannot be read again', async () => {
      const { log, told, run } = failing(refused);
      await run();
      expect(log).toEqual(['cancel']);
      expect(told).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ cause: 'refused' }));
    });

    it('leaves the stop when the side is open again by then', async () => {
      const h = failing(refused, [[stop]]);
      h.deps.cancel.mockImplementation(async () => {
        h.log.push('cancel');
        h.exchange.store.positions = [long];
        throw refused();
      });
      await h.run();
      expect(h.log).toEqual(['cancel', 'read']);
      expect(h.told).toHaveBeenCalledExactlyOnceWith({ cause: 'open', mayOpen: false });
    });
  });

  describe('in hedge mode, with a long and a short open', () => {
    const short = { ...long, id: 'BTCUSDT:short', side: 'short' };
    const row = (id: string, side: string, over: object = {}) => ({ ...stop, id, side, ...over });
    const longStop = row('long-stop', 'sell');
    const shortStop = row('short-stop', 'buy');
    /** Stop orders that open: a sell adds to the short, a buy to the long. */
    const plain = { reduceOnly: false };
    const shortEntry = row('short-entry', 'sell', plain);
    const longEntry = row('long-entry', 'buy', plain);
    const hedged = { options: { isHedged: true } };
    const complete = { positions: true, positionsComplete: true, orders: true };

    const run = async (side: 'long' | 'short', orders: object[], store: object = hedged) => {
      const h = setup({}, { orders, positions: [long, short], loaded: complete, ...store });
      const told = vi.fn();
      void h.send(close({ positionSide: side, side: side === 'long' ? 'sell' : 'buy' })).then(told);
      await pass(1_000);
      h.exchange.store.positions = [side === 'long' ? short : long];
      await pass(60_000);
      return { told, cancelled: h.deps.cancel.mock.calls.flatMap(([rows]: any) => rows.map((o: any) => o.id)) };
    };

    it.each([
      ['long', 'long-stop'],
      ['short', 'short-stop'],
    ] as const)('closing the %s drops only its own stop, and says the entry was kept', async (side, own) => {
      const { told, cancelled } = await run(side, [longStop, shortStop, shortEntry, longEntry]);
      expect(cancelled).toEqual([own]);
      expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'sideUnknown', mayOpen: true });
    });

    it('believes the position the exchange names on each order, and has nothing to say', async () => {
      const named = [
        row('long-stop', 'sell', { ...plain, positionSide: 'long' }),
        row('short-entry', 'sell', { ...plain, positionSide: 'short' }),
      ];
      const { told, cancelled } = await run('long', named);
      expect(cancelled).toEqual(['long-stop']);
      expect(told).toHaveBeenCalledExactlyOnceWith(undefined);
    });

    it('knows the mode from the market’s own positions where the account does not say', async () => {
      const rows = [long, short].map((position) => ({ ...position, positionMode: 'hedged' }));
      const { cancelled } = await run('long', [longStop, shortEntry], { positions: rows });
      expect(cancelled).toEqual(['long-stop']);
    });

    it('waits for the position to show closed before it says so of an order it kept', async () => {
      const h = setup({}, { orders: [shortEntry], positions: [long, short], loaded: complete, ...hedged });
      const told = vi.fn();
      void h.send(close()).then(told);
      await pass(60_000);
      expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'open', mayOpen: true });
      expect(h.deps.cancel).not.toHaveBeenCalled();
    });

    it('is silent about an order that ended meanwhile', async () => {
      const h = setup({}, { orders: [shortEntry], positions: [long, short], loaded: complete, ...hedged });
      const told = vi.fn();
      void h.send(close()).then(told);
      await pass(1_000);
      Object.assign(h.exchange.store, { positions: [short], orders: [{ ...shortEntry, status: 'closed' }] });
      await pass(60_000);
      expect(told).toHaveBeenCalledExactlyOnceWith(undefined);
    });

    it.each([
      ['refused', refused, { cause: 'refused', reason: 'Insufficient margin' }],
      ['unconfirmed', unknown, { cause: 'unconfirmed' }],
    ])('names the kept order too when its own cancel was %s', async (_, error, said) => {
      const h = setup(
        { cancel: vi.fn(async () => Promise.reject(error())) },
        { orders: [longStop, shortEntry], positions: [long, short], loaded: complete, ...hedged },
      );
      const told = vi.fn();
      void h.send(close()).then(told);
      await pass(1_000);
      h.exchange.store.positions = [short];
      await pass(60_000);
      expect(told).toHaveBeenCalledExactlyOnceWith({ ...said, mayOpen: true, keptUnknown: true });
    });
  });

  describe('with one position on the market', () => {
    const plainStop = { ...stop, id: 'plain-stop', reduceOnly: false };
    const run = async (position: object, orders: object[], store: object = {}) => {
      const h = setup(
        {},
        { orders, positions: [position], loaded: { positions: true, positionsComplete: true, orders: true }, ...store },
      );
      const told = vi.fn();
      void h.send(close()).then(told);
      await pass(1_000);
      h.exchange.store.positions = [];
      await pass(60_000);
      return { told, cancelled: h.deps.cancel.mock.calls.flatMap(([rows]: any) => rows.map((o: any) => o.id)) };
    };

    it('drops every stop of a position known to be one-way', async () => {
      const { told, cancelled } = await run({ ...long, positionMode: 'oneway' }, [stop, plainStop], {
        options: { isHedged: false },
      });
      expect(cancelled).toEqual(['sl-1', 'plain-stop']);
      expect(told).toHaveBeenCalledExactlyOnceWith(undefined);
    });

    it('takes an unknown mode for no proof: a plain stop stays, and that is told', async () => {
      // the account's flag reads false before the mode is known
      const { told, cancelled } = await run(long, [stop, plainStop], { options: { isHedged: false } });
      expect(cancelled).toEqual(['sl-1']);
      expect(told).toHaveBeenCalledExactlyOnceWith({ cause: 'sideUnknown', mayOpen: true });
    });

    it('believes the position an order names while the mode is unknown', async () => {
      const named = { ...plainStop, positionSide: 'long' };
      const other = { ...plainStop, id: 'other', positionSide: 'short' };
      const { told, cancelled } = await run(long, [named, other]);
      expect(cancelled).toEqual(['plain-stop']);
      expect(told).toHaveBeenCalledExactlyOnceWith(undefined);
    });
  });

  it('hands over what it would leave behind with the answer, before the wait', async () => {
    const { send, waits } = setup({}, { orders: [stop] });
    void send(close());
    await pass(1_000);
    expect(waits).toEqual([
      {
        firingId: 'f1',
        orderIds: ['sl-1'],
        message: expect.objectContaining({ key: 'trade.spike-trigger-stops-kept-unproven' }),
        close: { symbol: 'BTCUSDT', positionSide: 'long', unknownIds: [], openingIds: [] },
      },
    ]);
  });

  it('says nothing of stops once its host is gone', async () => {
    const { send, exchange, executor } = setup({}, { orders: [stop] });
    const told = vi.fn();
    void send(close()).then(told);
    Object.assign(exchange.store, gone, { loaded: partial });
    await pass(5_000);
    executor.dispose();
    await pass(60_000);
    expect(told).toHaveBeenCalledExactlyOnceWith('interrupted');
  });

  it.each([
    ['names only another market as missing', { ...gone, loaded: partial, positionsCompleteExcept: ['NEW-PERP'] }],
    ['shows it at zero', flatRow],
  ])('drops the stop when a current list %s', async (_, after) => {
    const { send, deps, exchange } = setup({}, { orders: [stop] });
    void send(close());
    await pass(1_000);
    Object.assign(exchange.store, after);
    await pass(2_000);
    expect(deps.cancel).toHaveBeenCalledWith([stop]);
  });

  it('is refused on a side locked since the firing was planned', async () => {
    const { send, deps, answers } = setup({ closeRefusal: vi.fn(() => 'The position is locked') });
    await send(close());
    expect(answers).toEqual([{ kind: 'refused', reason: 'The position is locked' }]);
    expect(deps.market).not.toHaveBeenCalled();
  });

  it('is refused when the position is gone', async () => {
    const { send, deps, answers } = setup({}, { positions: [] });
    await send(close());
    expect(answers).toMatchObject([{ kind: 'refused' }]);
    expect(deps.market).not.toHaveBeenCalled();
  });
});

describe('a limit', () => {
  it('rests as good-till-cancel at the measured price, then ends when it fills', async () => {
    const row = { id: 'o1', symbol: 'BTCUSDT', status: 'open' };
    const { send, deps, answers, exchange } = setup({}, { orders: [row] });
    void send(open({ execution: limit }));
    await pass(5_000);
    expect(deps.limit).toHaveBeenCalledExactlyOnceWith(open({ execution: limit }), 100);
    expect(answers).toEqual([{ kind: 'placed', orderIds: ['o1'], sent: 1 }]);
    exchange.store.orders = [];
    await pass(2_000);
    expect(answers[1]).toEqual({ kind: 'ended', filled: 1 });
  });

  it('does not take a missing row for an ended order', async () => {
    const { send, answers } = setup({ readOrderFills: vi.fn(async () => [fill('o1', 0.2)]) });
    void send(open({ execution: limit }));
    await pass(20_000);
    expect(answers).toHaveLength(1);
  });

  it('is cancelled by its own id and answers with what filled', async () => {
    const row = { id: 'o1', symbol: 'BTCUSDT', status: 'open' };
    const other = { id: 'o2', symbol: 'BTCUSDT', status: 'open' };
    const { send, cancel, deps, answers } = setup(
      { readOrderFills: vi.fn(async () => [fill('o1', 0.2)]) },
      { orders: [row, other] },
    );
    void send(open({ execution: limit }));
    await pass(1_000);
    void cancel({ kind: 'placement', action: 1, clientOrderIds: [], orderIds: ['o1'] });
    await pass(3_000);
    expect(deps.cancel).toHaveBeenCalledWith([row]);
    expect(answers[1]).toEqual({ kind: 'ended', filled: 0.2 });
    await pass(10_000);
    expect(answers).toHaveLength(2);
  });

  it.each([
    ['the cancel is refused and the order still shows', { cancel: vi.fn(async () => Promise.reject(refused())) }],
    ['the order still shows open', { awaitCancelSettled: vi.fn(async () => ({ kind: 'stillOpen' })) }],
    ['its fills cannot be read', { readOrderFills: vi.fn(async () => undefined) }],
  ])('is unknown when %s', async (_, over) => {
    const { send, cancel, answers } = setup(
      { readOrderFills: vi.fn(async () => [fill('o1', 0.2)]), ...over },
      { orders: [{ id: 'o1', symbol: 'BTCUSDT', status: 'open' }] },
    );
    void send(open({ execution: limit }));
    await pass(1_000);
    void cancel({ kind: 'placement', action: 1, clientOrderIds: [], orderIds: ['o1'] });
    await pass(3_000);
    expect(answers[1]).toEqual({ kind: 'unknown' });
  });
});

describe('a chase', () => {
  const started = async (over: Overrides = {}) => {
    const run = setup(over);
    void run.send(close({ execution: chase }));
    await pass(0);
    const job = vi.mocked(run.deps.startChase as SpikeOrders['startChase']).mock.calls[0]![1];
    return { ...run, job };
  };

  it('ends on its own completion, not another chase’s', async () => {
    const { answers, complete, job, listeners } = await started();
    expect(answers).toEqual([{ kind: 'chaseStarted', job, sent: 1 }]);
    complete({ clientId: 'other', filled: 1 });
    expect(answers).toHaveLength(1);
    complete({ clientId: job, filled: 0.7 });
    expect(answers[1]).toMatchObject({ kind: 'ended', filled: 0.7 });
    expect(listeners.size).toBe(0);
  });

  it('is unknown when the engine never shows it', async () => {
    const startChase: SpikeOrders['startChase'] = async (_action, _job, { onUnconfirmed }) => {
      setTimeout(onUnconfirmed, 15_000);
      return 'claimed';
    };
    const { answers } = await started({ startChase: vi.fn(startChase) });
    expect(answers).toEqual([]);
    await pass(15_000);
    expect(answers).toEqual([{ kind: 'unknown' }]);
  });

  it('is refused, with nothing left listening, when it cannot start', async () => {
    const { answers, listeners } = await started({ startChase: vi.fn(async () => Promise.reject(refused())) });
    expect(answers).toEqual([{ kind: 'refused', reason: 'Insufficient margin' }]);
    expect(listeners.size).toBe(0);
  });

  it('is stopped by its own job, and unknown when it cannot be told apart', async () => {
    const { cancel, deps, job, answers } = await started();
    await cancel({ kind: 'chase', action: 1, job });
    expect(deps.stopChase).toHaveBeenCalledWith(job);
    expect(answers).toHaveLength(1);
    vi.mocked(deps.stopChase).mockReturnValue(false);
    await cancel({ kind: 'chase', action: 1, job });
    expect(answers.at(-1)).toEqual({ kind: 'unknown' });
  });

  it('never opens a position', async () => {
    const { send, deps, answers } = setup();
    await send(open({ execution: chase }));
    expect(deps.startChase).not.toHaveBeenCalled();
    expect(answers).toMatchObject([{ kind: 'refused' }]);
  });
});

it('answers nothing once disposed', async () => {
  const { send, executor, answers } = setup();
  void send(open());
  executor.dispose();
  await pass(30_000);
  expect(answers).toEqual([]);
});

describe('a partly filled opening limit on Hyperliquid', () => {
  it('gets a reduce-only stop at its own stop price for what filled, then is cancelled', async () => {
    const { expire, deps, log, answers } = hyperliquid();
    await expire();
    await pass(3_000);
    expect(deps.stop).toHaveBeenCalledWith('BTCUSDT', 'sell', 90, 0.2);
    expect(log).toEqual(['stop 0.2', 'cancel o1']);
    expect(answers[1]).toEqual({ kind: 'ended', filled: 0.2 });
  });

  it('stays open when the stop is refused, and says so', async () => {
    const { expire, answers, deps } = hyperliquid({
      stop: vi.fn(async () => Promise.reject(refused())),
    });
    await expire();
    await pass(3_000);
    expect(deps.cancel).not.toHaveBeenCalled();
    expect(answers[1]).toEqual({ kind: 'kept', filled: 0.2, reason: 'Insufficient margin' });
  });

  it('stays open when the stop is never confirmed, or the position never shows', async () => {
    const cases: [Overrides, object][] = [
      [{ stop: vi.fn(async () => []) }, {}],
      [{}, { positions: [] }],
    ];
    for (const [over, store] of cases) {
      const { expire, answers, deps } = hyperliquid(over, store);
      await expire();
      await pass(8_000);
      expect(deps.cancel).not.toHaveBeenCalled();
      expect(answers[1]).toMatchObject({ kind: 'kept', filled: 0.2 });
    }
  });

  it('takes a stop answered without an id once its order shows', async () => {
    const { expire, exchange, log, answers, row } = hyperliquid({ stop: vi.fn(async () => []) });
    await expire();
    await pass(100);
    exchange.store.orders = [
      row,
      { id: 's9', symbol: 'BTCUSDT', side: 'sell', type: 'stop_market', status: 'open', price: 90, amount: 0.2 },
    ];
    await pass(4_000);
    expect(log).toEqual(['cancel o1']);
    expect(answers[1]).toEqual({ kind: 'ended', filled: 0.2 });
  });

  it('covers what filled while the stop was being placed before it cancels', async () => {
    const h = hyperliquid({
      stop: vi.fn(async (_s, _side, _p, amount) => {
        h.log.push(`stop ${amount.toFixed(1)}`);
        h.fills.now = 0.5;
        return [`s${h.log.length}`];
      }),
    });
    await h.expire();
    await pass(3_000);
    expect(h.log).toEqual(['stop 0.2', 'stop 0.3', 'cancel o1']);
    expect(h.answers[1]).toEqual({ kind: 'ended', filled: 0.5 });
  });

  it.each([
    ['covers', undefined],
    ['reports', refused()],
  ])('%s what filled while the cancel was on its way', async (_, refusal) => {
    const h = hyperliquid({
      stop: vi.fn(async (_s, _side, _p, amount) => {
        h.log.push(`stop ${amount.toFixed(1)}`);
        if (h.log.length > 2 && refusal) throw refusal;
        return ['s1'];
      }),
      cancel: vi.fn(async () => {
        h.log.push('cancel');
        h.fills.now = 0.6;
      }),
    });
    await h.expire();
    await pass(4_000);
    expect(h.log).toEqual(['stop 0.2', 'cancel', 'stop 0.4']);
    expect(h.answers[1]).toMatchObject({ kind: 'ended', filled: 0.6 });
    const { unprotected } = h.answers[1] as { unprotected?: number };
    if (refusal) expect(unprotected).toBeCloseTo(0.4);
    else expect(unprotected).toBeUndefined();
  });

  it('is cancelled at once when nothing filled or it carried no stop', async () => {
    const empty = hyperliquid();
    empty.fills.now = 0;
    await empty.expire();
    await pass(3_000);
    const bare = hyperliquid({ limit: vi.fn(async () => ({ ids: ['o1'], sent: 1 })) });
    await bare.expire();
    await pass(3_000);
    for (const { log } of [empty, bare]) expect(log).toEqual(['cancel o1']);
  });

  it('is not cancelled while what filled cannot be read', async () => {
    const { expire, log, answers } = hyperliquid({ readOrderFills: vi.fn(async () => undefined) });
    await expire();
    await pass(3_000);
    expect(log).toEqual([]);
    expect(answers[1]).toMatchObject({ kind: 'unknown' });
  });

  it('drops the separate stop once it filled whole and its own stop shows', async () => {
    const own = {
      id: 'own',
      symbol: 'BTCUSDT',
      side: 'sell',
      type: 'stop_market',
      status: 'open',
      price: 90,
      amount: 1,
    };
    const h = hyperliquid({
      cancel: vi.fn(async (orders) => {
        h.log.push(`cancel ${orders.map((o: { id: string }) => o.id)}`);
        if (h.fills.now === 1) return;
        h.fills.now = 1;
        h.exchange.store.orders = [own, { ...own, id: 's1', amount: 0.2 }];
      }),
    });
    await h.expire();
    await pass(5_000);
    expect(h.log).toEqual(['stop 0.2', 'cancel o1', 'cancel s1']);
    expect(h.answers[1]).toEqual({ kind: 'ended', filled: 1 });
  });
});
