import type { Market } from '../types';

import { describe, expect, it } from 'vitest';

import { Frame, NONE } from '@tealstreet/safe-cex-wasm/wire';
import { OrderFrameReader, readOrderFrame } from './orderFrames';

// TEAL-388 order-row reuse against hand-built ORDERS sections, so each test controls the
// section revision, its native tail columns and the STRINGS layout exactly. Every read must
// equal a reader with no memory, and no row object may fill two slots.

type Row = {
  id: string;
  clientOrderId?: string;
  parentId?: string;
  symbol: string;
  market: number;
  enums: number;
  /** price, amount, filled, remaining, lastUpdate, takeProfit, stopLoss, then four native tails. */
  numbers: number[];
  brackets: number;
};
type Table = {
  rows: Row[];
  /** 1 writes symbol references and all four tails; 0 writes `tails` tails and `extraBytes` after them. */
  revision: 0 | 1;
  tails?: number;
  extraBytes?: number;
  /** Interning order: these strings first, then each row's text as it comes. */
  strings?: string[];
  withoutStrings?: boolean;
  /** A four-byte section of an unknown kind before ORDERS, so its payload sits at 4 mod 8. */
  offsetOrders?: boolean;
};

const LIMIT_OPEN = 1 << 8;
const align8 = (n: number) => Math.ceil(n / 8) * 8;
const row = (i: number, patch: Partial<Row> = {}): Row => ({
  id: `order-${i}`,
  clientOrderId: `client-${i}`,
  symbol: 'BTCUSDT',
  market: 0,
  enums: LIMIT_OPEN | ((i % 2) << 16),
  numbers: [100 + i, 1, 0, 1, 1, NaN, NaN, NaN, NaN, NaN, NaN],
  brackets: 0,
  ...patch,
});

function encode({
  rows,
  revision,
  tails = 2,
  extraBytes = 0,
  strings: first = [],
  withoutStrings,
  offsetOrders,
}: Table): ArrayBuffer {
  const strings = [...first];
  const ref = (text: string | undefined) => {
    if (text === undefined) return NONE;
    const at = strings.indexOf(text);
    return at < 0 ? strings.push(text) - 1 : at;
  };
  const count = rows.length;
  const refs = rows.flatMap((r) => [ref(r.id), ref(r.clientOrderId), ref(r.parentId)]);
  const symbols = rows.map((r) => ref(r.symbol));
  const encoded = strings.map((s) => new TextEncoder().encode(s));
  const head = 4 + (encoded.length + 1) * 4;
  const table = new Uint8Array(align8(head + encoded.reduce((n, s) => n + s.length, 0)));
  const tableView = new DataView(table.buffer);
  tableView.setUint32(0, encoded.length, true);
  let offset = 0;
  encoded.forEach((s, i) => {
    tableView.setUint32(4 + i * 4, offset, true);
    table.set(s, head + offset);
    offset += s.length;
  });
  tableView.setUint32(4 + encoded.length * 4, offset, true);
  // The reader aligns columns to the frame, so lay them out from where ORDERS lands.
  const ordersAt = 16 + (withoutStrings ? 0 : 8 + table.length) + (offsetOrders ? 8 + 4 : 0) + 8;
  const data = align8(ordersAt + 4 + count * 20) - ordersAt;
  const native = data + count * 7 * 8;
  const length = revision === 1 ? native + count * 40 : native + tails * count * 8 + extraBytes;
  const orders = new Uint8Array(length);
  const view = new DataView(orders.buffer);
  view.setUint32(0, count, true);
  refs.forEach((value, k) => view.setUint32(4 + k * 4, value, true));
  rows.forEach((r, i) => {
    view.setUint32(4 + count * 12 + i * 4, r.market, true);
    view.setUint32(4 + count * 16 + i * 4, r.enums, true);
    const columns = 7 + (revision === 1 ? 4 : tails);
    for (let c = 0; c < columns; c++) view.setFloat64(data + (c * count + i) * 8, r.numbers[c], true);
    if (revision === 1) {
      view.setUint32(native + count * 32 + i * 4, r.brackets, true);
      view.setUint32(native + count * 36 + i * 4, symbols[i], true);
    }
  });
  // STRINGS first keeps ORDERS, whose length may be odd, last in the frame.
  const sections = [
    ...(withoutStrings ? [] : [{ kind: 1, bytes: table }]),
    ...(offsetOrders ? [{ kind: 0xfff0, bytes: new Uint8Array(4) }] : []),
    { kind: 7, bytes: orders },
  ];
  const buffer = new ArrayBuffer(16 + sections.reduce((n, s) => n + 8 + s.bytes.length, 0));
  const frame = new DataView(buffer);
  frame.setUint32(0, 0x46584353, true);
  frame.setUint16(4, 1, true);
  frame.setUint16(6, sections.length, true);
  let at = 16;
  for (const section of sections) {
    frame.setUint16(at, section.kind, true);
    frame.setUint16(at + 2, section.kind === 7 ? revision : 0, true);
    frame.setUint32(at + 4, section.bytes.length, true);
    new Uint8Array(buffer, at + 8, section.bytes.length).set(section.bytes);
    at += 8 + section.bytes.length;
  }
  return buffer;
}

const CATALOGUE = ['BTCUSDT', 'ETHUSDT', 'SOLUSDT'].map((symbol) => ({ symbol }) as Market);
const outcome = (read: () => unknown) => {
  try {
    return { value: read() };
  } catch (error) {
    return { error: String(error) };
  }
};

/** Reads `table` with `reader` and checks it against a reader with no memory; returns the rows. */
function readLikeFresh(reader: OrderFrameReader, table: Table, markets: readonly Market[] = CATALOGUE) {
  const buffer = encode(table);
  const expected = outcome(() => readOrderFrame(new Frame(buffer.slice(0)), { markets: [] }, markets));
  const actual = outcome(() => reader.read(new Frame(buffer), { markets: [] }, markets));
  expect(actual).toStrictEqual(expected);
  const rows = (actual.value ?? []) as unknown[];
  expect(new Set(rows).size).toBe(rows.length);
  return rows;
}

/** Reads `before` then `after`, and checks which rows of `after` are the objects `before` gave. */
function expectReuse(before: Table, after: Table, reused: number[], markets?: readonly Market[]) {
  const reader = new OrderFrameReader();
  const first = readLikeFresh(reader, before, markets);
  const second = readLikeFresh(reader, after, markets);
  // A refusal on both sides would compare equal; these tables must read.
  expect(first.length).toBe(before.rows.length);
  expect(second.length).toBe(after.rows.length);
  second.forEach((value, i) =>
    reused.includes(i) ? expect(value, `row ${i}`).toBe(first[i]) : expect(first).not.toContain(value),
  );
}

describe('revision-0 native tail columns', () => {
  const tailed = (numbers: number[]) => [100, 1, 0, 1, 1, NaN, NaN, ...numbers];

  it.each([1, 2])('reads %i tail columns and notices a change in the last one', (tails) => {
    const rows = [row(0, { numbers: tailed([3, 4]) }), row(1, { numbers: tailed([5, 6]) })];
    const last = 7 + tails - 1;
    const changed = rows.map((r, i) =>
      i === 1 ? { ...r, numbers: r.numbers.map((n, c) => (c === last ? 9 : n)) } : r,
    );
    expectReuse({ rows, revision: 0, tails }, { rows: changed, revision: 0, tails }, [0]);
  });

  it('reads a section with no tail columns', () => {
    const rows = [row(0), row(1)];
    const changed = rows.map((r, i) => (i === 1 ? { ...r, numbers: [7, ...r.numbers.slice(1)] } : r));
    expectReuse({ rows, revision: 0, tails: 0 }, { rows: changed, revision: 0, tails: 0 }, [0]);
  });

  it('reads one tail column from a section a byte short of a second', () => {
    const rows = [row(0, { numbers: tailed([3, 4]) }), row(1, { numbers: tailed([5, 6]) })];
    const changed = rows.map((r, i) => (i === 1 ? { ...r, numbers: tailed([7, 6]) } : r));
    const short = { revision: 0 as const, tails: 1, extraBytes: 2 * 8 - 1 };
    expectReuse({ rows, ...short }, { rows: changed, ...short }, [0]);
  });

  it('reads a table whose tail count changed afresh', () => {
    const rows = [row(0, { numbers: tailed([3, 4]) }), row(1, { numbers: tailed([5, 6]) })];
    expectReuse({ rows, revision: 0, tails: 2 }, { rows, revision: 0, tails: 1 }, []);
    expectReuse({ rows, revision: 0, tails: 1 }, { rows, revision: 0, tails: 0 }, []);
  });

  it('notices a market index that is the only change', () => {
    const rows = [row(0), row(1), row(2)];
    const moved = rows.map((r, i) => (i === 0 ? { ...r, market: 2 } : r));
    expectReuse({ rows, revision: 0 }, { rows: moved, revision: 0 }, [1, 2]);
  });
});

describe('text references kept in place', () => {
  const full = (i: number) => row(i, { id: `1004${i}`, clientOrderId: `c${i}`, parentId: `p${i}` });

  it('notices the last-interned string changing at the same length', () => {
    // Every reference is present and the symbol comes first, so only the text itself differs.
    const rows = [full(0), full(1), full(2), row(3, { clientOrderId: 'c3', parentId: 'p3', id: '10045' })];
    const changed = rows.map((r, i) => (i === 3 ? { ...r, parentId: 'p4' } : r));
    const strings = ['BTCUSDT'];
    expectReuse({ rows, revision: 1, strings }, { rows: changed, revision: 1, strings }, [0, 1, 2]);
    const renamed = rows.map((r, i) => (i === 3 ? { ...r, id: '10046', parentId: '10045' } : r));
    expectReuse({ rows, revision: 1, strings }, { rows: renamed, revision: 1, strings }, [0, 1, 2]);
  });

  it('notices a symbol moved to an already interned string', () => {
    const strings = ['BTCUSDT', 'ETHUSDT'];
    const rows = [full(0), full(1), full(2)];
    const moved = rows.map((r, i) => (i === 1 ? { ...r, symbol: 'ETHUSDT' } : r));
    expectReuse({ rows, revision: 1, strings }, { rows: moved, revision: 1, strings }, [0, 2]);
  });

  it('notices text moving across the first string boundary', () => {
    const rows = [row(0, { id: '123', clientOrderId: undefined }), row(1, { id: '45', clientOrderId: undefined })];
    const moved = [row(0, { id: '12', clientOrderId: undefined }), row(1, { id: '345', clientOrderId: undefined })];
    expectReuse({ rows, revision: 1 }, { rows: moved, revision: 1 }, []);
  });

  it.each([
    ['abc', 'ab'],
    ['ab', 'abc'],
  ])('notices an id changing from %s to %s while the table changes size', (from, to) => {
    const rows = [row(0, { id: from }), row(1)];
    const changed = [row(0, { id: to }), row(1)];
    expectReuse({ rows, revision: 1 }, { rows: changed, revision: 1 }, [1]);
  });

  it('refuses a table without STRINGS as a fresh read does, after reading one with it', () => {
    const rows = [row(0, { clientOrderId: undefined })];
    const reader = new OrderFrameReader();
    readLikeFresh(reader, { rows, revision: 0 });
    readLikeFresh(reader, { rows, revision: 0, withoutStrings: true });
  });

  it('keeps its own rows when a caller reorders the array it was given', () => {
    const table: Table = { rows: [row(0), row(1), row(2)], revision: 1 };
    const reader = new OrderFrameReader();
    const first = readLikeFresh(reader, table);
    first.reverse();
    expect(readLikeFresh(reader, table)).toStrictEqual([...first].reverse());
  });

  it('keeps its own rows when a caller reorders each array it is given', () => {
    const rows = [row(0), row(1), row(2)];
    const reader = new OrderFrameReader();
    readLikeFresh(reader, { rows, revision: 1 }).reverse();
    readLikeFresh(reader, { rows, revision: 1 }).reverse();
    readLikeFresh(reader, {
      rows: rows.map((r, i) => (i === 1 ? { ...r, numbers: [7, ...r.numbers.slice(1)] } : r)),
      revision: 1,
    });
  });

  it('keeps an ORDERS section that starts at 4 mod 8 aligned in its copy', () => {
    const rows = [row(0), row(1), row(2)];
    const changed = rows.map((r, i) => (i === 1 ? { ...r, numbers: [7, ...r.numbers.slice(1)] } : r));
    expectReuse({ rows, revision: 1, offsetOrders: true }, { rows: changed, revision: 1, offsetOrders: true }, [0, 2]);
  });

  it('never fills two slots with one row object', () => {
    const rows = [row(0), row(0), row(0)];
    expectReuse({ rows, revision: 1 }, { rows: [...rows, row(0)], revision: 1 }, [0, 1, 2]);
  });
});

it('matches a fresh read across random revision-0 and revision-1 tables', () => {
  let seed = 388;
  const random = () => {
    seed = (seed * 1103515245 + 12345) % 2 ** 31;
    return seed / 2 ** 31;
  };
  const pick = <T>(values: readonly T[]) => values[Math.floor(random() * values.length)];
  const texts = ['1', '12', '123', '45', '345', 'abc', 'ab', 'c1', 'c2', 'é', 'p', 'pp', 'BTCUSDT', 'ETHUSDT'];
  const text = () => pick(texts);
  let rows = Array.from({ length: 6 }, (_, i) => row(i));
  let shape: Table = { rows, revision: 1 };
  let markets: readonly Market[] = CATALOGUE;
  const reader = new OrderFrameReader();
  for (let n = 0; n < 3000; n++) {
    rows = rows.map((r) => {
      if (random() > 0.3) return r;
      const numbers = [...r.numbers];
      return pick<() => Row>([
        () => ({ ...r, id: text() }),
        () => ({ ...r, clientOrderId: pick([undefined, text()]) }),
        () => ({ ...r, parentId: pick([undefined, text()]) }),
        () => ({ ...r, symbol: pick(['BTCUSDT', 'ETHUSDT', 'SOLUSDT']) }),
        () => ({ ...r, market: Math.floor(random() * 3) }),
        () => ({ ...r, enums: r.enums ^ pick([1 << 16, 1 << 17, 1 << 24]) }),
        () => ({ ...r, brackets: pick([0, 1, 1 << 8, 1 << 17]) }),
        () => {
          numbers[Math.floor(random() * numbers.length)] = pick([0, -0, NaN, 1, 2.5]);
          return { ...r, numbers };
        },
      ])();
    });
    if (random() < 0.1) rows.splice(Math.floor(random() * rows.length), 1);
    if (random() < 0.1) rows.splice(Math.floor(random() * (rows.length + 1)), 0, row(n, { id: text() }));
    if (random() < 0.03) rows.reverse();
    if (random() < 0.05) {
      shape = pick<Table>([
        { rows, revision: 1 },
        { rows, revision: 0, tails: Math.floor(random() * 3) },
        { rows, revision: 0, tails: 1, extraBytes: 7 },
      ]);
    }
    if (random() < 0.02) markets = [...markets].reverse();
    const strings = random() < 0.3 ? Array.from({ length: Math.floor(random() * 3) }, text) : [];
    readLikeFresh(reader, { ...shape, rows, strings, withoutStrings: random() < 0.01 }, markets);
  }
});
