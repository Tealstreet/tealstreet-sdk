import type { ExchangeLike } from '../../types';
import type { Market, Order, OrderFillEvent, Position } from '@tealstreet/safe-cex/src/types';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide } from '@tealstreet/safe-cex/src/types';
import {
  followCliStore,
  forgetCliExchange,
  heldCliOrders,
  heldCliSends,
  noteCliFill,
  noteCliStore,
  onCliCountsProven,
  resetCliLedgers,
  symbolsWithUnprovenFills,
  trackCliExchange,
  unprovenCliFills,
  writeCliLedger,
} from './ledger';
import { setCliEnforcedRiskHost } from './host';

let ops: {
  op: string;
  asOf?: number;
  before?: { orders: Order[] };
  positions?: { net: number | null };
  held?: string[];
}[] = [];

/** What the fake crate leaves in the ledger: `holdUnlisted` reserves each row that left, `currentList` lets go. */
let sends: { sendId: string; symbol: string; side: string; venueOrderIds: string[]; clientIds: string[] }[] = [];
let refuseSteps: string | undefined;
let hedged = false;

vi.mock('./policy', () => ({
  EMPTY_RESERVATIONS: { sends: [], journals: [] },
  isHedgedTrade: () => hedged,
  isWorkingOpeningRow: (row: Order) => row.status === 'open',
  legPositions: (positions: readonly Position[]) => {
    const net = positions.reduce((sum, p) => sum + p.contracts, 0);
    return { legs: { net, long: net, short: 0 } };
  },
  reservationOp: (_state: unknown, op: (typeof ops)[number]) => {
    if (refuseSteps) throw new Error(refuseSteps);
    ops.push(op);
    if (op.op === 'holdUnlisted')
      for (const row of op.before!.orders)
        if (!sends.some((r) => r.sendId === row.id))
          sends.push({ sendId: row.id, symbol: row.symbol, side: row.side, venueOrderIds: [row.id], clientIds: [] });
    if (op.op === 'currentList' && op.positions!.net !== null)
      sends = sends.filter((r) => !op.held!.includes(r.sendId));
    return { sends: [...sends], journals: [] };
  },
}));

const ACCOUNT = 'main';
const MARKET = { symbol: 'BTCUSDT', contractSize: 1, isInverse: false } as Market;

let contracts: number;
let readPositions: ReturnType<typeof vi.fn>;
let exchange: ExchangeLike;

const buyFills = (amount: number) =>
  noteCliFill(ACCOUNT, exchange, {
    symbol: MARKET.symbol,
    side: OrderSide.Buy,
    price: 60_000,
    amount,
    orderId: 'v1',
  } as unknown as OrderFillEvent);
const unproven = () => unprovenCliFills(ACCOUNT, exchange);

beforeEach(() => {
  vi.useFakeTimers();
  contracts = 1;
  ops = [];
  sends = [];
  refuseSteps = undefined;
  hedged = false;
  readPositions = vi.fn(async () => ({ open: [], skipped: [] }));
  exchange = {
    name: 'binance',
    capabilities: { freshPositions: true },
    refreshAccountOrders: vi.fn(async () => undefined),
    readPositions,
    store: {
      markets: [MARKET],
      orders: [],
      loaded: { orders: true, positions: true, positionsComplete: true },
      get positions() {
        return [{ symbol: MARKET.symbol, contracts }];
      },
    },
  } as unknown as ExchangeLike;
  trackCliExchange(ACCOUNT, exchange);
});

afterEach(() => {
  onCliCountsProven(undefined);
  resetCliLedgers();
  vi.useRealTimers();
});

describe('a fill that states no price (TEAL-1448)', () => {
  const row = { id: 'v1', symbol: MARKET.symbol, side: OrderSide.Buy, status: 'open', price: 60_000 } as Order;
  const fillOf = (amount: number) =>
    noteCliFill(ACCOUNT, exchange, {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      price: 0,
      amount,
      orderId: 'v1',
    } as unknown as OrderFillEvent);
  const recorded = () =>
    ops.filter((op) => op.op === 'recordFill').map((op) => (op as never as { event: object }).event);
  /** The store of a venue whose fills come in coins, on an inverse market of 100 USD a contract. */
  const inverse = (name: string, store: object = {}) => {
    exchange = {
      ...exchange,
      name,
      store: {
        orders: [],
        loaded: exchange.store!.loaded,
        markets: [{ ...MARKET, contractSize: 100, isInverse: true }],
        get positions() {
          return [{ symbol: MARKET.symbol, contracts }];
        },
        ...store,
      },
    } as unknown as ExchangeLike;
    trackCliExchange(ACCOUNT, exchange);
  };
  const venues = ['okx', 'kucoin', 'blofin', 'mexc'];

  it.each(venues)('keeps its size on an inverse %s market until the position is read', async (name) => {
    inverse(name, { orders: [row], tickers: [{ symbol: MARKET.symbol, mark: 50_000, last: 40_000 }] });
    // the row leaves with its fill, and still sizes it
    exchange.store!.orders = [];
    fillOf(1_000 / 60_000);
    expect(recorded()).toEqual([expect.objectContaining({ nativeSize: expect.closeTo(10, 9), price: 0 })]);
    contracts = 11;
    expect(unproven()).toEqual([MARKET.symbol]); // a move does not prove a size that is not certain
    await vi.advanceTimersByTimeAsync(1_500);
    expect(readPositions).toHaveBeenCalledTimes(1);
    expect(unproven()).toEqual([]);
  });

  it.each([
    [{ mark: 50_000, last: 40_000 }, 50_000],
    [{ mark: 0, last: 40_000 }, 40_000],
  ])('is sized by %o where no row says a price', (ticker, by) => {
    inverse('okx', { tickers: [{ symbol: MARKET.symbol, ...ticker }] });
    fillOf(1_000 / by);
    expect(recorded()).toEqual([expect.objectContaining({ nativeSize: expect.closeTo(10, 9), price: 0 })]);
  });

  it.each(venues)('has the position read at once on %s where nothing sizes it', async (name) => {
    inverse(name);
    fillOf(1);
    expect(recorded()).toEqual([expect.objectContaining({ nativeSize: 0, price: 0 })]);
    expect(unproven()).toEqual([MARKET.symbol]);
    await vi.advanceTimersByTimeAsync(1);
    expect(readPositions).toHaveBeenCalledTimes(1);
    expect(unproven()).toEqual([]);
  });

  it('reads once for several fills nothing sizes, one that has a stand-in first', async () => {
    inverse('okx', { orders: [row] });
    fillOf(1);
    exchange.store!.orders = [];
    await vi.advanceTimersByTimeAsync(10);
    fillOf(1);
    fillOf(1);
    expect(readPositions).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(readPositions).toHaveBeenCalledTimes(1);
  });

  it.each(['kucoin', 'mexc'].flatMap((name) => [0, -5_000, 5_000].map((ahead) => [name, ahead] as const)))(
    'is settled on %s by a read asked for after it, the engine clock %i ms ahead',
    (name, ahead) => {
      let readAt: number | undefined;
      inverse(name, { tickers: [{ symbol: MARKET.symbol, mark: 50_000, last: 50_000 }] });
      Object.assign(exchange, {
        capabilities: {},
        engineTime: () => Date.now() + ahead,
        getHealth: () => ({ positionsRequestedAt: readAt }),
      });
      fillOf(1_000 / 50_000);
      const heardAt = Date.now();
      const heard = heardAt + ahead;
      for (const [size, asked, open] of [
        [11, undefined, true],
        [0.5, heard - 5, true],
        [0.5, heard, true],
        [0.5, heard + 5, false],
      ] as const) {
        contracts = size;
        readAt = asked;
        expect(unproven()).toEqual(open ? [MARKET.symbol] : []);
      }
      // the ledger's own times stay on this process's clock
      expect(ops).toContainEqual(expect.objectContaining({ op: 'currentList', read: true, held: [], asOf: heardAt }));
    },
  );

  it('books a hedge close on its own side though its order leaves with it', () => {
    hedged = true;
    exchange.store!.orders = [{ ...row, reduceOnly: true }];
    trackCliExchange(ACCOUNT, exchange);
    exchange.store!.orders = [];
    fillOf(2);
    expect(recorded()).toEqual([expect.objectContaining({ leg: 'short', nativeSize: 2 })]);
  });

  it('counts in full on a linear market, which needs no price', () => {
    fillOf(2);
    expect(recorded()).toEqual([expect.objectContaining({ nativeSize: 2, price: 0 })]);
    contracts = 3;
    expect(unproven()).toEqual([]);
  });
});

describe('a counted order that leaves the list', () => {
  const row = (id: string) => ({ id, symbol: MARKET.symbol, side: OrderSide.Buy, status: 'open' }) as Order;
  const counted = (id: string) => ({
    sendId: `send-${id}`,
    symbol: MARKET.symbol,
    side: OrderSide.Buy,
    venueOrderIds: [id],
    clientIds: [],
    readAfter: 0,
  });
  const show = (...orders: Order[]) => {
    (exchange.store as { orders: Order[] }).orders = orders;
    followCliStore(ACCOUNT, exchange);
  };
  const reads = () => ops.filter(({ op }) => op === 'applyVenueRead').length;
  /** The orders rest long enough for the reads after their answers to have stopped. */
  const rest = async (...ids: string[]) => {
    sends = ids.map(counted);
    writeCliLedger(ACCOUNT, { sends: [...sends], journals: [] } as never);
    show(...ids.map(row));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(readPositions).not.toHaveBeenCalled();
  };

  it.each([
    ['is removed', () => show()],
    ['shows as cancelled', () => show({ ...row('v1'), status: 'canceled' } as Order)],
  ])('is read for at once when it %s, with no other order to ask', async (_name, leave) => {
    await rest('v1');
    leave();
    await vi.advanceTimersByTimeAsync(1_400);
    expect(readPositions).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(200);
    expect(reads()).toBe(1);
  });

  it('is read for soon, though an earlier read is waiting its longer turn', async () => {
    await rest('v1', 'v2');
    show(row('v2'));
    // the reads for v1 prove nothing here, so they back off
    await vi.advanceTimersByTimeAsync(60_000);
    const before = reads();
    show();
    await vi.advanceTimersByTimeAsync(1_600);
    expect(reads()).toBe(before + 1);
  });

  it('is read for when it was filled, not cancelled, and the read holds the position it made', async () => {
    await rest('v1');
    contracts = 2;
    show();
    await vi.advanceTimersByTimeAsync(1_600);
    expect(reads()).toBe(1);
    expect(ops.find(({ op }) => op === 'applyVenueRead')).toMatchObject({
      read: { orders: [], positions: { net: 2 } },
    });
  });

  it('that keeps coming and going brings no read forward while reads fail', async () => {
    await rest('v1');
    readPositions.mockRejectedValue(new Error('refused'));
    // gone for 2 s, back for half a second, for two minutes
    for (let i = 0; i < 48; i++) {
      show();
      await vi.advanceTimersByTimeAsync(2_000);
      show(row('v1'));
      await vi.advanceTimersByTimeAsync(500);
    }
    expect(readPositions.mock.calls.length).toBeGreaterThanOrEqual(3);
    expect(readPositions.mock.calls.length).toBeLessThanOrEqual(8);
  });

  it('starts no read when an order nobody counts leaves', async () => {
    await rest('v1');
    show(row('v1'), row('other'));
    show(row('v1'));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(readPositions).not.toHaveBeenCalled();
  });
});

describe('fills the position is not yet seen to hold (TEAL-1150)', () => {
  it('ends when the position moves by all of them, and not by part', () => {
    buyFills(1);
    buyFills(2);
    expect(unproven()).toEqual(['BTCUSDT']);
    contracts = 2;
    expect(unproven()).toEqual(['BTCUSDT']);
    contracts = 4;
    expect(unproven()).toEqual([]);
  });

  it('a look at them settles nothing: only the maintainer forgets a proven fill', () => {
    buyFills(1);
    contracts = 2;
    expect(symbolsWithUnprovenFills(ACCOUNT, exchange)).toEqual([]);
    contracts = 1;
    expect(symbolsWithUnprovenFills(ACCOUNT, exchange)).toEqual(['BTCUSDT']);
    contracts = 2;
    expect(unproven()).toEqual([]);
    contracts = 1;
    expect(symbolsWithUnprovenFills(ACCOUNT, exchange)).toEqual([]);
  });

  it('ends when the side closes', () => {
    buyFills(1);
    contracts = 0;
    expect(unproven()).toEqual([]);
  });

  it('a fill heard after its frame waits for a read asked for after it, then tells the maintainer', async () => {
    const proven = vi.fn();
    onCliCountsProven(proven);
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_400);
    expect(unproven()).toEqual(['BTCUSDT']);
    await vi.advanceTimersByTimeAsync(200);
    expect(readPositions).toHaveBeenCalledTimes(1);
    expect(unproven()).toEqual([]);
    expect(proven).toHaveBeenCalledWith(ACCOUNT);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(readPositions).toHaveBeenCalledTimes(1);
  });

  it('a fill heard while the read runs is not proven by it', async () => {
    let answer: (() => void) | undefined;
    readPositions.mockImplementationOnce(() => new Promise<void>((resolve) => (answer = resolve)));
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_600);
    buyFills(1);
    answer?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(unproven()).toEqual(['BTCUSDT']);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(unproven()).toEqual([]);
  });

  it('time alone and a failed read prove nothing', async () => {
    readPositions.mockRejectedValue(new Error('down'));
    buyFills(1);
    await vi.advanceTimersByTimeAsync(300_000);
    expect(readPositions.mock.calls.length).toBeGreaterThan(3);
    expect(unproven()).toEqual(['BTCUSDT']);
  });
});

describe('an out-of-date positions list (TEAL-1099)', () => {
  const loaded = () => exchange.store!.loaded as { positionsStale?: boolean; positionsComplete?: boolean };
  const look = () => noteCliStore(ACCOUNT, exchange);
  const list = (stale: boolean) => {
    loaded().positionsStale = stale;
    look();
  };
  const named = (name: string) => ops.filter((op) => op.op === name);
  const closes = (count: number) => Object.assign(exchange.store!, { socketHealth: { privateCloseCountTotal: count } });

  it('a move across the gap proves no fill heard after it began, only the first current list does the rest', () => {
    look();
    list(true);
    buyFills(1);
    contracts = 2;
    list(false);
    expect(unproven()).toEqual(['BTCUSDT']);
    contracts = 3;
    expect(unproven()).toEqual([]);
  });

  it('the first current list proves a fill heard before the gap, and tells the maintainer', () => {
    const proven = vi.fn();
    onCliCountsProven(proven);
    buyFills(1);
    vi.advanceTimersByTime(10);
    list(true);
    contracts = 5;
    expect(unproven()).toEqual(['BTCUSDT']);
    expect(proven).not.toHaveBeenCalled();
    list(false);
    expect(proven).toHaveBeenCalledWith(ACCOUNT);
    expect(unproven()).toEqual([]);
  });

  it('a leg the current list leaves out stays unproven until a list shows it', () => {
    buyFills(1);
    vi.advanceTimersByTime(10);
    list(true);
    contracts = 0;
    loaded().positionsComplete = false;
    list(false);
    expect(unproven()).toEqual(['BTCUSDT']);
    loaded().positionsComplete = true;
    look();
    expect(unproven()).toEqual([]);
  });

  it('sees a drop that came and went between two looks', () => {
    closes(1);
    look();
    writeCliLedger(ACCOUNT, { sends: [], journals: [] });
    look();
    expect(named('positionsGap')).toHaveLength(0);
    closes(2);
    look();
    expect(named('positionsGap')).toHaveLength(1);
    look();
    expect(named('positionsGap')).toHaveLength(1);
  });

  it('holds only rows that leave during a gap', () => {
    const row = { id: 'e1', symbol: MARKET.symbol, amount: 1, remaining: 1 } as Order;
    const store = exchange.store!;
    store.orders = [row];
    look();
    store.orders = [];
    look();
    expect(named('holdUnlisted')).toHaveLength(0);
    store.orders = [row];
    look();
    loaded().positionsStale = true;
    store.orders = [];
    look();
    expect(named('holdUnlisted').map((op) => op.before?.orders)).toEqual([[row]]);
    look();
    expect(named('holdUnlisted')).toHaveLength(1);
  });

  it('holds a row that left in a drop no look saw', () => {
    const row = { id: 'e1', symbol: MARKET.symbol, amount: 1, remaining: 1 } as Order;
    exchange.store!.orders = [row];
    closes(1);
    look();
    exchange.store!.orders = [];
    closes(2);
    look();
    expect(named('holdUnlisted').map((op) => op.before?.orders)).toEqual([[row]]);
  });

  it('keeps a row whose market is not loaded yet for the next look', () => {
    const row = { id: 'e1', symbol: MARKET.symbol, amount: 1, remaining: 1 } as Order;
    const store = exchange.store!;
    store.orders = [row];
    look();
    loaded().positionsStale = true;
    store.orders = [];
    store.markets = [];
    look();
    expect(named('holdUnlisted')).toHaveLength(0);
    store.markets = [MARKET];
    look();
    expect(named('holdUnlisted').map((op) => op.before?.orders)).toEqual([[row]]);
  });

  it('ignores the answer to a read sent before the list was current again', async () => {
    let answer: (() => void) | undefined;
    readPositions.mockImplementationOnce(() => new Promise<void>((resolve) => (answer = resolve)));
    look();
    list(true);
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_600);
    expect(readPositions).toHaveBeenCalledTimes(1);
    list(false);
    answer?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(named('applyVenueRead')).toHaveLength(0);
    expect(unproven()).toEqual(['BTCUSDT']);
    // the next one was asked for with the list current
    await vi.advanceTimersByTimeAsync(5_000);
    expect(named('applyVenueRead')).toHaveLength(1);
    expect(unproven()).toEqual([]);
  });

  it('ignores a read that skipped the symbol, or that leaves the list out of date', async () => {
    readPositions.mockResolvedValueOnce({ open: [], skipped: [MARKET.symbol] });
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_600);
    expect(named('applyVenueRead')).toHaveLength(0);
    list(true);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(readPositions.mock.calls.length).toBeGreaterThan(1);
    expect(named('applyVenueRead')).toHaveLength(0);
  });

  it('looks at every store update, and stops with the ledgers', () => {
    let onUpdate = () => {};
    const unsubscribe = vi.fn();
    const other = {
      ...exchange,
      store: { ...exchange.store, subscribe: (listener: () => void) => ((onUpdate = listener), unsubscribe) },
    } as unknown as ExchangeLike;
    trackCliExchange('other', other);
    writeCliLedger('other', { sends: [], journals: [] });
    Object.assign(other.store!, { loaded: { positions: true, positionsStale: true } });
    onUpdate();
    expect(named('positionsGap')).toHaveLength(1);
    resetCliLedgers();
    expect(unsubscribe).toHaveBeenCalledTimes(1);
  });
});

describe('an order held through a lost connection is told (TEAL-1099)', () => {
  const report = vi.fn();
  const row = { id: 'e1', symbol: MARKET.symbol, side: OrderSide.Buy, amount: 1, remaining: 1 } as Order;
  let enabled: boolean;
  const store = () => exchange.store as { orders: Order[]; loaded: Record<string, boolean>; [key: string]: unknown };
  const look = () => followCliStore(ACCOUNT, exchange);
  const drop = () => {
    store().loaded.positionsStale = true;
    look();
  };
  const relist = (complete = true) => {
    Object.assign(store().loaded, { positionsStale: false, positionsComplete: complete });
    look();
  };

  beforeEach(() => {
    enabled = true;
    report.mockReset();
    setCliEnforcedRiskHost({
      readSettings: () => ({ status: 'known', settings: { enabled }, plannedStops: {} }) as never,
      accountOf: () => ACCOUNT,
      report,
    });
    store().orders = [row];
    contracts = 0;
    look();
  });
  afterEach(() => setCliEnforcedRiskHost(undefined));

  it('says so once, over any number of reconnects, and once when it ends', () => {
    drop();
    store().orders = [];
    look();
    expect(report).not.toHaveBeenCalled();
    vi.advanceTimersByTime(3_000);
    expect(report).toHaveBeenCalledTimes(1);
    expect(report.mock.calls[0][0]).toContain('main: a BTCUSDT long order disappeared');
    expect(heldCliOrders(ACCOUNT)).toMatchObject([{ symbol: 'BTCUSDT', side: 'long' }]);
    // current, but the list says nothing about this trade: still held, and nothing new to say
    for (let i = 0; i < 3; i++) {
      relist(false);
      vi.advanceTimersByTime(5_000);
      drop();
      vi.advanceTimersByTime(5_000);
    }
    expect(heldCliSends(ACCOUNT)).toEqual(['e1']);
    expect(report).toHaveBeenCalledTimes(1);
    relist();
    expect(report).toHaveBeenCalledTimes(2);
    expect(report.mock.calls[1][0]).toBe('main: the missing BTCUSDT long order is settled and no longer held.');
    expect(heldCliOrders(ACCOUNT)).toEqual([]);
    vi.advanceTimersByTime(60_000);
    expect(report).toHaveBeenCalledTimes(2);
  });

  it('says nothing for a short reconnect, whether the list is unchanged or settles at once', () => {
    drop();
    relist();
    drop();
    store().orders = [];
    look();
    vi.advanceTimersByTime(1_000);
    relist();
    vi.advanceTimersByTime(60_000);
    expect(report).not.toHaveBeenCalled();
  });

  it('says nothing while the orders are only being loaded, or with the mode off', () => {
    drop();
    store().loaded.orders = false;
    store().orders = [];
    look();
    vi.advanceTimersByTime(10_000);
    look();
    expect(report).not.toHaveBeenCalled();
    enabled = false;
    store().loaded.orders = true;
    look();
    expect(report).not.toHaveBeenCalled();
  });

  it('holds a send that was counted before its row left, and lets it go with the list', () => {
    sends = [{ sendId: 'cli-send:1', symbol: row.symbol, side: row.side, venueOrderIds: ['e1'], clientIds: [] }];
    writeCliLedger(ACCOUNT, { sends, journals: [] } as never);
    drop();
    store().orders = [];
    look();
    expect(heldCliSends(ACCOUNT)).toContain('cli-send:1');
    relist();
    expect(heldCliSends(ACCOUNT)).toEqual([]);
    expect(sends).toEqual([]);
  });

  /** The stream drops and the store starts over: both lists are loading, and the resting order is on neither. */
  const loading = () => {
    writeCliLedger(ACCOUNT, { sends, journals: [] } as never);
    Object.assign(store().loaded, { orders: false, positions: false, positionsComplete: false });
    store().orders = [];
    look();
  };
  const positionsArrive = () => {
    Object.assign(store().loaded, { positions: true, positionsComplete: true });
    look();
  };
  const ordersArrive = (orders: Order[]) => {
    store().orders = orders;
    store().loaded.orders = true;
    look();
  };
  const counted = () => sends.map((r) => r.sendId);

  describe.each([
    { name: 'already counted', before: 'cli-send:1' },
    { name: 'known only from the list', before: undefined },
  ])('an order $name keeps counting until both lists are current', ({ before }) => {
    const id = before ?? 'e1';
    beforeEach(() => {
      if (before) sends = [{ sendId: id, symbol: row.symbol, side: row.side, venueOrderIds: ['e1'], clientIds: [] }];
    });

    it.each(['positions', 'orders'])('with the %s first, and the orders list really empty', (first) => {
      loading();
      expect(counted()).toContain(id);
      if (first === 'positions') positionsArrive();
      else ordersArrive([]);
      expect(counted()).toContain(id);
      vi.advanceTimersByTime(10);
      look();
      expect(counted()).toContain(id);
      if (first === 'positions') ordersArrive([]);
      else positionsArrive();
      expect(counted()).toEqual([]);
    });

    it('and a list that is loaded but out of date is not current', () => {
      store().loaded.ordersStale = true;
      loading();
      positionsArrive();
      ordersArrive([]);
      expect(counted()).toContain(id);
      // nothing is called missing before the orders list is read
      expect(heldCliSends(ACCOUNT)).toEqual([]);
      store().loaded.ordersStale = false;
      look();
      expect(counted()).toEqual([]);
    });
  });

  it('an orders list that goes out of date alone lets nothing go', () => {
    store().loaded.ordersStale = true;
    store().orders = [];
    look();
    expect(counted()).toEqual(['e1']);
    expect(ops.some((op) => op.op === 'positionsGap')).toBe(false);
    store().loaded.ordersStale = false;
    look();
    expect(counted()).toEqual([]);
  });

  it('a venue read releases nothing while the orders are loading', async () => {
    sends = [{ sendId: 'cli-send:1', symbol: row.symbol, side: row.side, venueOrderIds: ['e1'], clientIds: [] }];
    loading();
    positionsArrive();
    buyFills(1);
    await vi.advanceTimersByTimeAsync(1_600);
    expect(readPositions).toHaveBeenCalledTimes(1);
    expect(ops.some((op) => op.op === 'applyVenueRead')).toBe(false);
  });

  it('counts the orders in both lines where more than one is held', () => {
    store().orders = [row, { ...row, id: 'e2' }];
    look();
    drop();
    store().orders = [];
    look();
    vi.advanceTimersByTime(3_000);
    expect(report.mock.calls[0][0]).toContain('main: 2 BTCUSDT long orders disappeared');
    expect(report.mock.calls[0][0]).toContain('They still count toward');
    relist();
    expect(report.mock.calls[1][0]).toBe('main: the missing BTCUSDT long orders are settled and no longer held.');
  });

  it('a refused step is told once and never thrown into a listener, and is taken again', () => {
    writeCliLedger(ACCOUNT, { sends: [], journals: [] });
    refuseSteps = 'bad wire';
    expect(() => {
      drop();
      look();
      buyFills(1);
    }).toThrow('bad wire'); // the fill's own step: `noteCliEnforcedRiskFill` prints it
    expect(report).toHaveBeenCalledTimes(1);
    expect(report.mock.calls[0][0]).toContain('could not follow the orders and positions of main: bad wire');
    expect(() => trackCliExchange(ACCOUNT, exchange)).not.toThrow();
    expect(() => noteCliStore(ACCOUNT, exchange)).toThrow('bad wire');
    refuseSteps = undefined;
    look();
    expect(ops.filter((op) => op.op === 'positionsGap')).toHaveLength(1);
  });

  it('stops watching a closed connection, and treats the next one as a gap', () => {
    const unsubscribe = vi.fn();
    const first = {
      ...exchange,
      store: { ...exchange.store, subscribe: () => unsubscribe },
    } as unknown as ExchangeLike;
    trackCliExchange('other', first);
    writeCliLedger('other', { sends: [], journals: [] });
    forgetCliExchange(first);
    expect(unsubscribe).toHaveBeenCalledTimes(1);
    ops = [];
    trackCliExchange('other', exchange);
    expect(ops.some((op) => op.op === 'positionsGap')).toBe(true);
  });
});
