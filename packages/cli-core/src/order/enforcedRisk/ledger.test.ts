import type { ExchangeLike } from '../../types';
import type { Market, Order, OrderFillEvent, Position } from '@tealstreet/safe-cex/src/types';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide } from '@tealstreet/safe-cex/src/types';
import {
  noteCliFill,
  noteCliStore,
  onCliCountsProven,
  resetCliLedgers,
  trackCliExchange,
  unprovenCliFills,
  writeCliLedger,
} from './ledger';

let ops: { op: string; asOf?: number; before?: { orders: Order[] } }[] = [];

vi.mock('./policy', () => ({
  EMPTY_RESERVATIONS: { sends: [], journals: [] },
  isHedgedTrade: () => false,
  isWorkingOpeningRow: () => false,
  legPositions: (positions: readonly Position[]) => {
    const net = positions.reduce((sum, p) => sum + p.contracts, 0);
    return { legs: { net, long: net, short: 0 } };
  },
  reservationOp: (_state: unknown, op: (typeof ops)[number]) => {
    ops.push(op);
    return { sends: [], journals: [] };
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
  readPositions = vi.fn(async () => ({ open: [], skipped: [] }));
  exchange = {
    name: 'binance',
    capabilities: { freshPositions: true },
    refreshAccountOrders: vi.fn(async () => undefined),
    readPositions,
    store: {
      markets: [MARKET],
      orders: [],
      loaded: { positions: true, positionsComplete: true },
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
