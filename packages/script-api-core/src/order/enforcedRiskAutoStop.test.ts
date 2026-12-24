import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskCandidate, EnforcedRiskLeg } from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { OrderSide, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  AUTO_STOP_MAX_ADVERSE_MOVE_BPS,
  autoStopOpening,
  autoStopPrice,
  decideEnforcedRisk,
  readEnforcedRiskBudget,
} from './enforcedRisk';
import { enforcedRiskBook, limitEntry, LINEAR_BTCUSDT, openPosition, stopOrder } from './enforcedRisk.fixtures';
import {
  autoStopPlacesBeforeCancel,
  autoStopUnavailableMessage,
  autoStopVenueSupport,
} from './enforcedRiskAutoStopVenues';
import { frozenMaxLossFor, resolveEnforcedRiskAccount, withEnforcedRiskDefaults } from './enforcedRiskSettings';

/**
 * Auto stop loss (TEAL-517). The oracle never uses `autoStopPrice`'s own world: it builds the book a venue would hold
 * at the returned price (a whole-position stop there, every resting entry's row showing it as its `stopLoss`, a flat
 * side's planned stop there) and asks the gate's existing readers whether that is within the max loss.
 */

const TICK = 0.1;
const Long = PositionSide.Long;
const Short = PositionSide.Short;

const seededRandom = (seed: number) => () => {
  let t = (seed += 0x6d2b79f5);
  t = Math.imul(t ^ (t >>> 15), t | 1);
  t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

const round = (price: number) => Math.round(price / TICK) * TICK;

/** The book the venue holds once auto stop loss has placed and moved everything to `price`. */
const heldAt = (book: EnforcedRiskBook, side: PositionSide, price: number, stopId = 'auto'): EnforcedRiskBook => {
  const entrySide = side === Long ? OrderSide.Buy : OrderSide.Sell;
  const open = book.positions.some((p) => p.side === side && (p.extra?.contractsNative ?? 0) > 0);
  const exitSide = side === Long ? OrderSide.Sell : OrderSide.Buy;
  const reference = book.referencePrice;
  // the host moves every loss-side stop on the side to the price; the whole stop there covers what each closed
  const lossStop = (o: Order) =>
    o.side === exitSide &&
    (o.reduceOnly || o.close === true || o.amount === 0) &&
    (side === Long ? o.price < reference : o.price > reference);
  const orders: Order[] = book.orders
    .filter((o) => o.id !== stopId && !lossStop(o))
    .map((o) => (o.side === entrySide && !o.reduceOnly ? { ...o, stopLoss: price } : o));
  return {
    ...book,
    orders: open
      ? [...orders, { ...stopOrder(side, price, 0, { id: stopId }), symbol: book.ctx.market.symbol }]
      : orders,
    plannedStops: open ? book.plannedStops : { ...book.plannedStops, [side === Long ? 'long' : 'short']: price },
  };
};

/** Within the max loss at `price` by the gate's own reading: the budget, or with legs the gate's admission. */
const withinAt = (book: EnforcedRiskBook, side: PositionSide, price: number, legs: readonly EnforcedRiskLeg[] = []) => {
  const held = heldAt(book, side, price);
  if (legs.length > 0) {
    const candidate: EnforcedRiskCandidate = {
      side: side === Long ? OrderSide.Buy : OrderSide.Sell,
      legs,
      attachedStop: price,
      positionSide: side,
    };
    return decideEnforcedRisk(held, candidate).kind === 'fits';
  }
  const budget = readEnforcedRiskBudget(held, side);
  return budget !== null && budget.committedLoss <= budget.maxLoss + 1e-9;
};

/**
 * An open position as auto stop loss keeps it: with its whole stop, here farther than any price searched, which the
 * host's tighten moves to the price before an opening is sent. Without one the gate refuses `noStop` (TEAL-621).
 */
const kept = (side: PositionSide, size: number, entry: number) => ({
  positions: [openPosition(side, size, entry)],
  orders: [stopOrder(side, side === Long ? 1 : 600_000, 0, { id: 'kept' })],
});

describe('autoStopOpening', () => {
  const lotsOf = (book: EnforcedRiskBook, size: number) => Math.round(size / (book.lotStep ?? 1));

  it('is the auto stop price with the whole order where it fits', () => {
    const book = enforcedRiskBook({ ...kept(Long, 0.1, 60_000) });
    const legs = [{ price: 60_000, nativeSize: 0.05, marketFilled: true }];
    const result = autoStopOpening(book, Long, legs);
    expect(result).toEqual({
      ...autoStopPrice(book, Long, { candidateLegs: legs }),
      legs,
      requestedSize: 0.05,
      sentSize: 0.05,
    });
  });

  it('sizes an order no stop fits down to the most whole lots one does, for each side', () => {
    for (const side of [Long, Short]) {
      const book = enforcedRiskBook({ ...kept(side, 0.1, 60_000) });
      const legs = [{ price: 60_000, nativeSize: 1_000, marketFilled: true }];
      expect(autoStopPrice(book, side, { candidateLegs: legs })).toMatchObject({ kind: 'none', reason: 'noFit' });
      const result = autoStopOpening(book, side, legs);
      if (result.kind !== 'price') throw new Error(`expected a size-down for ${side}`);
      expect(result.requestedSize).toBe(1_000);
      expect(result.sentSize).toBeGreaterThan(0);
      expect(result.sentSize).toBeLessThan(1_000);
      expect(lotsOf(book, result.sentSize) * (book.lotStep ?? 1)).toBeCloseTo(result.sentSize, 12);
      expect(result.price).toBe(side === Long ? 59_700 : 60_300);
      expect(result.minStopDistancePct).toBe(0.5);
      const more = [{ ...legs[0], nativeSize: result.sentSize + (book.lotStep ?? 1) }];
      expect(autoStopPrice(book, side, { candidateLegs: more })).toMatchObject({ kind: 'none', reason: 'noFit' });
      expect(withinAt(book, side, result.price, result.legs)).toBe(true);
    }
  });

  it('sizes down a ladder whose small rung would round to zero lots, keeping it at one lot (review of #4219)', () => {
    const book = enforcedRiskBook({ ...kept(Long, 0.1, 60_000) });
    const legs = [
      { price: 59_900, nativeSize: 0.003, marketFilled: false },
      { price: 59_900, nativeSize: 2.332, marketFilled: false },
    ];
    expect(autoStopPrice(book, Long, { candidateLegs: legs })).toMatchObject({ kind: 'none', reason: 'noFit' });
    const result = autoStopOpening(book, Long, legs);
    if (result.kind !== 'price') throw new Error('expected a size-down');
    expect(result.legs[0].nativeSize).toBeGreaterThanOrEqual(book.lotStep ?? 1);
    expect(result.sentSize).toBeLessThan(result.requestedSize);
    expect(withinAt(book, Long, result.price, result.legs)).toBe(true);
  });

  it('tries the lot floor of an order that is not a whole number of lots', () => {
    const book = enforcedRiskBook({ ...kept(Long, 0.1, 60_000) });
    const single = autoStopOpening(book, Long, [{ price: 60_000, nativeSize: 1_000, marketFilled: true }]);
    if (single.kind !== 'price') throw new Error('expected a size-down');
    // half a lot over the largest fit: never less than that fit (the old search stopped one lot short)
    const offLot = single.sentSize + (book.lotStep ?? 1) / 2;
    const result = autoStopOpening(book, Long, [{ price: 60_000, nativeSize: offLot, marketFilled: true }]);
    if (result.kind !== 'price') throw new Error('expected a size-down');
    expect(result.sentSize).toBeGreaterThanOrEqual(single.sentSize - 1e-12);
  });

  it('scales every leg of a ladder by the same factor, each a whole number of lots', () => {
    const book = enforcedRiskBook({ ...kept(Long, 0.1, 60_000) });
    const legs = [
      { price: 59_900, nativeSize: 300, marketFilled: false },
      { price: 59_800, nativeSize: 600, marketFilled: false },
    ];
    const result = autoStopOpening(book, Long, legs);
    if (result.kind !== 'price') throw new Error('expected a size-down');
    expect(result.legs).toHaveLength(2);
    const [first, second] = result.legs;
    expect(second.nativeSize / first.nativeSize).toBeCloseTo(2, 1);
    for (const leg of result.legs)
      expect(lotsOf(book, leg.nativeSize) * (book.lotStep ?? 1)).toBeCloseTo(leg.nativeSize, 12);
    expect(result.legs.map((leg) => leg.price)).toEqual([59_900, 59_800]);
  });

  it('refuses where nothing fits, and never sizes down a liquidation or unknown refusal', () => {
    const huge = enforcedRiskBook({ ...kept(Long, 1_000, 60_000) });
    const legs = [{ price: 60_000, nativeSize: 1, marketFilled: true }];
    // the position alone already uses all of the max loss, so no size of the order is tried (TEAL-608)
    expect(autoStopOpening(huge, Long, legs)).toMatchObject({ kind: 'none', reason: 'pastMaxLoss' });
    // a trade with room left whose every lot is still too much is the order's own refusal
    const full = enforcedRiskBook({ ...kept(Long, 0.1, 60_000) });
    const fullLegs = [{ price: 60_000, nativeSize: full.lotStep ?? 1, marketFilled: true }];
    // the max loss is exactly the loss with the stop one tick past the market: the trade fits, one more lot does not
    const lossAtNearest = readEnforcedRiskBudget(heldAt(full, Long, round(60_000 - TICK)), Long)?.committedLoss;
    if (lossAtNearest === undefined) throw new Error('fixture needs a readable budget');
    const tight = { ...full, frozenMaxLoss: { long: lossAtNearest } };
    expect(autoStopPrice(tight, Long).kind).toBe('price');
    expect(autoStopOpening(tight, Long, fullLegs)).toEqual({ kind: 'refused', reason: 'overRisked', price: 59_700 });
    expect(autoStopOpening(enforcedRiskBook({ positionsLoaded: false }), Long, legs)).toEqual({
      kind: 'none',
      reason: 'unknown',
    });
  });
});

describe('autoStopPrice', () => {
  it('puts a lone position stop at the farthest tick within the max loss', () => {
    const book = enforcedRiskBook({ positions: [openPosition(Long, 0.1, 60_000)] });
    const result = autoStopPrice(book, Long);
    expect(result.kind).toBe('price');
    if (result.kind !== 'price') return;
    // $100 on 0.1 BTC: roughly $1,000 below entry, less fees and the 5 bps buffer
    expect(result.price).toBeGreaterThan(58_900);
    expect(result.price).toBeLessThan(59_100);
    expect(withinAt(book, Long, result.price)).toBe(true);
    expect(withinAt(book, Long, round(result.price - TICK))).toBe(false);
  });

  it('ignores a closer stop on the side, since auto stop loss moves it to the price too', () => {
    const position = openPosition(Long, 0.1, 60_000);
    const alone = autoStopPrice(enforcedRiskBook({ positions: [position] }), Long);
    const withCloser = enforcedRiskBook({
      positions: [position],
      orders: [
        { ...stopOrder(Long, 59_500, 0, { id: 'whole' }), symbol: 'BTCUSDT' },
        { ...stopOrder(Long, 59_900, 0.05, { id: 'child' }), symbol: 'BTCUSDT' },
      ],
    });
    const result = autoStopPrice(withCloser, Long, { stopOrderId: 'whole' });
    expect(result).toEqual(alone);
    if (result.kind !== 'price') throw new Error('expected a price');
    expect(withinAt(withCloser, Long, result.price)).toBe(true);
  });

  it('reports a stop-limit on the side as its own reason, which a trigger move would leave at its own limit', () => {
    for (const [side, trigger, limit] of [
      [Long, 59_500, 59_400],
      [Long, 59_800, 58_000],
      [Short, 60_200, 62_000],
    ] as const) {
      const book = enforcedRiskBook({
        positions: [openPosition(side, 0.1, 60_000)],
        orders: [
          {
            ...stopOrder(side, trigger, 0, { id: 'whole', extra: { conditionalOrderPrice: limit } }),
            symbol: 'BTCUSDT',
          },
        ],
      });
      expect(autoStopPrice(book, side, { stopOrderId: 'whole' })).toEqual({ kind: 'none', reason: 'stopLimit' });
      expect(autoStopPrice(book, side)).toEqual({ kind: 'none', reason: 'stopLimit' });
      // an opening is not sized down for it: no size makes the stop-limit movable
      const legs = [{ price: 60_000, nativeSize: 0.01, marketFilled: true }];
      expect(autoStopOpening(book, side, legs)).toEqual({ kind: 'none', reason: 'stopLimit' });
    }
  });

  // review of #4316: cancelling the stop-limit cannot help a trade already past its max loss, so it is not the action
  it('reports a trade past its max loss as such, whatever stop-limit it holds', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.1, 60_000)],
      referencePrice: 58_800,
      orders: [
        {
          ...stopOrder(Long, 58_500, 0, { id: 'whole', extra: { conditionalOrderPrice: 58_400 } }),
          symbol: 'BTCUSDT',
        },
      ],
    });
    const pastMaxLoss = { kind: 'none', reason: 'pastMaxLoss', blockedBy: { kind: 'market', price: 58_800 } };
    expect(autoStopPrice(book, Long, { stopOrderId: 'whole' })).toEqual(pastMaxLoss);
    expect(autoStopPrice(book, Long)).toEqual(pastMaxLoss);
    const legs = [{ price: 58_800, nativeSize: 0.01, marketFilled: true }];
    expect(autoStopOpening(book, Long, legs)).toEqual(pastMaxLoss);
  });

  it.each([
    { maxLoss: 1.9, floor: 0.5, expected: { kind: 'none', reason: 'noFit', minStopDistancePct: 0.5 } },
    { maxLoss: 1.9, floor: 2, expected: { kind: 'refused', reason: 'overRisked', minStopDistancePct: 2 } },
    { maxLoss: 2.1, floor: 0.5, expected: { kind: 'none', reason: 'stopLimit' } },
  ])(
    'names the add floor beside a stop-limit as beside a market stop: max loss $maxLoss, floor $floor%',
    ({ maxLoss, floor, expected }) => {
      const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.1 } };
      const bookWith = (extra?: Order['extra']) => {
        const book = enforcedRiskBook({
          market,
          positions: [openPosition(Long, 1, 100, market)],
          orders: [stopOrder(Long, 95, 0, { id: 'whole', ...(extra && { extra }) })],
          maxLoss: { kind: 'amount', value: maxLoss },
          bufferBps: 0,
          referencePrice: 100,
        });
        return { ...book, lotStep: 1, policy: { ...book.policy, minStopDistancePct: floor } as typeof book.policy };
      };
      const legs = [{ price: 101, nativeSize: 5, marketFilled: true }];
      const beside = autoStopOpening(bookWith({ conditionalOrderPrice: 94.9 }), Long, legs);
      const cancelled = autoStopOpening(bookWith(), Long, legs);
      expect(beside).toMatchObject(expected);
      if (cancelled.kind !== 'price') expect(beside).toEqual(cancelled);
    },
  );

  it("asks the host's hooks about the stop-limit's own row, never a copy of it", () => {
    const whole = stopOrder(Long, 59_500, 0, { id: 'whole', extra: { conditionalOrderPrice: 59_400 } });
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.1, 60_000)],
      orders: [{ ...whole, symbol: 'BTCUSDT' }],
    });
    const rows = new Set(book.orders);
    const own = (order: Order) => {
      expect(rows.has(order) || order.id.startsWith('enforced-risk-auto-stop')).toBe(true);
      return order;
    };
    const watched = {
      ...book,
      nativeRemaining: (order: Order) => book.nativeRemaining(own(order)),
      legOf: (order: Order) => void own(order),
    };
    const ownsStop = (order: Order) => rows.has(order);
    const legs = [{ price: 60_000, nativeSize: 0.01, marketFilled: true }];
    expect(autoStopPrice(watched, Long, { ownsStop })).toEqual({ kind: 'none', reason: 'stopLimit' });
    expect(autoStopOpening(watched, Long, legs, { ownsStop })).toEqual({ kind: 'none', reason: 'stopLimit' });
  });

  it('names the stop-limit for an order too big whole when a smaller one fits once it is cancelled', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.1, 60_000)],
      orders: [
        {
          ...stopOrder(Long, 59_500, 0, { id: 'whole', extra: { conditionalOrderPrice: 59_400 } }),
          symbol: 'BTCUSDT',
        },
      ],
    });
    const legs = [{ price: 60_000, nativeSize: 10, marketFilled: true }];
    expect(autoStopPrice(book, Long, { candidateLegs: legs })).toEqual({ kind: 'none', reason: 'noFit' });
    expect(autoStopOpening(book, Long, legs)).toEqual({ kind: 'none', reason: 'stopLimit' });
  });

  it('is not the stop-limit reason for a market stop or a stop-limit on the other side', () => {
    const marketStop = enforcedRiskBook({
      positions: [openPosition(Long, 0.1, 60_000)],
      orders: [{ ...stopOrder(Long, 59_500, 0, { id: 'whole' }), symbol: 'BTCUSDT' }],
    });
    expect(autoStopPrice(marketStop, Long, { stopOrderId: 'whole' }).kind).toBe('price');
    const otherSide = enforcedRiskBook({
      positions: [openPosition(Long, 0.1, 60_000)],
      orders: [
        {
          ...stopOrder(Short, 60_200, 0, { id: 'short', extra: { conditionalOrderPrice: 62_000 } }),
          symbol: 'BTCUSDT',
        },
      ],
    });
    expect(autoStopPrice(otherSide, Long)).not.toEqual({ kind: 'none', reason: 'stopLimit' });
  });

  it('walks a manual whole stop at the price when no stop is named', () => {
    const position = openPosition(Long, 0.1, 60_000);
    const alone = autoStopPrice(enforcedRiskBook({ positions: [position] }), Long);
    const manual = enforcedRiskBook({
      positions: [position],
      orders: [{ ...stopOrder(Long, 59_950, 0, { id: 'manual' }), symbol: 'BTCUSDT' }],
    });
    const result = autoStopPrice(manual, Long);
    expect(result).toEqual(alone);
    if (result.kind !== 'price') throw new Error('expected a price');
    expect(result.price).toBeGreaterThan(1_000);
    expect(withinAt(manual, Long, result.price)).toBe(true);
  });

  it('moves closer as resting entries are added and back as they are cancelled', () => {
    const position = openPosition(Long, 0.1, 60_000);
    const alone = autoStopPrice(enforcedRiskBook({ positions: [position] }), Long);
    const laddered = enforcedRiskBook({
      positions: [position],
      orders: [limitEntry(Long, 59_800, 0.05), limitEntry(Long, 59_600, 0.05)],
    });
    const withLadder = autoStopPrice(laddered, Long);
    expect(alone.kind).toBe('price');
    expect(withLadder.kind).toBe('price');
    if (alone.kind !== 'price' || withLadder.kind !== 'price') return;
    expect(withLadder.price).toBeGreaterThan(alone.price);
    expect(withLadder.price).toBeLessThan(59_600);
    expect(withinAt(laddered, Long, withLadder.price)).toBe(true);
    expect(withinAt(laddered, Long, round(withLadder.price - TICK))).toBe(false);
  });

  it('prices a market add before it is sent, carrying the stop itself (tighten before adding risk)', () => {
    const book = enforcedRiskBook({ ...kept(Long, 0.1, 60_000) });
    const legs = [{ price: 60_000, nativeSize: 0.1, marketFilled: true }];
    const before = autoStopPrice(book, Long);
    const after = autoStopPrice(book, Long, { candidateLegs: legs });
    expect(after.kind).toBe('price');
    if (before.kind !== 'price' || after.kind !== 'price') return;
    expect(after.price).toBeGreaterThan(before.price);
    expect(withinAt(book, Long, after.price, legs)).toBe(true);
    expect(withinAt(book, Long, round(after.price - TICK), legs)).toBe(false);
  });

  it('prices a flat side from its entries, each carrying the price as its own stop', () => {
    const book = enforcedRiskBook({ orders: [limitEntry(Long, 59_900, 0.1)] });
    const result = autoStopPrice(book, Long);
    expect(result.kind).toBe('price');
    if (result.kind !== 'price') return;
    expect(result.price).toBeLessThan(59_900);
    expect(withinAt(book, Long, result.price)).toBe(true);
  });

  it('is flat with nothing to protect, and refuses where no stop past the entries keeps the max loss', () => {
    expect(autoStopPrice(enforcedRiskBook(), Long)).toEqual({ kind: 'none', reason: 'flat' });
    const huge = enforcedRiskBook({ ...kept(Long, 1_000, 60_000) });
    expect(autoStopPrice(huge, Long)).toMatchObject({ kind: 'none', reason: 'pastMaxLoss' });
    expect(autoStopPrice(enforcedRiskBook({ positionsLoaded: false }), Long)).toEqual({
      kind: 'none',
      reason: 'unknown',
    });
  });

  it('holds a frozen max loss rather than the balance', () => {
    const position = openPosition(Long, 0.1, 60_000);
    const live = autoStopPrice(enforcedRiskBook({ positions: [position] }), Long);
    const frozenBook = enforcedRiskBook({ positions: [position], adjustedBalance: 1_000_000 });
    const frozen = autoStopPrice({ ...frozenBook, frozenMaxLoss: { long: 100 } }, Long);
    expect(frozen).toEqual(live);
  });

  it('stays short of liquidation, and refuses when the entries lie past it', () => {
    const position = openPosition(Long, 0.1, 60_000, undefined, { liquidationPrice: 59_500 });
    const book = enforcedRiskBook({ positions: [position] });
    const result = autoStopPrice(book, Long, { liquidationPrice: 59_500 });
    expect(result).toEqual({ kind: 'price', price: 59_797.5, clampedByLiquidation: true });
    const pastLiquidation = enforcedRiskBook({ positions: [position], orders: [limitEntry(Long, 59_700, 0.01)] });
    expect(autoStopPrice(pastLiquidation, Long, { liquidationPrice: 59_500 })).toEqual({
      kind: 'none',
      reason: 'liquidation',
    });
  });

  it('keeps the stop inside the venue band when the max loss exceeds what the trade can lose (Sentry F9H)', () => {
    // Bybit refused a long stop at one tick: "StopLoss(0):1000 < 10_pcnt of base:451101000"
    for (const side of [Long, Short]) {
      const reference = 45_110.1;
      const book = enforcedRiskBook({
        positions: [openPosition(side, 0.001, 45_115.8)],
        maxLoss: { kind: 'amount', value: 1_000 },
        referencePrice: reference,
      });
      const result = autoStopPrice(book, side);
      expect(result.kind).toBe('price');
      if (result.kind !== 'price') return;
      expect(result.clampedByVenueBand).toBe(true);
      expect(result.clampedByLiquidation).toBe(false);
      const band = AUTO_STOP_MAX_ADVERSE_MOVE_BPS / 10_000;
      if (side === Long) {
        expect(result.price).toBeGreaterThanOrEqual(reference * (1 - band));
        expect(result.price).toBeLessThan(reference * (1 - band) + TICK);
      } else {
        expect(result.price).toBeLessThanOrEqual(reference * (1 + band));
        expect(result.price).toBeGreaterThan(reference * (1 + band) - TICK);
      }
      expect(withinAt(book, side, result.price)).toBe(true);
    }
  });

  it('keeps a flat entry attached stop inside the venue band too', () => {
    for (const side of [Long, Short]) {
      const book = enforcedRiskBook({ positions: [], maxLoss: { kind: 'amount', value: 1_000_000 } });
      const legs = [{ price: 60_000, nativeSize: 0.001, marketFilled: true }];
      const result = autoStopOpening(book, side, legs);
      expect(result.kind).toBe('price');
      if (result.kind !== 'price') return;
      expect(result.clampedByVenueBand).toBe(true);
      expect(result.price).toBeGreaterThan(side === Long ? 60_000 * 0.25 - TICK : 60_000);
      expect(result.price).toBeLessThan(side === Long ? 60_000 : 60_000 * 1.75 + TICK);
    }
  });

  it('leaves a stop already inside the band unmarked', () => {
    const book = enforcedRiskBook({ positions: [openPosition(Long, 0.1, 60_000)] });
    const result = autoStopPrice(book, Long);
    expect(result.kind).toBe('price');
    expect(result).not.toHaveProperty('clampedByVenueBand');
  });

  it('with an entry resting past the band, takes the nearest stop the entries allow rather than none (review of #4323)', () => {
    for (const side of [Long, Short]) {
      const entry = side === Long ? 10_000 : 110_000;
      const book = enforcedRiskBook({
        positions: [openPosition(side, 0.001, 60_000)],
        orders: [limitEntry(side, entry, 0.001)],
        maxLoss: { kind: 'amount', value: 1_000_000 },
      });
      const result = autoStopPrice(book, side);
      if (result.kind !== 'price') throw new Error(`expected a price for ${side}`);
      expect(result.price).toBeCloseTo(side === Long ? entry - TICK : entry + TICK, 9);
      expect(result.clampedByLiquidation).toBe(false);
      expect(result.clampedByVenueBand).toBe(true);
      expect(withinAt(book, side, result.price)).toBe(true);
    }
  });

  it("prices an opening's attached stop inside the book's learned band too (review of #11617)", () => {
    const book = enforcedRiskBook({
      positions: [],
      maxLoss: { kind: 'amount', value: 1_000_000 },
      referencePrice: 60_000,
    });
    const legs = [{ price: 60_000, nativeSize: 0.001, marketFilled: true }];
    const result = autoStopOpening({ ...book, autoStopMaxAdverseMoveBps: { short: 4_500 } }, Short, legs);
    expect(result).toMatchObject({ kind: 'price', clampedByVenueBand: true });
    if (result.kind === 'price') expect(result.price).toBeCloseTo(87_000, 6);
    // the other side's band does not apply
    const long = autoStopOpening({ ...book, autoStopMaxAdverseMoveBps: { short: 4_500 } }, Long, legs);
    if (long.kind === 'price') expect(long.price).toBeCloseTo(15_000, 6);
  });

  it('a learned band only tightens the 75% band, and never leaves the side without a stop (TEAL-643)', () => {
    for (const side of [Long, Short]) {
      const reference = 60_000;
      const book = enforcedRiskBook({
        positions: [openPosition(side, 0.001, reference)],
        maxLoss: { kind: 'amount', value: 1_000_000 },
        referencePrice: reference,
      });
      const at = (bps?: number) => {
        const banded = { ...book, autoStopMaxAdverseMoveBps: side === Long ? { long: bps } : { short: bps } };
        const result = autoStopPrice(banded, side);
        if (result.kind !== 'price') throw new Error(`expected a price for ${side}`);
        return result;
      };
      const learned = at(3_000);
      expect(learned.clampedByVenueBand).toBe(true);
      expect(learned.price).toBeCloseTo(side === Long ? 42_000 : 78_000, 6);
      expect(withinAt(book, side, learned.price)).toBe(true);
      // wider than the default band, zero, negative or not a number: the default band holds
      for (const ignored of [9_000, 0, -10, Number.NaN, undefined]) expect(at(ignored).price).toBe(at().price);
    }
    // an entry resting past a learned band keeps the nearest stop the entries allow, never `unknown`
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.001, 60_000)],
      orders: [limitEntry(Long, 40_000, 0.001)],
      maxLoss: { kind: 'amount', value: 1_000_000 },
      referencePrice: 60_000,
    });
    const result = autoStopPrice({ ...book, autoStopMaxAdverseMoveBps: { long: 1_000 } }, Long);
    expect(result).toMatchObject({ kind: 'price', clampedByVenueBand: true });
    if (result.kind === 'price') expect(result.price).toBeCloseTo(40_000 - TICK, 9);
  });

  it('a nearer learned band can price the same stop, so the host compares the price itself (review of #4328)', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.001, 60_000)],
      orders: [limitEntry(Long, 40_000, 0.001)],
      maxLoss: { kind: 'amount', value: 1_000_000 },
      referencePrice: 60_000,
    });
    const at = (bps: number) => autoStopPrice({ ...book, autoStopMaxAdverseMoveBps: { long: bps } }, Long);
    // 3,000 bps learns 2,500 after a generic refusal, yet the entry keeps the stop one tick past it
    expect(at(2_500)).toEqual(at(3_000));
  });

  it('names the band, not liquidation, when the band is nearer than the liquidation clamp', () => {
    const position = openPosition(Long, 0.001, 60_000, undefined, { liquidationPrice: 1_000 });
    const book = enforcedRiskBook({ positions: [position], maxLoss: { kind: 'amount', value: 1_000_000 } });
    const result = autoStopPrice(book, Long, { liquidationPrice: 1_000 });
    expect(result).toEqual({ kind: 'price', price: 15_000, clampedByLiquidation: false, clampedByVenueBand: true });
  });

  it('prices each hedge leg on its own', () => {
    const hedged = (p: Position) => ({ ...p, positionMode: PositionMode.Hedged });
    const book = enforcedRiskBook({
      positions: [hedged(openPosition(Long, 0.1, 60_000)), hedged(openPosition(Short, 0.05, 60_000))],
      orders: [stopOrder(Short, 60_400, 0, { id: 'shortStop' }), limitEntry(Short, 60_200, 0.05)],
    });
    const lone = enforcedRiskBook({ positions: [hedged(openPosition(Long, 0.1, 60_000))] });
    expect(autoStopPrice(book, Long)).toEqual(autoStopPrice(lone, Long));
    const short = autoStopPrice(book, Short, { stopOrderId: 'shortStop' });
    expect(short.kind).toBe('price');
    if (short.kind !== 'price') return;
    expect(short.price).toBeGreaterThan(60_200);
    expect(withinAt(book, Short, short.price)).toBe(true);
    expect(withinAt(book, Short, round(short.price + TICK))).toBe(false);
  });

  it('property: the stop is exactly at the max loss with the position and every entry filled', () => {
    let priced = 0;
    let banded = 0;
    for (let run = 0; run < 400; run++) {
      const random = seededRandom(run + 5_170_001);
      const side = random() < 0.5 ? Long : Short;
      const sign = side === Long ? -1 : 1;
      const hedge = random() < 0.3;
      const mode = hedge ? PositionMode.Hedged : PositionMode.OneWay;
      const positions: Position[] = [];
      if (random() < 0.8) {
        const entry = round(60_000 + (random() - 0.5) * 400);
        positions.push({
          ...openPosition(side, Math.round((0.01 + random() * 0.1) * 1_000) / 1_000, entry),
          positionMode: mode,
        });
      }
      if (hedge) {
        const other = side === Long ? Short : Long;
        positions.push({ ...openPosition(other, 0.05, 60_000), positionMode: mode });
      }
      const orders: Order[] = [];
      // a ladder of resting entries on the loss side, some partly filled
      const rungs = Math.floor(random() * 4);
      for (let i = 0; i < rungs; i++) {
        const price = round(60_000 + sign * (50 + random() * 600));
        const size = Math.max(0.001, Math.round(random() * 50) / 1_000);
        const filled = random() < 0.3 ? Math.floor(size * 500) / 1_000 : 0;
        // an entry sent under auto stop loss carries a stop; one with none the gate cannot price (TEAL-621)
        const stopLoss = random() < 0.85 ? round(price + sign * (20 + random() * 400)) : undefined;
        orders.push(
          limitEntry(side, price, size, {
            filled,
            remaining: Math.round((size - filled) * 1_000) / 1_000,
            ...(stopLoss === undefined ? {} : { stopLoss }),
          }),
        );
      }
      const book = enforcedRiskBook({ positions, orders });
      const legs: EnforcedRiskLeg[] =
        random() < 0.3
          ? [{ price: 60_000, nativeSize: 0.01 + Math.floor(random() * 20) / 1_000, marketFilled: true }]
          : [];
      const result = autoStopPrice(book, side, { candidateLegs: legs });
      // with an order the gate itself prices it, and may refuse for its own reason: enforcedRiskAutoStop.gateParity.test.ts
      if (result.kind === 'refused') {
        expect(legs.length, `run ${run}`).toBeGreaterThan(0);
        continue;
      }
      if (result.kind === 'none') {
        expect(['flat', 'noFit', 'pastMaxLoss']).toContain(result.reason);
        // `noFit` is the order's: the trade without it still has a stop; `pastMaxLoss` is the trade's own (TEAL-608)
        if (result.reason !== 'flat')
          expect(autoStopPrice(book, side).kind === 'price', `run ${run}`).toBe(result.reason === 'noFit');
        if (result.reason === 'flat') expect(positions.some((p) => p.side === side) || orders.length > 0).toBe(false);
        continue;
      }
      priced++;
      const { price } = result;
      // past the deepest entry: a stop fires on a touch, before an entry at its price fills
      for (const order of orders) expect(side === Long ? price < order.price : price > order.price).toBe(true);
      // an order is priced on the book the gate reads, not this held world (TEAL-621)
      if (legs.length > 0) continue;
      expect(withinAt(book, side, price, legs), `run ${run}`).toBe(true);
      if (result.clampedByVenueBand) {
        // the band, not the max loss, holds it: at the band's edge, and a tick farther would still fit
        const band = (AUTO_STOP_MAX_ADVERSE_MOVE_BPS / 10_000) * book.referencePrice;
        expect(Math.abs(price - (book.referencePrice + sign * band)), `run ${run}`).toBeLessThan(TICK);
        banded++;
        continue;
      }
      expect(withinAt(book, side, round(price + sign * TICK), legs), `run ${run}`).toBe(false);
    }
    expect(priced).toBeGreaterThan(200);
    // the band is the exception: a book whose max loss is far above what it can lose
    expect(banded).toBeLessThan(priced / 10);
  }, 120_000);
});

// TEAL-645: auto stop loss owns one stop per side, by tag. A trader's stop is never moved, so the price credits it where
// it rests: the oracle keeps it at its own trigger and size beside the owned whole stop at the returned price.
describe('autoStopPrice with stop ownership', () => {
  const ownsStop = (order: Order) => order.id.startsWith('auto');
  const sign = (side: PositionSide) => (side === Long ? -1 : 1);
  const at = (side: PositionSide, distance: number) => round(60_000 + sign(side) * distance);

  /** The venue's book once auto stop loss holds `price`: only its own stop and entries move; the trader's stay put. */
  const heldOwned = (
    book: EnforcedRiskBook,
    side: PositionSide,
    price: number,
    ownsEntry: (order: Order) => boolean = () => true,
  ): EnforcedRiskBook => {
    const entrySide = side === Long ? OrderSide.Buy : OrderSide.Sell;
    const orders: Order[] = book.orders
      .filter((o) => !ownsStop(o))
      .map((o) => (o.side === entrySide && !o.reduceOnly && ownsEntry(o) ? { ...o, stopLoss: price } : o));
    return {
      ...book,
      orders: [...orders, { ...stopOrder(side, price, 0, { id: 'auto' }), symbol: book.ctx.market.symbol }],
    };
  };
  const withinOwned = (
    book: EnforcedRiskBook,
    side: PositionSide,
    price: number,
    ownsEntry?: (o: Order) => boolean,
  ) => {
    const budget = readEnforcedRiskBudget(heldOwned(book, side, price, ownsEntry), side);
    return budget !== null && budget.committedLoss <= budget.maxLoss + 1e-9;
  };
  const priceOf = (result: ReturnType<typeof autoStopPrice>) => {
    if (result.kind !== 'price') throw new Error(`expected a price, got ${JSON.stringify(result)}`);
    return result.price;
  };
  const traderStop = (side: PositionSide, price: number, size: number, overrides: Partial<Order> = {}) => ({
    ...stopOrder(side, price, size, { id: 'trader', ...overrides }),
    symbol: 'BTCUSDT',
  });

  for (const side of [Long, Short]) {
    const position = openPosition(side, 0.1, 60_000);
    const alone = enforcedRiskBook({ positions: [position] });
    const autoStop = { ...stopOrder(side, at(side, 500), 0, { id: 'auto-whole' }), symbol: 'BTCUSDT' };

    it(`credits a trader's nearer partial stop at its own trigger, farther yet within the max loss (${side})`, () => {
      const book = enforcedRiskBook({
        positions: [position],
        orders: [autoStop, traderStop(side, at(side, 100), 0.05)],
      });
      const loneOwned = priceOf(autoStopPrice(alone, side, { ownsStop }));
      const credited = priceOf(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop }));
      expect(sign(side) * (credited - loneOwned)).toBeGreaterThan(0);
      expect(withinOwned(book, side, credited)).toBe(true);
      expect(withinOwned(book, side, round(credited + sign(side) * TICK))).toBe(false);
      // cancelling the trader's stop tightens the price back
      const cancelled = enforcedRiskBook({ positions: [position], orders: [autoStop] });
      expect(priceOf(autoStopPrice(cancelled, side, { stopOrderId: 'auto-whole', ownsStop }))).toBe(loneOwned);
    });

    it(`credits a trader's stop farther than the price without loosening past the max loss (${side})`, () => {
      const loneOwned = priceOf(autoStopPrice(alone, side, { ownsStop }));
      const book = enforcedRiskBook({
        positions: [position],
        orders: [autoStop, traderStop(side, round(loneOwned + sign(side) * 500), 0.05)],
      });
      const credited = priceOf(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop }));
      expect(credited).toBe(loneOwned);
      expect(withinOwned(book, side, credited)).toBe(true);
      expect(withinOwned(book, side, round(credited + sign(side) * TICK))).toBe(false);
    });

    it(`omitting ownsStop keeps today's price, every loss-side stop owned (${side})`, () => {
      const book = enforcedRiskBook({
        positions: [position],
        orders: [autoStop, traderStop(side, at(side, 100), 0.05)],
      });
      const today = autoStopPrice(book, side, { stopOrderId: 'auto-whole' });
      expect(today).toEqual(autoStopPrice(alone, side));
      expect(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop: undefined })).toEqual(today);
      expect(withinAt(book, side, priceOf(today), [])).toBe(true);
    });

    it(`walks a trader's stop-limit normally rather than calling the price unknown (${side})`, () => {
      const limit = { extra: { conditionalOrderPrice: at(side, 150) } };
      const book = enforcedRiskBook({
        positions: [position],
        orders: [autoStop, traderStop(side, at(side, 100), 0.05, limit)],
      });
      // without ownsStop every loss-side stop is owned, this stop-limit too: its own reason (TEAL-614)
      expect(autoStopPrice(book, side, { stopOrderId: 'auto-whole' })).toEqual({ kind: 'none', reason: 'stopLimit' });
      const credited = priceOf(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop }));
      expect(withinOwned(book, side, credited)).toBe(true);
      expect(withinOwned(book, side, round(credited + sign(side) * TICK))).toBe(false);
      // an owned stop-limit is its own reason, never moved: a move keeps its limit (TEAL-614)
      const ownedLimit = enforcedRiskBook({
        positions: [position],
        orders: [{ ...autoStop, extra: { conditionalOrderPrice: at(side, 600) } }],
      });
      expect(autoStopPrice(ownedLimit, side, { stopOrderId: 'auto-whole', ownsStop })).toEqual({
        kind: 'none',
        reason: 'stopLimit',
      });
    });

    it(`never owns a profit-side take profit that ownsStop accepts (${side})`, () => {
      // an own entry's reduce-only TP leg (BloFin) is accepted by the host's tag check; it is not a stop to move
      const ownTakeProfit = {
        ...stopOrder(side, at(side, -1_000), 0.05, {
          id: 'auto-tp',
          type: OrderType.TakeProfit,
          extra: { conditionalOrderPrice: at(side, -1_000) },
        }),
        symbol: 'BTCUSDT',
      };
      const book = enforcedRiskBook({ positions: [position], orders: [autoStop, ownTakeProfit] });
      const without = enforcedRiskBook({ positions: [position], orders: [autoStop] });
      expect(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop })).toEqual(
        autoStopPrice(without, side, { stopOrderId: 'auto-whole', ownsStop }),
      );
    });

    it(`keeps a trader entry's own stop where ownsEntryBracket declines it (${side})`, () => {
      // flat first (a take profit), the trader's entry fills and its own far stop is all that closes it
      const traderEntry = limitEntry(side, at(side, 200), 0.05, { id: 'trader-entry', stopLoss: at(side, 1_500) });
      const book = enforcedRiskBook({ positions: [openPosition(side, 0.05, 60_000)], orders: [autoStop, traderEntry] });
      const ownsEntryBracket = (entry: Order | { id?: string }) => entry.id !== 'trader-entry';
      const ownsEntry = (o: Order) => o.id !== 'trader-entry';
      const moved = priceOf(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop }));
      expect(withinOwned(book, side, moved)).toBe(true);
      // kept, no auto stop price can hold that entry within the max loss: the venue would not be either
      expect(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop, ownsEntryBracket })).toMatchObject({
        kind: 'none',
        reason: 'pastMaxLoss',
      });
      expect(withinOwned(book, side, moved, ownsEntry)).toBe(false);
      // a near bracket of its own fits, and the oracle agrees with the entry keeping it (the budget's listed worlds
      // also credit that bracket closing its entry first, which the search's walk does not: it may sit a little nearer)
      const near = enforcedRiskBook({
        positions: [openPosition(side, 0.05, 60_000)],
        orders: [autoStop, { ...traderEntry, stopLoss: at(side, 300) }],
      });
      const kept = priceOf(autoStopPrice(near, side, { stopOrderId: 'auto-whole', ownsStop, ownsEntryBracket }));
      expect(withinOwned(near, side, kept, ownsEntry)).toBe(true);
      expect(autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop, ownsEntryBracket: () => true })).toEqual(
        autoStopPrice(book, side, { stopOrderId: 'auto-whole', ownsStop }),
      );
    });
  }
});

describe('frozenMaxLossFor', () => {
  const frozen = {
    main: { BTCUSDT: { long: { value: 80, from: { kind: 'percentOfAdjustedBalance', value: 1 } } } },
  } as const;

  it('holds while the setting it came from is in force, and lapses once it changes', () => {
    expect(frozenMaxLossFor(frozen, 'main', 'BTCUSDT', 'long', { kind: 'percentOfAdjustedBalance', value: 1 })).toBe(
      80,
    );
    expect(
      frozenMaxLossFor(frozen, 'main', 'BTCUSDT', 'long', { kind: 'percentOfAdjustedBalance', value: 2 }),
    ).toBeUndefined();
    expect(frozenMaxLossFor(frozen, 'main', 'BTCUSDT', 'long', { kind: 'amount', value: 1 })).toBeUndefined();
    expect(
      frozenMaxLossFor(frozen, 'main', 'BTCUSDT', 'short', { kind: 'percentOfAdjustedBalance', value: 1 }),
    ).toBeUndefined();
    expect(frozenMaxLossFor(undefined, 'main', 'BTCUSDT', 'long', { kind: 'amount', value: 1 })).toBeUndefined();
  });
});

describe('autoStopPlacesBeforeCancel', () => {
  it('names the sized-stop venues whose amend is a cancel then a new order', () => {
    expect(autoStopVenueSupport('bitrue')).toEqual({ supported: true, stop: 'sized' });
    expect(autoStopPlacesBeforeCancel('bitrue')).toBe(true);
    expect(autoStopPlacesBeforeCancel('bybit')).toBe(false);
    expect(autoStopPlacesBeforeCancel('nonsense')).toBe(false);
  });
});

describe('autoStopVenueSupport', () => {
  // TEAL-621 removed a refusal for venues whose resting closes hold position size: the only one, Bitget, keeps a whole
  // stop, so it was never reached. A venue with that flag and sized stops lands here to be decided, not passed.
  it('keeps a whole stop on every venue whose resting closes hold the position size', () => {
    const locking = Object.entries(exchangeMetadata).filter(([, metadata]) => metadata.reduceOrdersLockPositionSize);
    expect(locking.length).toBeGreaterThan(0);
    for (const [venue] of locking)
      expect([venue, autoStopVenueSupport(venue)]).toEqual([venue, { supported: true, stop: 'whole' }]);
  });

  it('keeps a whole-position stop where the venue reads one, and refuses where the stop cannot move without a gap', () => {
    expect(autoStopVenueSupport('bybit')).toEqual({ supported: true, stop: 'whole' });
    const binance = autoStopVenueSupport('binance');
    expect(binance.supported).toBe(false);
    expect(autoStopUnavailableMessage('Binance', binance)).toMatch(/^Auto stop loss isn't available on Binance yet: /);
    expect(autoStopVenueSupport('asterdex').supported).toBe(false);
    expect(autoStopVenueSupport('nonsense')).toEqual({
      supported: false,
      why: 'it is not a known venue',
      reason: 'unknownVenue',
    });
  });
});

// TEAL-608: "no stop fits" had one reason for two states, so the opening refusal blamed the order's size on a trade that
// was already out of room, and the maintainer's warning could not tell them apart.
describe('autoStopPrice tells a trade past its max loss from an order too big', () => {
  const amount = { kind: 'amount' as const, value: 1_000 };
  // the audit's repro: long 1 BTC from 100,000 with no stop, the mark at 97,000, max loss $1,000
  const underwater = () =>
    enforcedRiskBook({ maxLoss: amount, referencePrice: 97_000, positions: [openPosition(Long, 1, 100_000)] });
  const oneLot = (book: EnforcedRiskBook) => [{ price: 97_000, nativeSize: book.lotStep ?? 1, marketFilled: true }];

  it('names a position already past its max loss, with or without an order', () => {
    const book = underwater();
    expect(autoStopPrice(book, Long)).toMatchObject({ kind: 'none', reason: 'pastMaxLoss' });
    expect(autoStopPrice(book, Long, { candidateLegs: oneLot(book) })).toMatchObject({
      kind: 'none',
      reason: 'pastMaxLoss',
    });
    expect(autoStopOpening(book, Long, oneLot(book))).toMatchObject({ kind: 'none', reason: 'pastMaxLoss' });
  });

  it('names resting entries that alone use all of the max loss the same way', () => {
    // the entry carries its stop, as one sent under auto stop loss does; one with none is the gate's to name
    const book = enforcedRiskBook({ maxLoss: amount, orders: [limitEntry(Long, 59_900, 100, { stopLoss: 59_000 })] });
    expect(autoStopPrice(book, Long)).toMatchObject({ kind: 'none', reason: 'pastMaxLoss' });
    expect(
      autoStopPrice(book, Long, { candidateLegs: [{ price: 60_000, nativeSize: 0.001, marketFilled: true }] }),
    ).toEqual({ kind: 'none', reason: 'pastMaxLoss', blockedBy: { kind: 'entry', price: 59_900 } });
  });

  it('keeps noFit for an order too big on a trade that still has room', () => {
    const book = enforcedRiskBook({ maxLoss: amount, ...kept(Long, 0.1, 60_000) });
    expect(autoStopPrice(book, Long).kind).toBe('price');
    const huge = [{ price: 60_000, nativeSize: 1_000, marketFilled: true }];
    expect(autoStopPrice(book, Long, { candidateLegs: huge })).toMatchObject({ kind: 'none', reason: 'noFit' });
    expect(autoStopOpening(book, Long, huge).kind).toBe('price');
  });

  it('keeps every other refusal as it was', () => {
    expect(autoStopPrice(enforcedRiskBook(), Long)).toEqual({ kind: 'none', reason: 'flat' });
    expect(autoStopPrice({ ...underwater(), positionsLoaded: false }, Long)).toEqual({
      kind: 'none',
      reason: 'unknown',
    });
  });
});

it.each([
  { configured: undefined, price: 99.5, percent: 0.5 },
  { configured: 2, price: 98, percent: 2 },
])('caps a long add at the $percent% minimum stop distance', ({ configured, price, percent }) => {
  const book = enforcedRiskBook(kept(Long, 1, 100));
  const settings = withEnforcedRiskDefaults({
    enabled: true,
    autoStopLoss: true,
    maxLoss: { kind: 'amount', value: 10 },
    bufferBps: 0,
    ...(configured !== undefined ? { minStopDistancePct: configured } : {}),
  });
  const result = autoStopOpening(
    { ...book, referencePrice: 100, policy: resolveEnforcedRiskAccount(settings, 'main') },
    Long,
    [{ price: 100, nativeSize: 20, marketFilled: true }],
  );
  expect(result).toMatchObject({ kind: 'price', price, minStopDistancePct: percent });
  if (result.kind !== 'price') throw new Error('expected a capped add');
  expect(result.sentSize).toBeGreaterThan(0);
  expect(result.sentSize).toBeLessThan(result.requestedSize);
});

it.each([
  [Long, 99.5],
  [Short, 100.5],
] as const)('defaults a direct %s policy to a 0.5%% floor', (side, price) => {
  const book = enforcedRiskBook({
    ...kept(side, 1, 100),
    referencePrice: 100,
    maxLoss: { kind: 'amount', value: 10 },
    bufferBps: 0,
  });
  expect(autoStopOpening(book, side, [{ price: 100, nativeSize: 20, marketFilled: true }])).toMatchObject({
    kind: 'price',
    price,
    minStopDistancePct: 0.5,
  });
});

it('omits the floor notice when the entry already requires the same stop tick', () => {
  const book = enforcedRiskBook({
    ...kept(Long, 1, 100),
    referencePrice: 100,
    maxLoss: { kind: 'amount', value: 10 },
    bufferBps: 0,
  });
  const legs = [{ price: 99.6, nativeSize: 100, marketFilled: false }];
  const result = autoStopOpening(book, Long, legs);
  expect(result).toMatchObject({ kind: 'price', price: 99.5 });
  expect(result).toEqual(
    autoStopOpening(
      {
        ...book,
        policy: { kind: 'enforced', maxLoss: { kind: 'amount', value: 10 }, bufferBps: 0, minStopDistancePct: 0.3 },
      },
      Long,
      legs,
    ),
  );
});

it.each([
  { maxLoss: 2.02, requestedSize: 100, unrestrictedSize: 1, attributedFloor: undefined },
  { maxLoss: 2.02, requestedSize: 1.5, unrestrictedSize: 1.5, attributedFloor: undefined },
  { maxLoss: 2.6, requestedSize: 100, unrestrictedSize: 2, attributedFloor: 0.5 },
])(
  'attributes the floor cap only when more lots fit without it at max loss $maxLoss and size $requestedSize',
  ({ maxLoss, requestedSize, unrestrictedSize, attributedFloor }) => {
    const book = enforcedRiskBook({
      ...kept(Long, 1, 100),
      referencePrice: 100,
      maxLoss: { kind: 'amount', value: maxLoss },
      bufferBps: 0,
    });
    const zeroFeeBook = { ...book, lotStep: 1, ctx: { ...book.ctx, market: { ...book.ctx.market, takerFee: 0 } } };
    const legs = [{ price: 101, nativeSize: requestedSize, marketFilled: true }];
    const result = autoStopOpening(zeroFeeBook, Long, legs);
    expect(result).toMatchObject({ kind: 'price', sentSize: 1, price: 99.5 });
    if (result.kind !== 'price') throw new Error('expected a sized add');
    expect(result.minStopDistancePct).toBe(attributedFloor);
    const legacy = autoStopOpening(
      {
        ...zeroFeeBook,
        policy: {
          kind: 'enforced',
          maxLoss: { kind: 'amount', value: maxLoss },
          bufferBps: 0,
          minStopDistancePct: 1e-12,
        },
      },
      Long,
      legs,
    );
    expect(legacy).toMatchObject({ kind: 'price', sentSize: unrestrictedSize });
  },
);

it.each([
  { maxLoss: 1.9, floor: 1e-12, expected: { kind: 'price', sentSize: 1 } },
  { maxLoss: 1.9, floor: undefined, expected: { kind: 'none', reason: 'noFit', minStopDistancePct: 0.5 } },
  // at a 2% floor the position alone loses 2: the gate refuses there, and the host decides it on the real book
  { maxLoss: 1.9, floor: 2, expected: { kind: 'refused', price: 98, reason: 'overRisked', minStopDistancePct: 2 } },
  // no lot fits without the floor either, so the refusal is the max loss's, not the floor's
  { maxLoss: 1, floor: undefined, expected: { kind: 'none', reason: 'noFit' } },
  { maxLoss: 0.45, floor: undefined, expected: { kind: 'refused', price: 99.5, reason: 'overRisked' } },
])(
  'names the floor on a no-fit only when it alone kept every lot out ($maxLoss, $floor)',
  ({ maxLoss, floor, expected }) => {
    // TEAL-844: long 1 @ 100, an add at 101; at the 0.5% floor one lot loses 0.5 + 1.5 = 2, closer it loses less
    const book = enforcedRiskBook({
      ...kept(Long, 1, 100),
      referencePrice: 100,
      maxLoss: { kind: 'amount', value: maxLoss },
      bufferBps: 0,
    });
    if (book.policy.kind !== 'enforced') throw new Error('expected an enforced policy');
    const zeroFeeBook = {
      ...book,
      lotStep: 1,
      policy: { ...book.policy, ...(floor !== undefined && { minStopDistancePct: floor }) },
      ctx: { ...book.ctx, market: { ...book.ctx.market, takerFee: 0 } },
    };
    const legs = [{ price: 101, nativeSize: 100, marketFilled: true }];
    const result = autoStopOpening(zeroFeeBook, Long, legs);
    expect(result).toMatchObject(expected);
    if (!('minStopDistancePct' in expected)) expect(result).not.toHaveProperty('minStopDistancePct');
    // only the opening names the floor: where it sizes nothing, autoStopPrice answers the same kind without it
    const priced = autoStopPrice(zeroFeeBook, Long, { candidateLegs: legs });
    if (result.kind !== 'price') expect(priced.kind).toBe(result.kind);
    expect(priced).not.toHaveProperty('minStopDistancePct');
  },
);

// Codex review of #4414 (CX-F3): a search cut short by its probe cap does not blame the floor while one lot fits
it('does not name the floor when the probe cap ends a search that one lot would pass', () => {
  const book = enforcedRiskBook({
    ...kept(Long, 1, 100),
    referencePrice: 100,
    maxLoss: { kind: 'amount', value: 2.02 },
    bufferBps: 0,
  });
  const zeroFeeBook = { ...book, lotStep: 1, ctx: { ...book.ctx, market: { ...book.ctx.market, takerFee: 0 } } };
  expect(autoStopOpening(zeroFeeBook, Long, [{ price: 101, nativeSize: 1, marketFilled: true }]).kind).toBe('price');
  const result = autoStopOpening(zeroFeeBook, Long, [{ price: 101, nativeSize: 2 ** 33, marketFilled: true }]);
  expect(result).toEqual({ kind: 'none', reason: 'noFit' });
});

// Codex review of #4414 (CX-F2): a binding floor that rounds to no price still names itself
it('names a floor that rounds to no price', () => {
  const market = { ...enforcedRiskBook().ctx.market, precision: { amount: 1, price: 1 }, takerFee: 0 };
  const book = enforcedRiskBook({
    ...kept(Long, 1, 3),
    market,
    referencePrice: 3,
    bufferBps: 0,
    maxLoss: { kind: 'amount', value: 2.5 },
  });
  if (book.policy.kind !== 'enforced') throw new Error('expected an enforced policy');
  const floored = { ...book, lotStep: 1, policy: { ...book.policy, minStopDistancePct: 74 } };
  expect(autoStopOpening(floored, Long, [{ price: 3, nativeSize: 1, marketFilled: true }])).toEqual({
    kind: 'none',
    reason: 'noFit',
    minStopDistancePct: 74,
  });
  // review of #4414 at 7480589: with no tick to stand at, an order that closes part first is never refused at price 0
  expect(
    autoStopOpening(floored, Long, [{ price: 3, nativeSize: 3, marketFilled: true }], {
      candidate: { side: OrderSide.Sell },
    }),
  ).toEqual({ kind: 'none', reason: 'noFit' });
});

it.each([
  { side: Long, price: 2.189, floor: undefined },
  { side: Short, price: 2.211, floor: undefined },
  { side: Long, price: 2.189, floor: 0.5 },
  { side: Short, price: 2.211, floor: 0.5 },
])('keeps an exact $side floor on its price tick ($floor)', ({ side, price, floor }) => {
  const market = {
    ...enforcedRiskBook().ctx.market,
    precision: { amount: 1, price: 0.001 },
    takerFee: 0,
  };
  const book = enforcedRiskBook({
    ...kept(side, 1, 2.2),
    market,
    referencePrice: 2.2,
    bufferBps: 0,
    maxLoss: { kind: 'amount', value: 0.023 },
  });
  if (book.policy.kind !== 'enforced') throw new Error('expected an enforced policy');
  const legs = [{ price: 2.2, nativeSize: 1, marketFilled: true }];
  const onTick = { ...book, policy: { ...book.policy, minStopDistancePct: floor } };
  expect(autoStopOpening(onTick, side, legs)).toMatchObject({ kind: 'price', sentSize: 1, price });

  const betweenTicks = { ...book, policy: { ...book.policy, minStopDistancePct: 0.50001 } };
  expect(autoStopOpening(betweenTicks, side, legs)).toMatchObject({ kind: 'none', reason: 'noFit' });
});
