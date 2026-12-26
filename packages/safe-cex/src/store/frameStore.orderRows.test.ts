import type { Order } from '../generated/Order';
import type { Market } from '../types';

import { dequal } from 'dequal';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { nativeStoreFrame } from '../__tests__/cutover/nativeFixture';
import { OrderRejectReason } from '../generated/OrderRejectReason';
import { OrderSide } from '../generated/OrderSide';
import { OrderStatus } from '../generated/OrderStatus';
import { OrderStopScope } from '../generated/OrderStopScope';
import { OrderStopTriggerType } from '../generated/OrderStopTriggerType';
import { OrderTimeInForce } from '../generated/OrderTimeInForce';
import { OrderType } from '../generated/OrderType';
import { FrameApplyError, FrameStore } from './frameStore';
import { OrderFrameReader, readManagedOrderFrame, readOrderFrame } from './orderFrames';

// TEAL-388: an account re-sends its whole ORDERS table whenever any order changes, and the
// mobile profile spent 9.9% of the JS thread re-decoding every order's text each time.
const SYMBOLS = ['BTCUSDT', 'ETHUSDT'];

const order = (i: number, patch: Partial<Order> = {}): Order => ({
  id: `torture-9f2c-order-${i}`,
  clientOrderId: `torture-9f2c-client-${i}`,
  symbol: 'BTCUSDT',
  status: OrderStatus.Open,
  type: OrderType.Limit,
  side: i % 2 ? OrderSide.Sell : OrderSide.Buy,
  price: 100 + i,
  amount: 1,
  filled: 0,
  remaining: 1,
  reduceOnly: false,
  timeInForce: OrderTimeInForce.PostOnly,
  lastUpdate: 1,
  ...patch,
});
const market = (symbol: string): Market => ({
  reduceOnlyMarket: false,
  id: `native-${symbol}`,
  symbol,
  base: symbol.slice(0, 3),
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 100 }, leverage: { min: 1, max: 50 } },
  contractSize: 1,
});
const census = (count: number) => Array.from({ length: count }, (_, i) => order(i));
const ordersFrame = (orders: Order[]) => new Frame(nativeStoreFrame({ orders }, SYMBOLS));
/** What a reader with no memory of earlier frames decodes. */
const fresh = (frame: Frame) => readManagedOrderFrame(readOrderFrame(frame, { markets: [] }) ?? [], {});
/** Every order string a frame decodes goes through `Frame.string`. */
const textReads = () => vi.spyOn(Frame.prototype, 'string');

afterEach(() => {
  vi.restoreAllMocks();
});

const TRIGGERS = [OrderStopTriggerType.MarkPrice, OrderStopTriggerType.LastPrice, OrderStopTriggerType.IndexPrice];
const EXTRAS: NonNullable<Order['extra']>[] = [
  { remainingNative: 3 },
  { filledInPlacementUnits: 4, remainingNotional: 300 },
  { conditionalOrderPrice: 101, stopScope: OrderStopScope.Position },
  { stopScope: OrderStopScope.Standalone, rejectReason: OrderRejectReason.PostOnly },
];
/** One edit per field the ORDERS section carries: each changes only that field's bytes. */
const COLUMN_EDITS: [string, Partial<Order>][] = [
  ['price', { price: 999 }],
  ['amount', { amount: 2 }],
  ['filled', { filled: 0.5 }],
  ['remaining', { remaining: 0.5 }],
  ['lastUpdate', { lastUpdate: 2 }],
  ['takeProfit', { takeProfit: 110 }],
  ['stopLoss', { stopLoss: 90 }],
  ['remainingNative', { extra: { remainingNative: 3 } }],
  ['filledInPlacementUnits', { extra: { filledInPlacementUnits: 4 } }],
  ['remainingNotional', { extra: { remainingNotional: 300 } }],
  ['conditionalOrderPrice', { extra: { conditionalOrderPrice: 101 } }],
  ['status', { status: OrderStatus.Canceled }],
  ['type', { type: OrderType.Market }],
  ['side', { side: OrderSide.Buy }],
  ['reduceOnly', { reduceOnly: true }],
  ['close', { close: true }],
  ['timeInForce', { timeInForce: OrderTimeInForce.GoodTillCancel }],
  ['triggerType', { triggerType: OrderStopTriggerType.LastPrice }],
  ['rejectReason', { extra: { rejectReason: OrderRejectReason.InsufficientBalance } }],
  ['tpTriggerType', { tpTriggerType: OrderStopTriggerType.IndexPrice }],
  ['slTriggerType', { slTriggerType: OrderStopTriggerType.MarkPrice }],
  ['stopScope', { extra: { stopScope: OrderStopScope.Position } }],
  ['symbol and market', { symbol: 'ETHUSDT' }],
];
const outcome = (read: () => unknown) => {
  try {
    return { value: read() };
  } catch (error) {
    return { error: String(error) };
  }
};

describe('FrameStore order rows across frames', () => {
  describe.each([
    ['in place', (rows: Order[]) => rows],
    ['after an inserted order', (rows: Order[]) => [order(100), ...rows]],
  ])('a change to one column, %s', (_, place) => {
    it.each(COLUMN_EDITS)('%s gives a new row with the fresh value', (_column, edit) => {
      // An explicit triggerType keeps the enum word's trigger bits off the bracket's SL byte.
      const rows = census(10).map((row) => ({ ...row, triggerType: OrderStopTriggerType.IndexPrice }));
      const store = new FrameStore();
      store.ingest(ordersFrame(rows));
      const before = new Map(store.orders.map((row) => [row.id, row]));
      const frame = ordersFrame(place(rows.map((row, i) => (i === 3 ? { ...row, ...edit } : row))));
      store.ingest(frame);
      expect(store.orders).toStrictEqual(fresh(frame));
      for (const row of store.orders) {
        if (row.id === order(3).id) expect(row).not.toBe(before.get(row.id));
        else if (before.has(row.id)) expect(row).toBe(before.get(row.id));
      }
    });
  });

  it('reads every byte the decoder reads: any one-byte change matches a fresh read', () => {
    const rows = census(3).map((row, i) => ({
      ...row,
      takeProfit: 110 + i,
      stopLoss: 90 - i,
      tpTriggerType: OrderStopTriggerType.MarkPrice,
      slTriggerType: OrderStopTriggerType.LastPrice,
      parentId: `parent-${i}`,
      extra: { ...EXTRAS[0], ...EXTRAS[1], ...EXTRAS[2] },
    }));
    const base = nativeStoreFrame({ orders: rows }, SYMBOLS);
    const primes = [base, nativeStoreFrame({ orders: [order(100), ...rows] }, SYMBOLS)];
    for (let at = 16; at < base.byteLength; at++) {
      const bytes = new Uint8Array(base.slice(0));
      bytes[at] ^= 0x41;
      const frame = outcome(() => new Frame(bytes.buffer));
      if ('error' in frame) continue;
      const expected = outcome(() => readOrderFrame(new Frame(bytes.buffer), { markets: [] }));
      for (const prime of primes) {
        const reader = new OrderFrameReader();
        reader.read(new Frame(prime.slice(0)), { markets: [] });
        expect(
          outcome(() => reader.read(new Frame(bytes.slice().buffer), { markets: [] })),
          `byte ${at}`,
        ).toStrictEqual(expected);
      }
    }
  });

  it('keeps no rows across reset()', () => {
    const store = new FrameStore();
    store.ingest(ordersFrame(census(10)));
    const before = store.orders;
    store.reset();
    store.ingest(ordersFrame(census(10)));
    expect(store.orders).toStrictEqual(before);
    store.orders.forEach((row, i) => expect(row).not.toBe(before[i]));
  });

  it('reads a different table with the same ids afresh after reset() or a snapshot', () => {
    const changed = census(10).map((row, i) => ({ ...row, price: 200 + i, symbol: 'ETHUSDT', lastUpdate: 9 }));
    for (const restart of [(store: FrameStore) => store.reset(), undefined]) {
      const store = new FrameStore();
      store.ingest(ordersFrame(census(10)));
      restart?.(store);
      const frame = ordersFrame(changed);
      store.ingest(frame, { snapshot: restart === undefined });
      expect(store.orders).toStrictEqual(fresh(frame));
    }
  });

  it('decodes no order text for an unchanged ORDERS census', () => {
    const store = new FrameStore();
    store.ingest(ordersFrame(census(200)));
    const before = store.orders;
    const { updateIds, observationIds } = store;
    const reads = textReads();
    store.ingest(ordersFrame(census(200)));
    // Before TEAL-388: 800 reads, the id, client ID, parent and symbol of every order.
    expect(reads).not.toHaveBeenCalled();
    expect(store.orders).toBe(before);
    expect(store.updateIds).toEqual(updateIds);
    // The census is still a receipt for account logic.
    expect(store.observationIds.orders).toBe(observationIds.orders + 1);
  });

  it('decodes only the order that changed, reusing its text and every other row', () => {
    const store = new FrameStore();
    store.ingest(ordersFrame(census(200)));
    const before = store.orders;
    const reads = textReads();
    const frame = ordersFrame(census(200).map((row, i) => (i === 7 ? { ...row, filled: 0.5, remaining: 0.5 } : row)));
    store.ingest(frame);
    expect(reads).not.toHaveBeenCalled();
    reads.mockRestore();
    expect(store.orders).toStrictEqual(fresh(frame));
    store.orders.forEach((row, i) => (i === 7 ? expect(row).not.toBe(before[i]) : expect(row).toBe(before[i])));
    expect(store.updateIds.orders).toBe(2);
  });

  it('follows removed and inserted orders and still reuses the rows around them', () => {
    const store = new FrameStore();
    const rows = census(20);
    store.ingest(ordersFrame(rows));
    const steps: Order[][] = [
      rows.filter((_, i) => i !== 3),
      [order(100), ...rows.filter((_, i) => i !== 3)],
      [order(100), ...rows.filter((_, i) => i !== 3 && i !== 11), order(101)],
    ];
    for (const step of steps) {
      const previous = new Map(store.orders.map((row) => [row.id, row]));
      const frame = ordersFrame(step);
      store.ingest(frame);
      expect(store.orders).toStrictEqual(fresh(frame));
      for (const row of store.orders) if (previous.has(row.id)) expect(row).toBe(previous.get(row.id));
    }
  });

  it('publishes what fresh reads published, across random edits, -0, absent numbers and non-ASCII text', () => {
    let seed = 388;
    const random = () => {
      seed = (seed * 1103515245 + 12345) % 2 ** 31;
      return seed / 2 ** 31;
    };
    const pick = <T>(values: readonly T[]) => values[Math.floor(random() * values.length)];
    let rows = census(30);
    let next = 30;
    const store = new FrameStore();
    let published: Order[] = [];
    for (let n = 0; n < 400; n++) {
      rows = rows.map((row) => {
        if (random() > 0.15) return row;
        return pick<(row: Order) => Order>([
          (r) => ({ ...r, filled: pick([0, -0, 0.25]), remaining: pick([1, 0.75]) }),
          (r) => ({ ...r, lastUpdate: n }),
          (r) => ({ ...r, takeProfit: pick([undefined, 0, 105]), tpTriggerType: OrderStopTriggerType.MarkPrice }),
          (r) => ({ ...r, clientOrderId: pick([undefined, `${r.id}-é`, `${r.id}-c`]) }),
          (r) => ({ ...r, parentId: pick([undefined, 'parent-1']) }),
          (r) => ({ ...r, symbol: pick(SYMBOLS) }),
          (r) => ({ ...r, id: `${r.id}x` }),
          (r) => ({ ...r, status: pick([OrderStatus.Open, OrderStatus.Canceled]), reduceOnly: random() > 0.5 }),
          (r) => ({ ...r, price: pick([r.price, r.price + 0.5, -0]), amount: pick([1, 2]) }),
          (r) => ({ ...r, stopLoss: pick([undefined, 0, 95]), slTriggerType: pick([undefined, ...TRIGGERS]) }),
          (r) => ({ ...r, extra: pick([undefined, ...EXTRAS]) }),
        ])(row);
      });
      if (random() < 0.2) rows.splice(Math.floor(random() * rows.length), 1);
      if (random() < 0.2) rows.splice(Math.floor(random() * (rows.length + 1)), 0, order(next++));
      if (random() < 0.05) rows.reverse();
      if (random() < 0.05) rows = rows.slice(0, Math.floor(random() * rows.length));
      const frame = ordersFrame(rows);
      store.ingest(frame);
      // Publishing keeps a deep-equal table, as it always has (dequal counts -0 equal to 0).
      const decoded = fresh(frame);
      if (!dequal(published, decoded)) published = decoded;
      expect(store.orders).toStrictEqual(published);
      expect(new Set(store.orders).size).toBe(store.orders.length);
    }
  });

  it('keeps reusing rows while managed-order ownership tags and untags them', () => {
    const store = new FrameStore();
    const ownership = { isFromChaser: true, chaserId: 'chase-1', chaserAttempts: 2, chaserMaxAttempts: 5 };
    const chased = (i: number) => order(i, { extra: ownership });
    const tagged = census(10).map((row, i) => (i === 4 ? chased(4) : row));
    store.ingest(ordersFrame(tagged));
    expect(store.orders[4].extra).toEqual(ownership);
    const before = store.orders;
    store.ingest(ordersFrame(tagged));
    expect(store.orders).toBe(before);
    // Ownership moving to another order untags the first; every other row stays the same object.
    store.ingest(ordersFrame(census(10).map((row, i) => (i === 5 ? chased(5) : row))));
    expect(store.orders[4].extra).toBeUndefined();
    expect(store.orders[5].extra).toEqual(ownership);
    store.orders.forEach((row, i) => i !== 4 && i !== 5 && expect(row).toBe(before[i]));
  });

  describe.each([
    ['orders alone', [] as Market[]],
    ['MARKETS interned before ORDERS', SYMBOLS.map((symbol) => market(symbol))],
  ])("a change to one row's text in place, %s", (_, markets) => {
    // Each pair keeps the STRINGS table's length, or every string it held, so references can still match.
    const textEdits: [string, Partial<Order>, Partial<Order>][] = [
      ['id, same length', {}, { id: 'torture-9f2c-order-X' }],
      ['clientOrderId, same length', {}, { clientOrderId: 'torture-9f2c-client-X' }],
      ['parentId, same length', { parentId: 'parent-a' }, { parentId: 'parent-b' }],
      [
        'clientOrderId pointed at another existing string',
        { clientOrderId: order(1).clientOrderId },
        { clientOrderId: order(2).clientOrderId },
      ],
      ['parentId pointed at another existing string', { parentId: order(1).id }, { parentId: order(2).id }],
    ];
    it.each(textEdits)('%s gives a new row with the fresh text', (_edit, base, edit) => {
      const rows = census(10).map((row, i) => (i === 3 ? { ...row, ...base } : row));
      const frameOf = (orders: Order[]) => new Frame(nativeStoreFrame({ markets, orders }, SYMBOLS));
      const store = new FrameStore();
      store.ingest(frameOf(rows));
      const before = store.orders;
      const frame = frameOf(rows.map((row, i) => (i === 3 ? { ...row, ...edit } : row)));
      store.ingest(frame);
      expect(store.orders).toStrictEqual(fresh(frame));
      store.orders.forEach((row, i) => (i === 3 ? expect(row).not.toBe(before[i]) : expect(row).toBe(before[i])));
    });
  });

  describe('source frames handed on after a read', () => {
    const edited = census(10).map((row, i) => (i === 3 ? { ...row, price: 7, id: 'torture-9f2c-order-X' } : row));

    it('keeps its own copy when the source buffer is overwritten with the next frame', () => {
      const reader = new OrderFrameReader();
      const source = nativeStoreFrame({ orders: census(10) }, SYMBOLS);
      const before = reader.read(new Frame(source), { markets: [] }) ?? [];
      const next = nativeStoreFrame({ orders: edited }, SYMBOLS);
      expect(next.byteLength).toBe(source.byteLength);
      new Uint8Array(source).set(new Uint8Array(next));
      const after = reader.read(new Frame(next), { markets: [] }) ?? [];
      expect(after).toStrictEqual(readOrderFrame(new Frame(next), { markets: [] }));
      after.forEach((row, i) => (i === 3 ? expect(row).not.toBe(before[i]) : expect(row).toBe(before[i])));
    });

    it('keeps reusing rows after the source buffer is transferred away', () => {
      const reader = new OrderFrameReader();
      const source = nativeStoreFrame({ orders: census(10) }, SYMBOLS);
      const before = reader.read(new Frame(source), { markets: [] }) ?? [];
      structuredClone(source, { transfer: [source] });
      expect(source.byteLength).toBe(0);
      const frame = new Frame(nativeStoreFrame({ orders: edited }, SYMBOLS));
      const after = reader.read(frame, { markets: [] }) ?? [];
      expect(after).toStrictEqual(readOrderFrame(frame, { markets: [] }));
      after.forEach((row, i) => (i === 3 ? expect(row).not.toBe(before[i]) : expect(row).toBe(before[i])));
    });
  });

  it('untags a row whose ownership ended and keeps its other extras', () => {
    const tags = { isFromChaser: true, chaserId: 'chase-1', chaserAttempts: 2, chaserMaxAttempts: 5 };
    const rows = [order(0), order(1, { extra: tags }), order(2, { extra: { ...tags, remainingNative: 3 } })];
    const untagged = new OrderFrameReader().tag(rows, {});
    expect(untagged[0]).toBe(rows[0]);
    expect(untagged[1]).toStrictEqual({ ...order(1), extra: undefined });
    expect(untagged[2]).toStrictEqual(order(2, { extra: { remainingNative: 3 } }));
  });

  it('refuses a malformed row exactly as a fresh read does, then reuses the last good table', () => {
    const store = new FrameStore();
    store.ingest(ordersFrame(census(10)));
    const before = store.orders;
    const broken = ordersFrame(census(10).map((row, i) => (i === 6 ? { ...row, takeProfit: Infinity } : row)));
    expect(() => fresh(broken)).toThrow('invalid Order optional number');
    expect(() => store.ingest(broken)).toThrow(FrameApplyError);
    expect(() => store.ingest(broken)).toThrow('invalid Order optional number');
    expect(store.orders).toBe(before);
    const reads = textReads();
    store.ingest(ordersFrame(census(10)));
    expect(reads).not.toHaveBeenCalled();
    expect(store.orders).toBe(before);
  });

  it('refuses a text reference the reader would refuse, even where the text was reused', () => {
    const reader = new OrderFrameReader();
    reader.read(ordersFrame(census(3)), { markets: [] });
    const frame = ordersFrame(census(3));
    const orders = frame.first(7);
    if (!orders) throw new Error('fixture has no ORDERS');
    new DataView(frame.buffer).setUint32(orders.offset + 4, 0xfffffff0, true);
    expect(() => readOrderFrame(frame, { markets: [] })).toThrow('invalid string reference');
    expect(() => reader.read(frame, { markets: [] })).toThrow('invalid string reference');
  });

  describe('revision-0 tables, which name each symbol by market index', () => {
    const revisionZero = (rows = census(4).map((row, i) => ({ ...row, symbol: SYMBOLS[i % 2] }))) => {
      const frame = ordersFrame(rows);
      const orders = frame.first(7);
      if (!orders) throw new Error('fixture has no ORDERS');
      new DataView(frame.buffer).setUint16(orders.offset - 6, 0, true);
      return new Frame(frame.buffer);
    };
    const markets = (symbols: string[]) => symbols.map((symbol) => ({ symbol }) as Market);

    it('reuses unchanged rows in place and reads a new market index afresh', () => {
      const catalogue = markets(SYMBOLS);
      const rows = census(4).map((row, i) => ({ ...row, symbol: SYMBOLS[i % 2] }));
      const reader = new OrderFrameReader();
      const before = reader.read(revisionZero(rows), { markets: catalogue }) ?? [];
      const frame = revisionZero(
        rows.map((row, i) => (i === 1 ? { ...row, price: 7 } : i === 2 ? { ...row, symbol: 'ETHUSDT' } : row)),
      );
      const after = reader.read(frame, { markets: catalogue }) ?? [];
      expect(after).toStrictEqual(readOrderFrame(frame, { markets: catalogue }));
      expect(after[2].symbol).toBe('ETHUSDT');
      [0, 3].forEach((i) => expect(after[i]).toBe(before[i]));
      [1, 2].forEach((i) => expect(after[i]).not.toBe(before[i]));
    });

    it('re-reads symbols when the market catalogue changes', () => {
      const reader = new OrderFrameReader();
      expect(reader.read(revisionZero(), { markets: markets(SYMBOLS) })?.map((row) => row.symbol)).toEqual([
        'BTCUSDT',
        'ETHUSDT',
        'BTCUSDT',
        'ETHUSDT',
      ]);
      const renamed = markets(['XBTUSD', 'ETHUSD']);
      const frame = revisionZero();
      expect(reader.read(frame, { markets: renamed })).toStrictEqual(readOrderFrame(frame, { markets: renamed }));
      expect(reader.read(revisionZero(), { markets: renamed })?.[0].symbol).toBe('XBTUSD');
    });
  });
});
