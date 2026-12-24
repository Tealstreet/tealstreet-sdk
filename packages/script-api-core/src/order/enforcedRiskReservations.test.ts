import type { EnforcedRiskBook } from './enforcedRisk';
import type { EnforcedRiskReservations, ReservationLeg } from './enforcedRiskReservations';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { autoStopPrice } from './enforcedRisk';
import { enforcedRiskBook, openPosition } from './enforcedRisk.fixtures';
import { DEFAULT_ENFORCED_RISK_BUFFER_BPS } from './enforcedRiskSettings';
import {
  absorbFills,
  acknowledgeSend,
  applyVenueRead,
  clearReservation,
  NO_RESERVATIONS,
  openFillJournal,
  recordFill,
  reserveAmend,
  reserveSend,
  withReservations,
} from './enforcedRiskReservations';

/**
 * TEAL-1150: an order's send, answer, fills and position frames may reach the host in any order. Whatever the
 * order, the book never counts less than the venue may hold, and once all have arrived each order counts once.
 * The host here names no client id, as on a venue whose fills carry only its own order id.
 */

const ACCOUNT = 'main';
const SYMBOL = 'BTCUSDT';
const PRICE = 60_000;

interface Direction {
  readonly name: string;
  readonly side: OrderSide;
  readonly leg: ReservationLeg;
  /** How an opening moves the leg's signed position. */
  readonly sign: 1 | -1;
}

const DIRECTIONS: readonly Direction[] = [
  { name: 'one-way long', side: OrderSide.Buy, leg: 'net', sign: 1 },
  { name: 'one-way short', side: OrderSide.Sell, leg: 'net', sign: -1 },
  { name: 'hedge long', side: OrderSide.Buy, leg: 'long', sign: 1 },
  { name: 'hedge short', side: OrderSide.Sell, leg: 'short', sign: 1 },
];

type Arrival =
  | { readonly kind: 'send' | 'ack'; readonly order: number }
  | { readonly kind: 'fill' | 'frame'; readonly order: number; readonly part: number };

/** Every order's arrivals: its send, its answer, and each part's fill event and position frame. */
const arrivalsOf = (orders: readonly (readonly number[])[]): Arrival[] =>
  orders.flatMap((parts, order) => [
    { kind: 'send' as const, order },
    { kind: 'ack' as const, order },
    ...parts.flatMap((_, part) => [
      { kind: 'fill' as const, order, part },
      { kind: 'frame' as const, order, part },
    ]),
  ]);

const label = (arrivals: readonly Arrival[]) =>
  arrivals.map((a) => `${a.kind}${a.order}${'part' in a ? `.${a.part}` : ''}`).join(' ');

/** Every order in which the arrivals can come, each order's send before the rest of its own. */
function* arrivalOrders(rest: readonly Arrival[], sent = new Set<number>()): Generator<Arrival[]> {
  if (rest.length === 0) yield [];
  for (const [i, next] of rest.entries()) {
    if (next.kind !== 'send' && !sent.has(next.order)) continue;
    const after = next.kind === 'send' ? new Set([...sent, next.order]) : sent;
    for (const tail of arrivalOrders([...rest.slice(0, i), ...rest.slice(i + 1)], after)) yield [next, ...tail];
  }
}

const countedBeside = (state: EnforcedRiskReservations, side: OrderSide) =>
  (withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries ?? [])
    .filter((entry) => entry.side === side)
    .reduce((total, entry) => total + entry.nativeSize, 0);

const positionSideOf = ({ side }: Direction) => (side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short);
const openAt = (direction: Direction, size: number) =>
  openPosition(positionSideOf(direction), size, PRICE, undefined, {
    positionMode: direction.leg === 'net' ? PositionMode.OneWay : PositionMode.Hedged,
  });

/** How far from the entry Auto SL puts its stop on this book. */
const stopDistanceOf = (direction: Direction, book: EnforcedRiskBook) => {
  const stop = autoStopPrice(book, positionSideOf(direction));
  if (stop.kind !== 'price') throw new Error(`no auto stop price: ${JSON.stringify(stop)}`);
  return Math.abs(PRICE - stop.price);
};

/** The host's ledger and its store position, absorbing after every event as a host does. */
const hostOf = ({ side, leg, sign }: Direction, held: number) => {
  let state = NO_RESERVATIONS;
  let position = sign * held;
  let clock = 0;
  const settle = (next: EnforcedRiskReservations) => {
    state = absorbFills(next, ACCOUNT, SYMBOL, { [leg]: position });
  };
  const trade = { account: ACCOUNT, symbol: SYMBOL, leg };
  return {
    send: (sendId: string, nativeSize: number) => {
      const reserved = reserveSend(state, {
        ...trade,
        sendId,
        clientIds: [],
        side,
        price: PRICE,
        nativeSize,
        marketFilled: true,
      });
      settle(openFillJournal(reserved, { ...trade, position, at: ++clock }));
    },
    ack: (sendId: string, venueId: string) =>
      settle(acknowledgeSend(state, sendId, { venueOrderIds: [venueId], readAfter: ++clock })),
    fill: (orderId: string, nativeSize: number) =>
      settle(recordFill(state, { ...trade, side, nativeSize, price: PRICE, orderId, heardAt: ++clock }, position)),
    frame: (nativeSize: number) => {
      position += sign * nativeSize;
      settle(state);
    },
    /** A venue read whose positions hold every execution so far, `position` included. */
    read: (at: number, orders: readonly string[]) => {
      position = at;
      settle(
        applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: ++clock,
          orders: orders.map((id) => ({ id, status: OrderStatus.Open, side })),
          positions: { [leg]: at },
        }),
      );
    },
    apply: (change: (current: EnforcedRiskReservations) => EnforcedRiskReservations) => settle(change(state)),
    state: () => state,
    stopDistance: () => {
      const book = enforcedRiskBook({ positions: [openAt({ name: '', side, leg, sign }, sign * position)] });
      return stopDistanceOf({ name: '', side, leg, sign }, withReservations(book, state, ACCOUNT, SYMBOL));
    },
    counted: () => sign * position + countedBeside(state, side),
  };
};

const sum = (sizes: readonly number[]) => sizes.reduce((total, size) => total + size, 0);

/** Plays one arrival order; returns what went wrong, or undefined. */
const play = (direction: Direction, orders: readonly (readonly number[])[], arrivals: readonly Arrival[], held = 5) => {
  const host = hostOf(direction, held);
  let sent = held;
  for (const [i, arrival] of arrivals.entries()) {
    const parts = orders[arrival.order];
    if (arrival.kind === 'send') {
      sent += sum(parts);
      host.send(`s${arrival.order}`, sum(parts));
    } else if (arrival.kind === 'ack') host.ack(`s${arrival.order}`, `v${arrival.order}`);
    else if (arrival.kind === 'fill') host.fill(`v${arrival.order}`, parts[arrival.part]);
    else host.frame(parts[arrival.part]);
    // counting less than the venue may hold puts the stop past the max loss: never, at any step
    if (host.counted() < sent - 1e-6)
      return `counts ${host.counted()} of ${sent} after ${label(arrivals.slice(0, i + 1))}`;
  }
  if (Math.abs(host.counted() - sent) > 1e-6) return `ends at ${host.counted()} of ${sent}: ${label(arrivals)}`;
  if (host.state().sends.length + host.state().journals.length > 0) return `still holds state: ${label(arrivals)}`;
  return undefined;
};

/** mulberry32: a fixed draw, so a failure names the same arrival order every run. */
const rngOf = (seed: number) => {
  let a = seed;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
  };
};

/** One arrival order drawn at random, each order's send moved before the rest of its own. */
const drawArrivals = (random: () => number, orders: readonly (readonly number[])[]) => {
  const rest = arrivalsOf(orders);
  const drawn: Arrival[] = [];
  const sent = new Set<number>();
  while (rest.length > 0) {
    const open = rest.filter((a) => a.kind === 'send' || sent.has(a.order));
    const next = open[Math.floor(random() * open.length)];
    if (next.kind === 'send') sent.add(next.order);
    rest.splice(rest.indexOf(next), 1);
    drawn.push(next);
  }
  return drawn;
};

describe.each(DIRECTIONS)('TEAL-1150: $name, an order counts once whatever arrives first', (direction) => {
  it.each([
    { orders: [[1]], count: 6 },
    { orders: [[0.3, 0.7]], count: 120 },
    { orders: [[0.5, 0.5]], count: 120 },
    { orders: [[0.2, 0.3, 0.5]], count: 5_040 },
    // two quick adds, of different and of the same size
    { orders: [[1], [0.4]], count: 2_520 },
    { orders: [[1], [1]], count: 2_520 },
  ])('every arrival order of $orders', ({ orders, count }) => {
    const failures: string[] = [];
    let played = 0;
    for (const arrivals of arrivalOrders(arrivalsOf(orders))) {
      played += 1;
      const failure = play(direction, orders, arrivals);
      if (failure) failures.push(failure);
    }
    expect(played).toBe(count);
    expect(failures.slice(0, 5)).toEqual([]);
  });

  it('several quick adds, each filled in parts, over 2,000 drawn arrival orders', () => {
    const random = rngOf(1150);
    const failures: string[] = [];
    for (let run = 0; run < 2_000; run += 1) {
      const orders = Array.from({ length: 2 + Math.floor(random() * 3) }, () =>
        Array.from({ length: 1 + Math.floor(random() * 3) }, () => (1 + Math.floor(random() * 4)) / 10),
      );
      const failure = play(direction, orders, drawArrivals(random, orders), run % 2 === 0 ? 0 : 5);
      if (failure) failures.push(failure);
    }
    expect(failures.slice(0, 5)).toEqual([]);
  });

  it('a market order filled in more parts than the ledger enumerates', () => {
    const orders = [Array.from({ length: 20 }, () => 0.05)];
    const random = rngOf(20);
    const failures = Array.from({ length: 200 }, () => play(direction, orders, drawArrivals(random, orders)));
    expect(failures.filter(Boolean).slice(0, 5)).toEqual([]);
  });

  it('a read for one add does not lose the fill of another still unanswered', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.send('s1', 1);
    host.fill('v1', 1);
    host.fill('v0', 1);
    host.ack('s0', 'v0');
    host.read(direction.sign * 2, []);
    // the second add is unanswered: nothing says the fill was its own, so it still counts beside the position
    expect(host.counted()).toBe(3);
    host.ack('s1', 'v1');
    expect(host.counted()).toBe(2);
    expect(host.state()).toEqual(NO_RESERVATIONS);
  });

  it('a part filled after a read landed the first part keeps both for the answer', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.fill('v0', 0.6);
    host.read(direction.sign * 0.6, []);
    host.fill('v0', 0.4);
    host.frame(0.4);
    expect(host.counted()).toBeGreaterThan(1);
    host.ack('s0', 'v0');
    expect(host.counted()).toBeCloseTo(1, 9);
    expect(host.state()).toEqual(NO_RESERVATIONS);
  });

  it('a fill under the id a replacing amend is answered with is the amended order’s own', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.ack('s0', 'v0');
    const amend = { amendId: 'a0', venueOrderId: 'v0', account: ACCOUNT, symbol: SYMBOL };
    host.apply((state) =>
      reserveAmend(state, {
        ...amend,
        side: direction.side,
        leg: direction.leg,
        price: PRICE,
        marketFilled: false,
        nativeFilled: 0,
        nativeRemaining: 1,
      }),
    );
    host.fill('v1', 1);
    host.frame(1);
    expect(host.counted()).toBeGreaterThan(1);
    host.apply((state) => acknowledgeSend(state, 'a0', { venueOrderIds: ['v1'], readAfter: 100, accepted: true }));
    expect(host.counted()).toBe(1);
    expect(host.state()).toEqual(NO_RESERVATIONS);
  });

  it('a row that names the order before its answer claims its fills too', () => {
    const host = hostOf(direction, 0);
    const trade = { account: ACCOUNT, symbol: SYMBOL, side: direction.side, leg: direction.leg };
    host.apply((state) =>
      reserveSend(state, {
        ...trade,
        sendId: 's0',
        clientIds: ['c0'],
        price: PRICE,
        nativeSize: 1,
        marketFilled: false,
      }),
    );
    host.fill('v0', 0.4);
    host.apply((state) =>
      reserveAmend(state, {
        ...trade,
        amendId: 'a0',
        venueOrderId: 'v0',
        clientOrderId: 'c0',
        price: PRICE,
        marketFilled: false,
        nativeFilled: 0,
        nativeRemaining: 0.6,
      }),
    );
    // the heard 0.4 is part of the order's new total, not a fill beside it
    expect(host.state().sends[0].nativeSize).toBe(1);
    expect(host.state().journals[0].fills[0].sendId).toBe('s0');
  });
});

describe.each(DIRECTIONS)('TEAL-1150: $name, nothing unproven is taken as included', (direction) => {
  it('a position that moved as an order would still counts beside it until its own fill is heard', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.ack('s0', 'v0');
    host.frame(1);
    // another device's order could have made this move
    expect(host.counted()).toBe(2);
  });

  it("another order's fill of the same size, price and time is never claimed", () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.fill('elsewhere', 1);
    host.ack('s0', 'v0');
    expect(host.counted()).toBe(2);
    host.frame(1);
    // either the other order's fill landed or this send filled unheard: neither is released by guess
    expect(host.counted()).toBe(3);
    host.fill('v0', 1);
    host.frame(1);
    expect(host.counted()).toBe(2);
  });

  it('a fill under the same id on the other side is never claimed', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    const other = direction.side === OrderSide.Buy ? OrderSide.Sell : OrderSide.Buy;
    const event = { account: ACCOUNT, symbol: SYMBOL, leg: direction.leg, side: other, nativeSize: 1, price: PRICE };
    host.apply((state) => recordFill(state, { ...event, orderId: 'v0', heardAt: 2 }, 0));
    host.ack('s0', 'v0');
    expect(countedBeside(host.state(), direction.side)).toBe(1);
  });

  it.each(['frame', 'fill'] as const)(
    "accepted edge: hidden by an unreserved order's early frame, a send tightens the stop on that very %s",
    (way) => {
      const host = hostOf(direction, 0);
      host.send('s0', 0.05);
      host.ack('s0', 'v0');
      // another device's order of the same size lands with its fill unheard, against the ledger's premise
      host.frame(0.05);
      host.fill('v0', 0.05);
      expect(host.counted()).toBe(0.05);
      const tooFar = host.stopDistance();
      // whichever comes first, the frame that holds both orders or the other order's fill: nothing else is waited for
      if (way === 'frame') host.frame(0.05);
      else host.fill('elsewhere', 0.05);
      expect(host.counted()).toBe(0.1);
      const right = stopDistanceOf(direction, enforcedRiskBook({ positions: [openAt(direction, 0.1)] }));
      // a heard fill the position does not hold yet also pays the market buffer: nearer by that, never farther
      const buffer = way === 'fill' ? (PRICE * DEFAULT_ENFORCED_RISK_BUFFER_BPS) / 10_000 : 0;
      expect(host.stopDistance()).toBeLessThanOrEqual(right + 1e-6);
      expect(host.stopDistance()).toBeGreaterThanOrEqual(right - buffer - 1e-6);
      expect(right).toBeLessThan(tooFar);
    },
  );

  it('a long journal absorbs nothing while a part of the move is unexplained', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.send('s1', 0.05);
    host.ack('s0', 'v0');
    for (let part = 0; part < 20; part += 1) host.fill('v0', 0.05);
    // 19 parts landed, or 18 and the second send unheard: no part is certain
    host.frame(0.95);
    expect(host.state().sends[0].absorbedNative).toBe(0);
    expect(host.counted()).toBeCloseTo(2, 9);
  });

  it('a cleared send leaves another send’s fills to be claimed by their id', () => {
    const host = hostOf(direction, 0);
    host.send('s0', 1);
    host.send('s1', 1);
    host.fill('v1', 1);
    host.apply((state) => clearReservation(state, 's0', 10));
    host.ack('s1', 'v1');
    // s0 may have filled unheard and keeps counting; s1 counts once, as its heard fill
    expect(host.counted()).toBe(2);
  });

  it('an unknown position opens no journal, and a journaled leg keeps its older baseline', () => {
    const trade = { account: ACCOUNT, symbol: SYMBOL, leg: direction.leg };
    expect(openFillJournal(NO_RESERVATIONS, { ...trade, position: null, at: 1 })).toBe(NO_RESERVATIONS);
    const opened = openFillJournal(NO_RESERVATIONS, { ...trade, position: 1, at: 1 });
    expect(openFillJournal(opened, { ...trade, position: 2, at: 2 })).toBe(opened);
  });
});
