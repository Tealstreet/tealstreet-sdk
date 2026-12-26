import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskAutoStopOptions,
  EnforcedRiskBook,
  EnforcedRiskCandidate,
  EnforcedRiskLeg,
} from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import {
  OrderSide,
  OrderStatus,
  OrderStopScope,
  OrderType,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import {
  AUTO_STOP_REMAINDER_ORDER_ID,
  autoStopBook,
  autoStopOpening,
  autoStopPrice,
  enforceOpeningRisk,
  readEnforcedRiskBudget,
} from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/**
 * TEAL-621: `autoStopOpening` and the gate price an opening with one path. Whatever size `autoStopOpening` returns, the
 * gate (`enforceOpeningRisk`, in `cap` and in the ladder re-check's `refuse`) sends unchanged on the book the host's
 * send reads once its tighten has landed. That book is built here the host's way (`hostTightened`, a copy of NX
 * `withTightenedStops`), not with the core's `autoStopBook`, and a separate walk checks the max loss on simple books.
 */

const Long = PositionSide.Long;
const Short = PositionSide.Short;
const TICK = 0.1;
const round = (price: number) => Math.round(price / TICK) * TICK;
const lots = (size: number) => Math.round(size * 1_000) / 1_000;
const total = (legs: readonly EnforcedRiskLeg[]) => legs.reduce((sum, leg) => sum + leg.nativeSize, 0);

const seededRandom = (seed: number) => () => {
  let t = (seed += 0x6d2b79f5);
  t = Math.imul(t ^ (t >>> 15), t | 1);
  t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

type Options = Omit<EnforcedRiskAutoStopOptions, 'candidateLegs'>;

/**
 * NX's tighten (`tightenAutoStop` in `apps/web/src/order/enforcedRiskAutoStop.ts`): every open loss stop on the side
 * (a stop-loss or trailing stop that closes, or an entry's attached child) looser than the price moves there, and with
 * it the attached stop of every unfilled entry auto stop loss owns: its leg is one of those stops, so the venue then
 * shows the entry carrying the price (TEAL-736). Where the side's standalone stops are all sized position stops that
 * leave part of the position uncovered, NX's pre-entry tighten places a reduce-only stop for the rest at the price
 * (`uncoveredSize` / `placeGapStop`, TEAL-563) before the send.
 */
const hostTightened = (
  book: EnforcedRiskBook,
  side: PositionSide,
  price: number,
  { stopOrderId, ownsStop = () => true, ownsEntryBracket: ownsEntry = () => true }: Options = {},
): EnforcedRiskBook => {
  const sell = side === Long;
  const lossStop = (o: Order) =>
    o.status === OrderStatus.Open &&
    o.symbol === book.ctx.market.symbol &&
    (o.type === OrderType.StopLoss || o.type === OrderType.TrailingStopLoss) &&
    (o.reduceOnly || o.close === true || o.amount === 0 || o.parentId !== undefined) &&
    (o.side === OrderSide.Sell) === sell;
  const looserAt = (at: number | null | undefined) =>
    typeof at === 'number' && at > 0 && (sell ? at < price : at > price);
  const looser = (o: Order) => !(o.price > 0) || (sell ? o.price < price : o.price > price);
  const entry = (o: Order) =>
    o.status === OrderStatus.Open &&
    o.symbol === book.ctx.market.symbol &&
    !o.reduceOnly &&
    o.side === (sell ? OrderSide.Buy : OrderSide.Sell) &&
    (o.type === OrderType.Limit || o.type === OrderType.Market || o.type === OrderType.StopLoss);
  // an entry whose fill, removed bracket or unread one keeps it where it is: the oracle moves only what surely moved
  const movesBracket = (o: Order) =>
    entry(o) &&
    ownsEntry(o) &&
    !(o.filled > 0) &&
    o.stopLoss !== undefined &&
    new Set(book.knownStopsOf?.(o) ?? []).size <= 1 &&
    book.bracketStopOf?.(o) !== null &&
    !book.bracketUnreadOf?.(o) &&
    !book.worstFillOf?.(o) &&
    [o.stopLoss, book.bracketStopOf?.(o), ...(book.knownStopsOf?.(o) ?? [])].some(looserAt);
  // the trader's stops, and the attached stop of an entry that keeps its own bracket, rest where they are (TEAL-693)
  const parentOf = (o: Order) => book.orders.find((e) => e !== o && e.id === o.parentId);
  const ownStop = (o: Order) =>
    o.id === stopOrderId || (ownsStop(o) && (parentOf(o) === undefined || ownsEntry(parentOf(o)!)));
  const originals = new Map<Order, Order>();
  const movedEntries = new Set<Order>();
  const orders = book.orders.map((o) => {
    const moved =
      lossStop(o) && looser(o) && ownStop(o) ? { ...o, price } : movesBracket(o) ? { ...o, stopLoss: price } : o;
    if (moved !== o) originals.set(moved, o);
    if (moved !== o && !lossStop(o)) movedEntries.add(moved);
    return moved;
  });
  const original = (o: Order) => originals.get(o) ?? o;
  const tightened: EnforcedRiskBook = {
    ...book,
    orders,
    nativeRemaining: (o) => book.nativeRemaining(original(o)),
    bracketStopOf: (o) => (movedEntries.has(o) ? price : book.bracketStopOf?.(original(o))),
    knownStopsOf: (o) => (movedEntries.has(o) ? [price] : book.knownStopsOf?.(original(o))),
  };
  const size = book.positions
    .filter((p) => p.side === side)
    .reduce((sum, p) => sum + (p.extra?.contractsNative ?? 0), 0);
  const standalone = orders.filter((o) => lossStop(o) && o.parentId === undefined);
  const sized = (o: Order) => o.extra?.stopScope === OrderStopScope.Position && o.close !== true && o.amount !== 0;
  if (!(size > 0) || standalone.length === 0 || !standalone.every(sized)) return tightened;
  const rest = size - standalone.reduce((sum, o) => sum + tightened.nativeRemaining(o), 0);
  if (!(rest > 1e-9)) return tightened;
  const gap = {
    id: AUTO_STOP_REMAINDER_ORDER_ID,
    status: OrderStatus.Open,
    symbol: book.ctx.market.symbol,
    type: OrderType.StopLoss,
    side: sell ? OrderSide.Sell : OrderSide.Buy,
    price,
    amount: rest,
    filled: 0,
    remaining: rest,
    reduceOnly: true,
    lastUpdate: 0,
    extra: { stopScope: OrderStopScope.Position },
  } as Order;
  return {
    ...tightened,
    orders: [...orders, gap],
    nativeRemaining: (o) => (o.id === gap.id ? rest : tightened.nativeRemaining(o)),
  };
};

/** Every hook the gate reads, answered for each row: the core's book and the host's must agree on all of them. */
const HOOKS = ['bracketStopOf', 'knownStopsOf', 'bracketUnreadOf', 'worstFillOf', 'legOf'] as const;

/** The core's book is the host's: the same orders, each at the same native size and with the same hook answers. */
const expectHostBook = (core: EnforcedRiskBook, held: EnforcedRiskBook) => {
  expect(core.orders).toEqual(held.orders);
  core.orders.forEach((order, i) => {
    const row = held.orders[i];
    expect(core.nativeRemaining(order)).toBeCloseTo(held.nativeRemaining(row), 12);
    // a hook answering false and one left out say the same: no unread bracket
    const answer = (book: EnforcedRiskBook, hook: (typeof HOOKS)[number], o: Order) =>
      hook === 'bracketUnreadOf' ? book[hook]?.(o) === true : (book[hook]?.(o) ?? undefined);
    for (const hook of HOOKS) expect(answer(core, hook, order)).toEqual(answer(held, hook, row));
  });
  const bare = (book: EnforcedRiskBook) => {
    const { orders: _o, nativeRemaining: _n, ...rest } = book;
    return Object.fromEntries(
      Object.entries(rest).filter(
        ([key]) => !(HOOKS as readonly string[]).includes(key) && key !== 'entryStopReplacementOf',
      ),
    );
  };
  expect(bare(core)).toEqual(bare(held));
};

const candidateOf = (side: PositionSide, options: Options, legs: readonly EnforcedRiskLeg[], price: number) =>
  ({
    side: side === Long ? OrderSide.Buy : OrderSide.Sell,
    ...options.candidate,
    legs,
    attachedStop: price,
  }) satisfies EnforcedRiskCandidate;

/** What the host's gate does with what `autoStopOpening` returned. */
const gateOf = (
  book: EnforcedRiskBook,
  side: PositionSide,
  legs: readonly EnforcedRiskLeg[],
  options: Options = {},
) => {
  const auto = autoStopOpening(book, side, legs, options);
  if (auto.kind === 'none') return { auto };
  const held = hostTightened(book, side, auto.price, options);
  // the core's book is the host's, so a host may decide its previews on it
  expectHostBook(autoStopBook(book, side, auto.price, options), held);
  const candidate = candidateOf(side, options, auto.kind === 'price' ? auto.legs : legs, auto.price);
  return {
    auto,
    cap: enforceOpeningRisk(held, candidate, 'cap'),
    refuse: enforceOpeningRisk(held, candidate, 'refuse'),
  };
};

/** The gate sends exactly the legs `autoStopOpening` returned, uncapped, in both modes. */
const expectSentUnchanged = (result: ReturnType<typeof gateOf>, label = '') => {
  const { auto, cap, refuse } = result;
  if (auto.kind !== 'price') throw new Error(`${label} not priced: ${auto.kind} ${auto.reason}`);
  for (const outcome of [cap!, refuse!]) {
    expect(outcome.send, `${label} ${outcome.send ? '' : outcome.message}`).toBe(true);
    if (!outcome.send) continue;
    expect(outcome.capped, label).toBe(false);
    expect(['fits', 'allow'], label).toContain(outcome.decision.kind);
    const { decision } = outcome;
    if (decision.kind === 'fits') {
      expect(decision.reducingSize + decision.openingSize, label).toBeCloseTo(auto.sentSize, 9);
    }
  }
};

/**
 * A refusal is the gate's own: the host sends with the price attached and the gate refuses for that reason. In `cap`
 * a one-way flip still sends its closing part, which always goes; nothing opens.
 */
const expectGateRefusal = (result: ReturnType<typeof gateOf>, reason: string, label = '') => {
  expect(result.auto, label).toMatchObject({ kind: 'refused', reason });
  expect(result.refuse!.send, label).toBe(false);
  for (const outcome of [result.cap!, result.refuse!]) {
    expect(outcome.decision, label).toMatchObject({ kind: 'refuse', reason });
    if (outcome.send && outcome.decision.kind === 'refuse') {
      expect(outcome.nativeSize, label).toBeCloseTo(outcome.decision.reducingSize, 9);
    }
  }
};

/**
 * Independent of the gate: a linear position plus market legs, every lot closed by a market stop at `stop`, entries
 * filled and stopped out through the buffer, a taker fee on the legs' entry and on every exit. The side's resting limit
 * entries fill at their price and close at the same stop. A lower bound on what the gate may commit, so it must sit
 * within the max loss.
 */
const walkedLoss = (book: EnforcedRiskBook, side: PositionSide, legs: readonly EnforcedRiskLeg[], stop: number) => {
  if (book.policy.kind !== 'enforced') throw new Error('not enforced');
  const sign = side === Long ? 1 : -1;
  const buffer = book.policy.bufferBps / 10_000;
  const fee = book.ctx.market.takerFee ?? 0;
  const exit = stop * (1 - sign * buffer);
  const held = book.positions
    .filter((p) => p.side === side)
    .map((p) => ({ size: p.extra?.contractsNative ?? 0, price: p.entryPrice }));
  const resting = book.orders
    .filter((o) => o.type === OrderType.Limit && o.side === (side === Long ? OrderSide.Buy : OrderSide.Sell))
    .map((o) => ({ size: book.nativeRemaining(o), price: o.price }));
  const added = [...resting, ...legs.map((leg) => ({ size: leg.nativeSize, price: leg.price * (1 + sign * buffer) }))];
  return [...held, ...added].reduce(
    (loss, lot, i) =>
      loss +
      lot.size * sign * (lot.price - exit) +
      fee * lot.size * exit +
      (i >= held.length ? fee * lot.size * lot.price : 0),
    0,
  );
};

const withStop = (side: PositionSide, size: number, entry: number, stop: number, extra: Partial<Order> = {}) => ({
  positions: [openPosition(side, size, entry)],
  orders: [stopOrder(side, stop, 0, { id: 'whole', ...extra })],
});

const marketAt = (price: number, nativeSize: number) => [{ price, nativeSize, marketFilled: true }];

describe('autoStopOpening is what the gate sends (TEAL-621)', () => {
  describe('1. brackets: each entry as the gate reads it', () => {
    // a trader's entry: the tighten moves only auto stop loss's (TEAL-645)
    const tradersEntry = { ownsEntryBracket: () => false };

    it("reads a trader's entry bracket, which the tighten does not move, where it is", () => {
      const book = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 1_000 },
        ...withStop(Long, 0.05, 60_000, 58_000),
        orders: [stopOrder(Long, 58_000, 0, { id: 'whole' }), limitEntry(Long, 59_000, 0.05, { stopLoss: 50_000 })],
      });
      expectSentUnchanged(gateOf(book, Long, marketAt(60_000, 0.05), { stopOrderId: 'whole', ...tradersEntry }));
    });

    it("prices an add with the trader's looser stop where it rests, and refuses one past the max loss (TEAL-693)", () => {
      const withTradersStop = (at: number) =>
        enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 1_000 },
          positions: [openPosition(Long, 0.05, 60_000)],
          orders: [stopOrder(Long, at, 0.05, { id: 'theirs' })],
        });
      const add = marketAt(60_000, 0.05);
      const theirs = { ownsStop: () => false };
      // the trade's own half exits at the trader's stop, the add's at the price
      const lossAt = (at: number, price: number) => 0.05 * (60_000 - at) + 0.05 * (60_000 - price);
      const book = withTradersStop(45_000);
      const result = gateOf(book, Long, add, theirs);
      expectSentUnchanged(result);
      const { price } = result.auto as { price: number };
      expect(price).toBeGreaterThan(45_000);
      expect(lossAt(45_000, price)).toBeLessThanOrEqual(1_000);
      // assumed moved, the same add is priced past the max loss on the book as it rests
      const blind = autoStopOpening(book, Long, add);
      expect(blind.kind === 'price' && lossAt(45_000, blind.price)).toBeGreaterThan(1_000);
      expect(autoStopOpening(withTradersStop(39_000), Long, add, theirs).kind).not.toBe('price');
    });

    it('prices an entry whose bracket was never read at the side record, as the gate does', () => {
      const base = {
        ...withStop(Long, 0.02, 60_000, 58_000),
        maxLoss: { kind: 'amount' as const, value: 1_000 },
        orders: [stopOrder(Long, 58_000, 0, { id: 'whole' }), limitEntry(Long, 59_500, 0.02, { id: 'unread' })],
      };
      const recorded = {
        ...enforcedRiskBook({ ...base, farthestBrackets: { long: 56_000 } }),
        bracketUnreadOf: (o: Order) => o.id === 'unread',
      };
      expectSentUnchanged(gateOf(recorded, Long, marketAt(60_000, 0.03), { stopOrderId: 'whole' }));
    });

    it('prices an entry at the farther bracket its reservation holds', () => {
      const book = {
        ...enforcedRiskBook({
          ...withStop(Long, 0.02, 60_000, 58_000),
          maxLoss: { kind: 'amount', value: 1_000 },
          orders: [
            stopOrder(Long, 58_000, 0, { id: 'whole' }),
            limitEntry(Long, 59_500, 0.03, { id: 'held', stopLoss: 58_500 }),
          ],
        }),
        bracketStopOf: (o: Order) => (o.id === 'held' ? 52_000 : undefined),
      };
      expectSentUnchanged(gateOf(book, Long, marketAt(60_000, 0.2), { stopOrderId: 'whole', ...tradersEntry }));
    });

    /**
     * TEAL-736 (Sam's BTCUSDT long): 0.919 held, 1.038 resting in auto stop loss's own entries, every stop at the
     * max-loss price. The tighten amends each entry's leg too, so the gate reads the entries at the new price. Priced
     * at the old one, as their row and reservation showed it, every add was "Even the smallest size would take this
     * trade past its max loss", though moving the stop 75 nearer fits the whole add.
     */
    const heldWithOwnEntries = (reserved?: number) => {
      const stop = 43_463.1;
      const entries = [limitEntry(Long, 44_200, 0.5, { id: 'e1' }), limitEntry(Long, 44_000, 0.538, { id: 'e2' })];
      const book = enforcedRiskBook({
        positions: [openPosition(Long, 0.919, 44_512)],
        orders: [
          stopOrder(Long, stop, 0, { id: 'whole', close: true }),
          ...entries.map((entry) => ({ ...entry, stopLoss: stop })),
        ],
        referencePrice: 44_535,
        maxLoss: { kind: 'amount', value: 1_729.2 },
        farthestBrackets: { long: stop },
      });
      return reserved === undefined
        ? book
        : { ...book, bracketStopOf: (o: Order) => (o.id === 'e1' || o.id === 'e2' ? reserved : undefined) };
    };

    it("moves auto stop loss's own entry brackets with the stop, so an add tightens it (TEAL-736)", () => {
      for (const book of [heldWithOwnEntries(), heldWithOwnEntries(43_463.1)]) {
        // the stop sits at the max-loss price: no room without a tighten
        expect(autoStopPrice(book, Long, { stopOrderId: 'whole' })).toMatchObject({ kind: 'price', price: 43_463.1 });
        const result = gateOf(book, Long, marketAt(44_535, 0.136), { stopOrderId: 'whole' });
        expectSentUnchanged(result);
        expect(result.auto).toMatchObject({ kind: 'price', sentSize: 0.136 });
        const { price } = result.auto as { price: number };
        expect(price).toBeGreaterThan(43_463.1);
        expect(price).toBeLessThan(43_600);
        const lossAt = (stop: number) => walkedLoss(book, Long, marketAt(44_535, 0.136), stop);
        expect(lossAt(price)).toBeLessThanOrEqual(1_729.2);
        expect(lossAt(price)).toBeGreaterThan(1_728);
        // the entries count: at the old stop, or two ticks short of the price, the same walk is over the max loss
        expect(lossAt(43_463.1)).toBeGreaterThan(1_729.2);
        expect(lossAt(price - 0.2)).toBeGreaterThan(1_729.2);
      }
    });

    it("keeps a trader's entry bracket, and an entry that filled, at its own stop (TEAL-736)", () => {
      const trader = gateOf(heldWithOwnEntries(), Long, marketAt(44_535, 0.136), {
        stopOrderId: 'whole',
        ...tradersEntry,
      });
      expect(trader.auto).toMatchObject({ kind: 'none', reason: 'noFit' });
      // the trader's brackets bind, not the deepest entry's price, so no entry is named (review of NX #11708)
      expect(trader.auto).not.toHaveProperty('blockedBy');
      const base = heldWithOwnEntries();
      const filled = { ...base, orders: base.orders.map((o) => (o.id === 'e1' ? { ...o, filled: 0.1 } : o)) };
      const kept = autoStopBook(filled, Long, 43_538.6);
      expect(kept.orders.find((o) => o.id === 'e1')?.stopLoss).toBe(43_463.1);
      expect(kept.orders.find((o) => o.id === 'e2')?.stopLoss).toBe(43_538.6);
    });

    it("names no entry where the trader's brackets bind: moving one only fills it nearer, cancelling makes room", () => {
      // the reviewer's book on NX #11708: the trader's entries, each bracketed at 43,463.1
      const add = marketAt(44_535, 0.136);
      const options = { stopOrderId: 'whole', ...tradersEntry };
      const moved = heldWithOwnEntries();
      const nearer = {
        ...moved,
        orders: moved.orders.map((o) => (o.id === 'e2' ? { ...o, price: 44_400 } : o)),
      };
      const nearerAuto = gateOf(nearer, Long, add, options).auto;
      expect(nearerAuto).toMatchObject({ kind: 'none', reason: 'pastMaxLoss' });
      expect(nearerAuto).not.toHaveProperty('blockedBy');
      const cancelled = { ...moved, orders: moved.orders.filter((o) => o.id !== 'e2') };
      expect(gateOf(cancelled, Long, add, options).auto).toMatchObject({ kind: 'price', sentSize: 0.136 });
    });

    it("names no entry where its own partly filled entry's bracket binds: the tighten cannot move it", () => {
      // review of #4348: auto stop loss owns every entry, but a partly filled one keeps its bracket at 43,463.1, so the
      // stop never reaches the deepest entry; moving e2 nearer only makes it worse, cancelling it makes room
      const add = marketAt(44_535, 0.136);
      const options = { stopOrderId: 'whole' };
      const base = heldWithOwnEntries();
      for (const partly of ['e1', 'e2']) {
        // Distinct pending bracket terms keep the exact walk unavailable; duplicate evidence alone no longer does.
        const book = {
          ...base,
          orders: base.orders.map((o) => (o.id === partly ? { ...o, filled: 0.1 } : o)),
          knownStopsOf: (o: Order) => (o.id === partly ? [43_463.1, 43_463.2] : undefined),
        };
        const auto = gateOf(book, Long, add, options).auto;
        expect(auto).toMatchObject({ kind: 'none', reason: 'noFit' });
        expect(auto).not.toHaveProperty('blockedBy');
        const nearer = { ...book, orders: book.orders.map((o) => (o.id === 'e2' ? { ...o, price: 44_400 } : o)) };
        expect(gateOf(nearer, Long, add, options).auto).not.toHaveProperty('blockedBy');
        const cancelled = { ...book, orders: book.orders.filter((o) => o.id !== 'e2') };
        expect(gateOf(cancelled, Long, add, options).auto).toMatchObject({ kind: 'price' });
      }
    });

    it('asks why of the smallest size, not of an add larger than any that fits (review of #4348)', () => {
      // with every bracket movable 1.682 is the largest that fits; asked of 1.7 or 5 the whole order failed on size
      // alone and blamed e2, though one lot fits with every bracket at the stop
      const base = heldWithOwnEntries();
      const partly = {
        ...base,
        orders: base.orders.map((o) => (o.id === 'e1' ? { ...o, filled: 0.1 } : o)),
        knownStopsOf: (o: Order) => (o.id === 'e1' ? [43_463.1, 43_463.2] : undefined),
      };
      const books = [
        { book: partly, options: { stopOrderId: 'whole' } },
        { book: base, options: { stopOrderId: 'whole', ...tradersEntry } },
      ];
      for (const size of [1.7, 5]) {
        expect(gateOf(base, Long, marketAt(44_535, size), { stopOrderId: 'whole' }).auto).toMatchObject({
          kind: 'price',
          sentSize: 1.682,
        });
        for (const { book, options } of books) {
          const auto = gateOf(book, Long, marketAt(44_535, size), options).auto;
          expect(auto).toMatchObject({ kind: 'none', reason: 'noFit' });
          expect(auto).not.toHaveProperty('blockedBy');
        }
      }
      // still named where even one lot does not fit with every bracket at the stop
      const blocked = enforcedRiskBook({
        positions: [openPosition(Long, 0.1, 50_000)],
        orders: [stopOrder(Long, 49_900, 0, { id: 'whole', close: true })],
        referencePrice: 50_000,
        maxLoss: { kind: 'amount', value: 100 },
      });
      expect(autoStopOpening(blocked, Long, [{ price: 49_000, nativeSize: 5 }], { stopOrderId: 'whole' })).toEqual({
        kind: 'none',
        reason: 'noFit',
        blockedBy: { kind: 'entry', price: 49_000 },
      });
    });

    it('names what keeps the stop from sitting nearer when nothing fits (TEAL-736)', () => {
      const longAt = (size: number, maxLoss: number, orders: Order[] = [], reference = 50_000) =>
        enforcedRiskBook({
          positions: [openPosition(Long, size, 50_000)],
          orders: [stopOrder(Long, reference - 100, 0, { id: 'whole', close: true }), ...orders],
          referencePrice: reference,
          maxLoss: { kind: 'amount', value: maxLoss },
        });
      const options = { stopOrderId: 'whole' };
      // the order's own resting leg: a stop fires before an entry at its price fills
      expect(autoStopOpening(longAt(0.1, 100), Long, [{ price: 49_000, nativeSize: 1 }], options)).toEqual({
        kind: 'none',
        reason: 'noFit',
        blockedBy: { kind: 'entry', price: 49_000 },
      });
      // the trade has room, but not even one lot more fits one tick from the market (without the add floor, TEAL-844,
      // which leaves this trade itself over its max loss at the floor's price)
      const tight = longAt(1, 50.1);
      const unfloored = { ...tight, policy: { ...tight.policy, minStopDistancePct: 1e-12 } };
      expect(autoStopOpening(unfloored, Long, marketAt(50_000, 5), options)).toEqual({
        kind: 'none',
        reason: 'noFit',
        blockedBy: { kind: 'market', price: 50_000 },
      });
      // the trade alone has no room: past the market, or past a resting entry
      expect(autoStopOpening(longAt(1, 1_000, [], 45_000), Long, marketAt(45_000, 0.1), options)).toEqual({
        kind: 'none',
        reason: 'pastMaxLoss',
        blockedBy: { kind: 'market', price: 45_000 },
      });
      const resting = longAt(0.1, 100, [limitEntry(Long, 49_000, 0.5, { id: 'e', stopLoss: 48_000 })]);
      expect(autoStopOpening(resting, Long, marketAt(50_000, 0.1), options)).toEqual({
        kind: 'none',
        reason: 'pastMaxLoss',
        blockedBy: { kind: 'entry', price: 49_000 },
      });
      // the default add floor is the nearest tick here, and one lot fails without it too: the market binds, not the floor
      const coarse = { ...longAt(1, 400), lotStep: 100 };
      expect(autoStopOpening(coarse, Long, marketAt(50_000, 500), options)).toEqual({
        kind: 'none',
        reason: 'noFit',
        blockedBy: { kind: 'market', price: 50_000 },
      });
      expect(autoStopOpening(coarse, Long, marketAt(50_000, 100), options)).toEqual({
        kind: 'none',
        reason: 'noFit',
        blockedBy: { kind: 'market', price: 50_000 },
      });
      // one lot fits without the floor: the floor binds, and neither the market nor an entry is blamed
      expect(autoStopOpening({ ...longAt(1, 400), lotStep: 1 }, Long, marketAt(50_000, 5), options)).toEqual({
        kind: 'none',
        reason: 'noFit',
        minStopDistancePct: 0.5,
      });
      // only those two reasons carry it
      expect(autoStopOpening(longAt(0.1, 100), Long, marketAt(50_000, 0.1), options)).not.toHaveProperty('blockedBy');
    });
  });

  describe('2. a one-way order on the other side closes before it opens', () => {
    const book = () => enforcedRiskBook(withStop(Long, 0.1, 60_000, 59_000));
    const candidate = { side: OrderSide.Sell };

    it('keeps the closing part whole and prices only what opens', () => {
      const result = gateOf(book(), Short, marketAt(60_000, 0.15), { candidate });
      expectSentUnchanged(result);
      expect(result.auto).toMatchObject({ kind: 'price', sentSize: 0.15 });
    });

    it('sizes down only past the closing part, which always goes', () => {
      const result = gateOf(book(), Short, marketAt(60_000, 50), { candidate });
      expectSentUnchanged(result);
      const { sentSize } = result.auto as { sentSize: number };
      expect(sentSize).toBeGreaterThan(0.1);
      expect(sentSize).toBeLessThan(50);
    });

    it('sends the close of a flip whose opening fits at no size (re-review B1)', () => {
      const flip = () =>
        enforcedRiskBook({ ...withStop(Short, 0.5, 60_000, 61_000), maxLoss: { kind: 'amount', value: 20 } });
      const buy = { candidate: { side: OrderSide.Buy } };
      expectSentUnchanged(gateOf(flip(), Long, marketAt(60_000, 0.6), buy), '0.6');
      for (const size of [0.7, 1, 5]) {
        const result = gateOf(flip(), Long, marketAt(60_000, size), buy);
        if (result.auto.kind === 'price') {
          expectSentUnchanged(result, `${size}`);
          expect(result.auto.sentSize, `${size}`).toBeGreaterThanOrEqual(0.5);
          continue;
        }
        // no opening size fits: the gate, at the nearest stop, sends the close and says why the rest did not go
        expect(result.auto, `${size}`).toMatchObject({ kind: 'refused', reason: 'exceedsMaxLoss' });
        expect(result.cap!.send, `${size}`).toBe(true);
        if (result.cap!.send) expect(result.cap!.nativeSize, `${size}`).toBeCloseTo(0.5, 9);
      }
    });

    // review of 9fa427f7: the close-only answer itself, where no opening lot fits at any stop
    const expectCloseOnly = (
      result: ReturnType<typeof gateOf>,
      closing: number,
      label: string,
      reason = 'exceedsMaxLoss',
    ) => {
      expect(result.auto, label).toMatchObject({ kind: 'refused', reason });
      expect(result.refuse!.send, label).toBe(false);
      expect(result.cap!.decision, label).toMatchObject({ kind: 'refuse', reason });
      expect(result.cap!.send, label).toBe(true);
      if (!result.cap!.send) return;
      expect(result.cap!.nativeSize, label).toBeCloseTo(closing, 9);
      expect(
        result.cap!.sends.reduce((total, part) => total + part.nativeSize, 0),
        label,
      ).toBeCloseTo(closing, 9);
    };

    it('answers a flip whose opening fits no lot with its close alone (B1, no lot fits)', () => {
      const flip = () =>
        enforcedRiskBook({ ...withStop(Short, 0.5, 60_000, 61_000), maxLoss: { kind: 'amount', value: 0.05 } });
      const buy = { candidate: { side: OrderSide.Buy } };
      for (const size of [0.6, 0.7, 1]) {
        expectCloseOnly(gateOf(flip(), Long, marketAt(60_000, size), buy), 0.5, `${size}`);
      }
    });

    it('answers a flip whose opening side is already past its max loss with its close alone (B1, pastMaxLoss)', () => {
      // a resting buy alone costs the long side more than its $0.05 max loss at any stop (its fees), so the trade is
      // past its max loss before the order adds anything (`pastMaxLoss`); it closes 0.2 of the short first, so the
      // order's own close is the other 0.3
      const flip = () =>
        enforcedRiskBook({
          ...withStop(Short, 0.5, 60_000, 61_000),
          orders: [
            stopOrder(Short, 61_000, 0, { id: 'whole' }),
            limitEntry(Long, 59_000, 0.2, { id: 'deep', stopLoss: 40_000 }),
          ],
          maxLoss: { kind: 'amount', value: 0.05 },
        });
      const buy = { candidate: { side: OrderSide.Buy } };
      // at the nearest stop the gate's own reason: the trade is over its max loss before this order
      for (const size of [0.6, 1]) {
        expectCloseOnly(gateOf(flip(), Long, marketAt(60_000, size), buy), 0.3, `${size}`, 'overRisked');
      }
    });

    it('prices no stop for an order that only closes (review A2, B3)', () => {
      expect(autoStopOpening(book(), Short, marketAt(60_000, 0.05), { candidate })).toEqual({
        kind: 'none',
        reason: 'flat',
      });
    });
  });

  describe('3. liquidation, where the add posts its own margin', () => {
    // review B1: long 0.01 BTC at 60,000, isolated 10x liquidation 54,300, whole stop 59,000, max loss 500
    const book = () =>
      enforcedRiskBook({ maxLoss: { kind: 'amount', value: 500 }, ...withStop(Long, 0.01, 60_000, 59_000) });
    const options = { stopOrderId: 'whole', liquidationPrice: 54_300 };

    it('keeps the stop where the max loss puts it, and sends an add that fits', () => {
      for (const add of [0.05, 0.1, 0.5]) {
        const result = gateOf(book(), Long, marketAt(60_000, add), options);
        expectSentUnchanged(result, `add ${add}`);
        const { price, clampedByLiquidation } = result.auto as { price: number; clampedByLiquidation: boolean };
        // never pulled toward the entry by the add: at the liquidation buffer at most
        expect(price, `add ${add}`).toBeLessThan(59_400);
        if (clampedByLiquidation) expect(price).toBeCloseTo(round(54_300 * 1.005), 6);
      }
    });

    it('moves liquidation with the average entry an add above it raises', () => {
      const result = autoStopOpening(
        enforcedRiskBook({ maxLoss: { kind: 'amount', value: 100_000 }, ...withStop(Long, 0.01, 60_000, 50_000) }),
        Long,
        marketAt(66_000, 0.01),
        options,
      );
      // average entry 63,000: liquidation keeps its 9.5% distance, 57,015, plus the 50 bps buffer
      expect(result).toMatchObject({ kind: 'price', clampedByLiquidation: true });
      expect((result as { price: number }).price).toBeCloseTo(Math.ceil((57_015 * 1.005) / TICK) * TICK, 6);
    });

    it('never moves liquidation away from the market', () => {
      const book = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 100_000 },
        ...withStop(Long, 1, 60_000, 50_000),
      });
      // an add below the entry lowers the average entry, but the stop rests before the add fills
      const result = autoStopPrice(book, Long, { ...options, candidateLegs: marketAt(58_000, 0.5) });
      expect(result).toMatchObject({ kind: 'price', clampedByLiquidation: true });
      expect((result as { price: number }).price).toBeCloseTo(Math.ceil((54_300 * 1.005) / TICK) * TICK, 6);
    });
  });

  describe('4. a refusal no size changes is the gate own, never "data not loaded" or "too big"', () => {
    it('names a resting entry with no readable stop, open or flat, with the gate "Cancel it" (review A1, B2)', () => {
      const naked = limitEntry(Long, 59_500, 0.02, { id: 'naked' });
      const open = enforcedRiskBook({
        ...withStop(Long, 0.1, 60_000, 59_000),
        orders: [stopOrder(Long, 59_000, 0, { id: 'whole' }), naked],
      });
      const flat = enforcedRiskBook({ orders: [naked] });
      for (const [label, book] of [
        ['open', open],
        ['flat', flat],
      ] as const) {
        const result = gateOf(book, Long, marketAt(60_000, 0.01), { stopOrderId: 'whole' });
        expectGateRefusal(result, 'unknownBracket');
        expect(result.cap!.send ? '' : result.cap!.message, label).toContain('Cancel it');
      }
    });

    it('hands a trade with no stop yet, and a stop past the market, to the gate', () => {
      const unstopped = enforcedRiskBook({ positions: [openPosition(Long, 0.1, 60_000)] });
      expectGateRefusal(gateOf(unstopped, Long, marketAt(60_000, 0.01)), 'noStop');
      const pastMarket = enforcedRiskBook({
        positions: [openPosition(Long, 0.1, 60_000)],
        orders: [stopOrder(Long, 59_000, 0, { id: 'whole' }), stopOrder(Long, 60_500, 0.05, { id: 'past' })],
      });
      const result = gateOf(pastMarket, Long, marketAt(60_000, 0.01), { stopOrderId: 'whole' });
      expect(result.auto.kind).not.toBe('none');
      if (result.auto.kind === 'refused') expectGateRefusal(result, result.auto.reason);
    });

    it('keeps pastMaxLoss for a trade already out of room (TEAL-608)', () => {
      const underwater = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 1_000 },
        referencePrice: 97_000,
        positions: [openPosition(Long, 1, 100_000)],
      });
      expect(autoStopOpening(underwater, Long, marketAt(97_000, 0.001))).toEqual({
        kind: 'none',
        reason: 'pastMaxLoss',
        blockedBy: { kind: 'market', price: 97_000 },
      });
    });

    it('sizes an order too big down, wherever far probes cannot be read', () => {
      // the host cannot read a bracket the search moves far out: every probe past 55,000 is a data gap
      const book = {
        ...enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 300 },
          ...withStop(Long, 0.1, 60_000, 58_000),
          orders: [stopOrder(Long, 58_000, 0, { id: 'whole' })],
        }),
        farthestBrackets: {},
      };
      const result = gateOf(book, Long, marketAt(60_000, 5), { stopOrderId: 'whole' });
      expectSentUnchanged(result);
      expect((result.auto as { sentSize: number }).sentSize).toBeLessThan(5);
    });
  });

  describe('5. the budget offers what auto stop loss sends', () => {
    it('reads the available size from autoStopOpening when auto stop loss keeps the side', () => {
      const book = enforcedRiskBook({ maxLoss: { kind: 'amount', value: 200 } });
      const fill = { price: 60_000, marketFilled: true };
      const budget = readEnforcedRiskBudget(book, Long, fill, {});
      // flat with no stop the gate's own budget has nothing to size from; auto stop loss brings the stop
      expect(readEnforcedRiskBudget(book, Long, fill)?.availableSize).toBe(0);
      expect(budget?.availableSize).toBeGreaterThan(0);
      const result = gateOf(book, Long, [{ ...fill, nativeSize: budget!.availableSize! }]);
      expectSentUnchanged(result);
      expect((result.auto as { sentSize: number }).sentSize).toBeCloseTo(budget!.availableSize!, 9);
    });
  });

  describe('6. rounding: a ladder is sent as auto stop loss sized it', () => {
    it('admits the rounded rungs unchanged, including the ladder re-check that must not cap twice', () => {
      const book = enforcedRiskBook({ maxLoss: { kind: 'amount', value: 2 }, attachedStopOnResting: true });
      const legs = [
        { price: 59_900, nativeSize: 0.0013, marketFilled: false },
        { price: 59_700, nativeSize: 0.0037, marketFilled: false },
        { price: 59_500, nativeSize: 0.011, marketFilled: false },
      ];
      const result = gateOf(book, Long, legs);
      expectSentUnchanged(result);
      const { legs: sent } = result.auto as { legs: readonly EnforcedRiskLeg[] };
      for (const leg of sent)
        expect(Math.abs(leg.nativeSize / 0.001 - Math.round(leg.nativeSize / 0.001))).toBeLessThan(1e-6);
      expect(total(sent)).toBeLessThan(total(legs));
    });
  });

  describe('7. a partly stopped side: the host stops the rest before the send (TEAL-563)', () => {
    const partial = (size: number, price: number, id: string) =>
      stopOrder(Long, price, size, { id, extra: { stopScope: OrderStopScope.Position } });

    it('prices an add beside a sized position stop the position outgrew, rather than refusing it', () => {
      // a Bybit Partial stop of 0.001 left behind by a chase fill: the position grew to 0.002
      const book = enforcedRiskBook({
        positions: [openPosition(Long, 0.002, 60_000)],
        orders: [partial(0.001, 59_500, 'partial')],
      });
      const result = gateOf(book, Long, marketAt(60_000, 0.001));
      expectSentUnchanged(result);
      const stopped = autoStopBook(book, Long, result.auto.kind === 'price' ? result.auto.price : NaN);
      const gap = stopped.orders.find((o) => o.id === AUTO_STOP_REMAINDER_ORDER_ID);
      expect(gap).toMatchObject({ reduceOnly: true, extra: { stopScope: OrderStopScope.Position } });
      expect(stopped.nativeRemaining(gap!)).toBeCloseTo(0.001, 12);
    });

    it('tops up only beside sized position stops: a stop of unknown scope still refuses as not fully stopped', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(Long, 0.002, 60_000)],
        orders: [stopOrder(Long, 59_500, 0.001, { id: 'unscoped' })],
      });
      expectGateRefusal(gateOf(book, Long, marketAt(60_000, 0.001)), 'notFullyStopped');
    });

    it('adds nothing where the sized stops already cover the position, or a whole stop does', () => {
      const covered = enforcedRiskBook({
        positions: [openPosition(Long, 0.002, 60_000)],
        orders: [partial(0.001, 59_500, 'a'), partial(0.001, 59_400, 'b')],
      });
      expect(autoStopBook(covered, Long, 59_600).orders.map((o) => o.id)).toEqual(['a', 'b']);
      expectSentUnchanged(gateOf(covered, Long, marketAt(60_000, 0.001)));
    });
  });

  it('a separate walk: the stop and size it returns lose no more than the max loss', () => {
    let checked = 0;
    for (let run = 0; run < 120; run++) {
      const random = seededRandom(run + 621_500);
      const side = random() < 0.5 ? Long : Short;
      const sign = side === Long ? -1 : 1;
      const maxLoss = 20 + random() * 500;
      const book = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: maxLoss },
        ...withStop(
          side,
          lots(0.005 + random() * 0.1),
          round(60_000 + (random() - 0.5) * 300),
          round(60_000 + sign * (50 + random() * 400)),
        ),
      });
      const legs = marketAt(60_000, lots(0.001 + random() * 2));
      const auto = autoStopOpening(book, side, legs, { stopOrderId: 'whole' });
      if (auto.kind !== 'price') continue;
      checked++;
      expect(walkedLoss(book, side, auto.legs, auto.price), `run ${run}`).toBeLessThanOrEqual(maxLoss + 1e-6);
    }
    expect(checked).toBeGreaterThan(60);
  }, 120_000);

  it('property: for any book and order, the host sends what autoStopOpening returned, or the gate refuses as it said', () => {
    let priced = 0;
    let sizedDown = 0;
    let refused = 0;
    for (let run = 0; run < 300; run++) {
      const random = seededRandom(run + 621_000);
      const side = random() < 0.5 ? Long : Short;
      const sign = side === Long ? -1 : 1;
      const other = side === Long ? Short : Long;
      const hedge = random() < 0.25;
      const mode = hedge ? PositionMode.Hedged : PositionMode.OneWay;
      const positions: Position[] = [];
      const orders: Order[] = [];
      const reference = 60_000;
      const open = random() < 0.7;
      if (open) {
        positions.push({
          ...openPosition(side, lots(0.005 + random() * 0.2), round(reference + (random() - 0.5) * 600)),
          positionMode: mode,
        });
        if (random() < 0.8) {
          const sized = random() < 0.25 ? lots(0.001 + random() * 0.1) : 0;
          // half the sized stops are a venue's sized position stop (Bybit Partial), which the host's gap stop tops up
          const scope = sized > 0 && run % 2 === 0 ? { extra: { stopScope: OrderStopScope.Position } } : {};
          orders.push(
            stopOrder(side, round(reference + sign * (100 + random() * 3_000)), sized, { id: 'whole', ...scope }),
          );
        }
      }
      // one-way, a position on the other side: the order closes it first
      const flip = !hedge && !open && random() < 0.4;
      if (flip) {
        positions.push(openPosition(other, lots(0.01 + random() * 0.1), reference));
        orders.push(stopOrder(other, round(reference - sign * 1_500), 0));
      }
      const unread = new Set<string>();
      const reserved = new Map<string, number>();
      const rungs = Math.floor(random() * 3);
      for (let i = 0; i < rungs; i++) {
        const price = round(reference + sign * (50 + random() * 800));
        const id = `entry${i}`;
        const roll = random();
        if (roll < 0.15) unread.add(id);
        else if (roll < 0.3) reserved.set(id, round(price + sign * (500 + random() * 3_000)));
        orders.push(
          limitEntry(side, price, lots(0.001 + random() * 0.03), {
            id,
            ...(unread.has(id) || roll > 0.95 ? {} : { stopLoss: round(price + sign * (20 + random() * 2_000)) }),
          }),
        );
      }
      const book: EnforcedRiskBook = {
        ...enforcedRiskBook({
          maxLoss:
            random() < 0.5
              ? { kind: 'amount', value: 20 + random() * 400 }
              : { kind: 'percentOfAdjustedBalance', value: 0.2 + random() * 2 },
          positions,
          orders,
          referencePrice: reference,
          farthestBrackets:
            random() < 0.5 ? { [side === Long ? 'long' : 'short']: round(reference + sign * 4_000) } : {},
          reduceOnlyMarket: random() < 0.8,
          attachedStopOnResting: random() < 0.7,
        }),
        bracketUnreadOf: (o) => unread.has(o.id),
        bracketStopOf: (o) => reserved.get(o.id),
      };
      const ladder = random() < 0.3;
      const legs: EnforcedRiskLeg[] = ladder
        ? [0, 1, 2].map((i) => ({
            price: round(reference + sign * (20 + i * 150)),
            nativeSize: lots(0.001 + random() * 0.05) + (random() < 0.5 ? 0.0004 : 0),
            marketFilled: false,
          }))
        : [{ price: reference, nativeSize: lots(0.001 + random() * (random() < 0.3 ? 5 : 0.2)), marketFilled: true }];
      const options: Options = {
        ...(orders.some((o) => o.id === 'whole') ? { stopOrderId: 'whole' } : {}),
        ...(open && random() < 0.4 ? { liquidationPrice: round(reference + sign * (1_000 + random() * 8_000)) } : {}),
        candidate: {
          side: side === Long ? OrderSide.Buy : OrderSide.Sell,
          ...(hedge ? { positionSide: side } : {}),
        },
      };
      const result = gateOf(book, side, legs, options);
      // a flip's close always goes (re-review B1): it is never refused whole for its opening part
      if (flip && result.auto.kind === 'none') {
        expect(['flat', 'unknown', 'liquidation'], `run ${run} ${result.auto.reason}`).toContain(result.auto.reason);
      }
      if (result.auto.kind === 'refused') {
        refused++;
        expectGateRefusal(result, result.auto.reason, `run ${run}`);
        continue;
      }
      if (result.auto.kind !== 'price') continue;
      priced++;
      if (result.auto.sentSize < result.auto.requestedSize - 1e-9) sizedDown++;
      expectSentUnchanged(result, `run ${run}`);
    }
    expect(priced).toBeGreaterThan(80);
    expect(sizedDown).toBeGreaterThan(10);
    expect(refused).toBeGreaterThan(10);
  }, 300_000);
});
