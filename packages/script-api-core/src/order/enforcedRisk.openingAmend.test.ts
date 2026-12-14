import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook } from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideOpeningAmend, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, LINEAR_BTCUSDT, openPosition, stopOrder } from './enforcedRisk.fixtures';

const LONG = PositionSide.Long;
const SHORT = PositionSide.Short;
const LOT = LINEAR_BTCUSDT.precision.amount;
const TICK = LINEAR_BTCUSDT.precision.price;
const LOSS_EPSILON = 5e-7;

/** Long 0.05 @ 60,000 stopped at 59,000, a buy for 0.02 resting at 59,800 bracketed at 59,000; max loss 100. */
const longBook = (overrides: Parameters<typeof enforcedRiskBook>[0] = {}) =>
  enforcedRiskBook({
    positions: [openPosition(LONG, 0.05, 60_000)],
    orders: [
      stopOrder(LONG, 59_000, 0, { id: 'stop' }),
      limitEntry(LONG, 59_800, 0.02, { id: 'entry', stopLoss: 59_000 }),
    ],
    ...overrides,
  });

/** The mirror: short 0.05 @ 60,000 stopped at 61,000, a sell for 0.02 resting at 60,200 bracketed at 61,000. */
const shortBook = (overrides: Parameters<typeof enforcedRiskBook>[0] = {}) =>
  enforcedRiskBook({
    positions: [openPosition(SHORT, 0.05, 60_000)],
    orders: [
      stopOrder(SHORT, 61_000, 0, { id: 'stop' }),
      limitEntry(SHORT, 60_200, 0.02, { id: 'entry', stopLoss: 61_000 }),
    ],
    ...overrides,
  });

/** The book as it reads once the venue holds the amend: the test's own projection, independent of the core's. */
const amendedBook = (book: EnforcedRiskBook, orderId: string, nativeSize: number, price: number): EnforcedRiskBook => ({
  ...book,
  orders: book.orders.map((row) =>
    row.id === orderId ? { ...row, price, extra: { ...row.extra, remainingNative: nativeSize } } : row,
  ),
});

const lossAt = (book: EnforcedRiskBook, side: PositionSide, nativeSize: number, price: number) =>
  readEnforcedRiskBudget(amendedBook(book, 'entry', nativeSize, price), side)?.committedLoss ?? NaN;

const fits = (book: EnforcedRiskBook, side: PositionSide, nativeSize: number, price: number) => {
  const budget = readEnforcedRiskBudget(amendedBook(book, 'entry', nativeSize, price), side);
  return (
    budget !== null && Number.isFinite(budget.committedLoss) && budget.committedLoss <= budget.maxLoss + LOSS_EPSILON
  );
};

const rowOf = (book: EnforcedRiskBook): Order => book.orders.find((row) => row.id === 'entry')!;

describe('decideOpeningAmend (TEAL-476): a risk-adding amend of a resting entry is capped to what fits', () => {
  for (const [side, book, worse] of [
    [LONG, longBook, (price: number, by: number) => price + by],
    [SHORT, shortBook, (price: number, by: number) => price - by],
  ] as const) {
    describe(side, () => {
      const from = rowOf(book()).price;

      it('a smaller amend at the same price passes without reading the book', () => {
        expect(
          decideOpeningAmend(
            book({ positionsLoaded: false }),
            { orderId: 'entry', toPrice: from, toNativeSize: 0.01 },
            'refuse',
          ),
        ).toEqual({ kind: 'allow' });
      });

      it('a larger amend that fits passes as asked', () => {
        expect(decideOpeningAmend(book(), { orderId: 'entry', toPrice: from, toNativeSize: 0.03 }, 'refuse')).toEqual({
          kind: 'allow',
        });
      });

      for (const mode of ['snap', 'refuse'] as const) {
        it(`a larger amend past the max loss is capped to the most whole lots that fit (${mode})`, () => {
          const decision = decideOpeningAmend(book(), { orderId: 'entry', toPrice: from, toNativeSize: 0.2 }, mode);
          expect(decision).toMatchObject({ kind: 'cap', price: from });
          if (decision.kind !== 'cap') return;
          // brute force: the capped size fits, one lot more does not, and it is a whole number of lots
          expect(fits(book(), side, decision.nativeSize, from)).toBe(true);
          expect(fits(book(), side, decision.nativeSize + LOT, from)).toBe(false);
          expect(Math.abs(decision.nativeSize / LOT - Math.round(decision.nativeSize / LOT))).toBeLessThan(1e-9);
          expect(decision.nativeSize).toBeGreaterThan(0.02);
          expect(decision.nativeSize).toBeLessThan(0.2);
          expect(decision.committedLoss).toBeLessThanOrEqual(decision.maxLoss + LOSS_EPSILON);
          expect(decision.message).toContain('Size capped');
        });
      }

      it('refuses where not one more lot fits', () => {
        // the order already uses the whole budget: find that size, then ask for more
        let full = 0.02;
        while (fits(book(), side, full + LOT, from)) full += LOT;
        const atFull = amendedBook(book(), 'entry', full, from);
        const decision = decideOpeningAmend(
          atFull,
          { orderId: 'entry', toPrice: from, toNativeSize: full + 5 * LOT },
          'snap',
        );
        expect(decision).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      });

      it('over-risked, a larger amend refuses', () => {
        const over = book({ maxLoss: { kind: 'amount', value: 50 } });
        expect(decideOpeningAmend(over, { orderId: 'entry', toPrice: from, toNativeSize: 0.03 }, 'snap')).toMatchObject(
          {
            kind: 'refuse',
            reason: 'overRisked',
          },
        );
      });

      /** The entry resting at 0.05, which fits at its price; 150 worse it does not. */
      const at05 = () => amendedBook(book(), 'entry', 0.05, from);

      it("a person's price-worsening amend pulls the price back to the farthest tick that fits", () => {
        const size = 0.05;
        const toPrice = worse(from, 150);
        expect(fits(book(), side, size, from)).toBe(true);
        expect(fits(book(), side, size, toPrice)).toBe(false);
        const decision = decideOpeningAmend(at05(), { orderId: 'entry', toPrice, toNativeSize: size }, 'snap');
        expect(decision).toMatchObject({ kind: 'cap', adjusted: 'price', nativeSize: size });
        if (decision.kind !== 'cap') return;
        expect(fits(book(), side, size, decision.price)).toBe(true);
        expect(fits(book(), side, size, worse(decision.price, TICK))).toBe(false);
        expect(Math.abs(decision.price / TICK - Math.round(decision.price / TICK))).toBeLessThan(1e-6);
        expect(decision.message).toContain('Price moved');
      });

      it("a program's price-worsening amend refuses, naming the farthest price that fits", () => {
        const amend = { orderId: 'entry', toPrice: worse(from, 150), toNativeSize: 0.05 };
        const decision = decideOpeningAmend(at05(), amend, 'refuse');
        expect(decision).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        if (decision.kind !== 'refuse') return;
        const snapped = decideOpeningAmend(at05(), amend, 'snap');
        expect(snapped.kind).toBe('cap');
        if (snapped.kind !== 'cap') return;
        expect(decision.fittingPrice).toBe(snapped.price);
        expect(decision.message).toContain(String(snapped.price));
      });

      for (const mode of ['snap', 'refuse'] as const) {
        it(`a larger amend that also moves the price is capped at the asked price (${mode})`, () => {
          // review B: a better price with a larger size is a larger opening there, capped as one
          const toPrice = worse(from, -100);
          const decision = decideOpeningAmend(book(), { orderId: 'entry', toPrice, toNativeSize: 0.2 }, mode);
          expect(decision).toMatchObject({ kind: 'cap', adjusted: 'size', price: toPrice });
          if (decision.kind !== 'cap') return;
          expect(decision.nativeSize).toBeGreaterThan(0.02);
          expect(decision.committedLoss).toBeLessThanOrEqual(decision.maxLoss + LOSS_EPSILON);
        });
      }

      it("at the full budget, a program's price move refuses and a person's moves no farther than fits", () => {
        let full = 0.02;
        while (fits(book(), side, full + LOT, from)) full += LOT;
        const atFull = amendedBook(book(), 'entry', full, from);
        const amend = { orderId: 'entry', toPrice: worse(from, 50), toNativeSize: full };
        expect(decideOpeningAmend(atFull, amend, 'refuse')).toMatchObject({ kind: 'refuse' });
        const snapped = decideOpeningAmend(atFull, amend, 'snap');
        if (snapped.kind === 'cap') expect(fits(book(), side, full, snapped.price)).toBe(true);
        else expect(snapped.kind).toBe('refuse');
      });

      it('a stop or close row is not an opening amend (review A)', () => {
        for (const amend of [
          { orderId: 'stop', toPrice: worse(from, -9_000), toNativeSize: 0 },
          { orderId: 'stop', toPrice: worse(from, -800), toNativeSize: 0.5 },
        ]) {
          expect(decideOpeningAmend(book(), amend, 'snap')).toMatchObject({
            kind: 'refuse',
            reason: 'notOpeningOrder',
            message: "Order not changed. This order doesn't open or add to a position, so it can't be changed here.",
          });
        }
      });

      it('with the mode off, nothing is refused (review B)', () => {
        const off: EnforcedRiskBook = { ...book(), policy: { kind: 'off' } as EnforcedRiskBook['policy'] };
        expect(decideOpeningAmend(off, { orderId: 'nope', toPrice: from, toNativeSize: NaN }, 'refuse')).toEqual({
          kind: 'allow',
        });
      });

      it('an unreadable size refuses; a missing order refuses', () => {
        expect(
          decideOpeningAmend(book(), { orderId: 'entry', toPrice: from, toNativeSize: NaN }, 'snap'),
        ).toMatchObject({
          kind: 'refuse',
          reason: 'unknownSize',
        });
        expect(
          decideOpeningAmend(book(), { orderId: 'nope', toPrice: from, toNativeSize: 0.03 }, 'snap'),
        ).toMatchObject({
          kind: 'refuse',
          reason: 'orderNotFound',
        });
      });

      it('the row keeps its reservation hooks, keyed by the row object (review B)', () => {
        // a reserved bracket farther than the row's own stop, which only the hook knows
        const base = book();
        const row = rowOf(base);
        const reserved = side === LONG ? 58_900 : 61_100;
        const hooked = (b: EnforcedRiskBook, held: Order): EnforcedRiskBook => ({
          ...b,
          bracketStopOf: (order) => (order === held ? reserved : undefined),
        });
        const decision = decideOpeningAmend(
          hooked(base, row),
          { orderId: 'entry', toPrice: from, toNativeSize: 0.2 },
          'refuse',
        );
        if (decision.kind !== 'cap') throw new Error('expected a cap');
        const capped = { ...row, extra: { ...row.extra, remainingNative: decision.nativeSize } };
        const expected = hooked({ ...base, orders: base.orders.map((o) => (o === row ? capped : o)) }, capped);
        expect(decision.committedLoss).toBeCloseTo(readEnforcedRiskBudget(expected, side)!.committedLoss, 6);
        // without the hook the same size reads less: the cap used it
        expect(decision.committedLoss).toBeGreaterThan(lossAt(base, side, decision.nativeSize, from) + 1);
      });
    });
  }

  /** Zero fee and buffer: long 0.05 @ 60,000 stopped at 59,000 with a buy for 0.02 at 59,800 bracketed there; max 100. */
  const zeroCostBook = (entry: Partial<Order> = {}) => {
    const market = { ...LINEAR_BTCUSDT, takerFee: 0 };
    return enforcedRiskBook({
      market,
      bufferBps: 0,
      maxLoss: { kind: 'amount', value: 100 },
      positions: [openPosition(LONG, 0.05, 60_000, market)],
      orders: [
        stopOrder(LONG, 59_000, 0, { id: 'stop' }),
        limitEntry(LONG, 59_800, 0.02, { id: 'entry', stopLoss: 59_000, ...entry }),
      ],
    });
  };

  it('review A: a larger order at a better price counts the old terms that may fill inside the replace gap', () => {
    // 0.02 may fill at 59,800 before the replace lands, then 0.07 at 59,500: 50 + 16 + 35 = 101
    for (const mode of ['snap', 'refuse'] as const) {
      const decision = decideOpeningAmend(
        zeroCostBook(),
        { orderId: 'entry', toPrice: 59_500, toNativeSize: 0.09 },
        mode,
      );
      expect(decision.kind).not.toBe('allow');
      if (decision.kind !== 'cap') continue;
      const atOld = Math.min(0.02, decision.nativeSize);
      expect(50 + atOld * 800 + (decision.nativeSize - atOld) * 500).toBeLessThanOrEqual(100 + 1e-6);
    }
  });

  it('review A: a stop-limit entry is priced at its limit, which its amend must name', () => {
    const book = zeroCostBook({ type: OrderType.Conditional, price: 59_800, extra: { conditionalOrderPrice: 59_850 } });
    expect(decideOpeningAmend(book, { orderId: 'entry', toPrice: 59_950, toNativeSize: 0.02 }, 'snap')).toMatchObject({
      kind: 'refuse',
      reason: 'noPrice',
    });
    // trigger and limit dragged together: 50 + 0.02 × 1,000 + … the limit decides, and 59,990 for 0.06 is over
    expect(
      decideOpeningAmend(book, { orderId: 'entry', toPrice: 59_940, toNativeSize: 0.06, toLimitPrice: 59_990 }, 'snap'),
    ).toMatchObject({ kind: 'cap', adjusted: 'size' });
    expect(
      decideOpeningAmend(book, { orderId: 'entry', toPrice: 59_940, toNativeSize: 0.02, toLimitPrice: 59_990 }, 'snap'),
    ).toEqual({ kind: 'allow' });
    // a limit move past the max loss at the same size is never searched: refused in either mode
    const at055 = amendedBook(book, 'entry', 0.055, 59_800);
    for (const mode of ['snap', 'refuse'] as const) {
      expect(
        decideOpeningAmend(
          at055,
          { orderId: 'entry', toPrice: 59_800, toNativeSize: 0.055, toLimitPrice: 59_990 },
          mode,
        ),
      ).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
    }
  });

  it('review round 2: a limit equal to its trigger is still a limit, and its move is priced', () => {
    // 0.055 limited at its 59,800 trigger reads 94; at a 59,990 limit it reads 104.45
    const book = amendedBook(
      zeroCostBook({ type: OrderType.Conditional, price: 59_800, extra: { conditionalOrderPrice: 59_800 } }),
      'entry',
      0.055,
      59_800,
    );
    expect(decideOpeningAmend(book, { orderId: 'entry', toPrice: 59_810, toNativeSize: 0.055 }, 'snap')).toMatchObject({
      kind: 'refuse',
      reason: 'noPrice',
    });
    for (const toPrice of [59_800, 59_810]) {
      for (const mode of ['snap', 'refuse'] as const) {
        expect(
          decideOpeningAmend(book, { orderId: 'entry', toPrice, toNativeSize: 0.055, toLimitPrice: 59_990 }, mode),
        ).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      }
    }
    // from 0.02, a larger order at the new limit caps to what fits there (0.05)
    const capped = decideOpeningAmend(
      zeroCostBook({ type: OrderType.Conditional, price: 59_800, extra: { conditionalOrderPrice: 59_800 } }),
      { orderId: 'entry', toPrice: 59_800, toNativeSize: 0.08, toLimitPrice: 59_990 },
      'refuse',
    );
    expect(capped).toMatchObject({ kind: 'cap', adjusted: 'size' });
    // priced at the new limit: 50 + size × 990 within 100
    if (capped.kind === 'cap') expect(50 + capped.nativeSize * 990).toBeLessThanOrEqual(100 + 1e-6);
  });

  it('review round 2: a trigger entry gaining a limit is priced at it', () => {
    const book = zeroCostBook({ type: OrderType.Conditional, price: 59_800 });
    const decision = decideOpeningAmend(
      book,
      { orderId: 'entry', toPrice: 59_800, toNativeSize: 0.06, toLimitPrice: 59_990 },
      'refuse',
    );
    expect(decision).toMatchObject({ kind: 'cap', adjusted: 'size' });
    if (decision.kind === 'cap') expect(50 + decision.nativeSize * 990).toBeLessThanOrEqual(100 + 1e-6);
  });

  it('review round 3: on an unbounded trade only an amend that leaves it bounded within the max loss passes', () => {
    // the buy at 58,900 fills past the stop at 59,000: unbounded
    const book = zeroCostBook({ price: 58_900 });
    expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBe(Infinity);
    for (const mode of ['snap', 'refuse'] as const) {
      expect(decideOpeningAmend(book, { orderId: 'entry', toPrice: 59_800, toNativeSize: 0.02 }, mode)).toEqual({
        kind: 'allow',
      });
      expect(decideOpeningAmend(book, { orderId: 'entry', toPrice: 58_950, toNativeSize: 0.02 }, mode)).toMatchObject({
        kind: 'refuse',
        reason: 'overRisked',
      });
    }
  });

  it('property: a capped amend never takes committed loss past the max loss, inside the replace gap too', () => {
    // seeded LCG so the sample is reproducible
    let seed = 476_001;
    const rand = () => {
      seed = (seed * 1_103_515_245 + 12_345) % 2_147_483_648;
      return seed / 2_147_483_648;
    };
    // zero fee and buffer, a whole stop and every entry bracketed at it: loss is Σ size × distance to the stop
    const market = { ...LINEAR_BTCUSDT, takerFee: 0 };
    let checked = 0;
    for (let run = 0; run < 300; run++) {
      const side = rand() < 0.5 ? LONG : SHORT;
      const dir = side === LONG ? 1 : -1;
      const stop = 60_000 - dir * (200 + Math.round(rand() * 1_500));
      const held = Math.round(rand() * 40) * LOT;
      const entryPrice = 60_000 - dir * Math.round(rand() * 100);
      const restingPrice = Math.round((60_000 - dir * (50 + rand() * (Math.abs(60_000 - stop) - 100))) * 10) / 10;
      const restingSize = (1 + Math.round(rand() * 20)) * LOT;
      const maxLoss = 20 + Math.round(rand() * 120);
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        maxLoss: { kind: 'amount', value: maxLoss },
        positions: held > 0 ? [openPosition(side, held, entryPrice, market)] : [],
        plannedStops: side === LONG ? { long: stop } : { short: stop },
        orders: [
          stopOrder(side, stop, 0, { id: 'stop' }),
          limitEntry(side, restingPrice, restingSize, { id: 'entry', stopLoss: stop }),
        ],
      });
      const budget = readEnforcedRiskBudget(book, side);
      if (!budget || !Number.isFinite(budget.committedLoss) || budget.committedLoss > maxLoss) continue;
      // worse (toward the market) or better (toward the stop), staying between them
      const priceMove = rand() < 0.4 ? 0 : Math.round((rand() * 800 - 400) * 10) / 100;
      const toPrice = Math.round((restingPrice + dir * priceMove) * 10) / 10;
      if (dir * (toPrice - stop) <= 0 || dir * (60_000 - toPrice) <= 0) continue;
      const toNativeSize = restingSize + (1 + Math.round(rand() * 200)) * LOT;
      const mode = rand() < 0.5 ? 'snap' : 'refuse';
      const decision = decideOpeningAmend(book, { orderId: 'entry', toPrice, toNativeSize }, mode);
      if (decision.kind === 'refuse') continue;
      const price = decision.kind === 'cap' ? decision.price : toPrice;
      const size = decision.kind === 'cap' ? decision.nativeSize : toNativeSize;
      // the replace gap: any part of the old order may fill at the old price before the new terms land
      for (const share of [0, 0.25, 0.5, 1]) {
        const atOld = Math.min(restingSize, size) * share;
        const venueLoss =
          held * Math.abs(entryPrice - stop) +
          atOld * Math.abs(restingPrice - stop) +
          (size - atOld) * Math.abs(price - stop);
        expect(venueLoss).toBeLessThanOrEqual(maxLoss + 1e-6);
      }
      if (decision.kind === 'cap' && decision.price === toPrice) {
        // brute force: one more lot does not fit, every lot paying no better than the old terms (the replace gap)
        const perLot = Math.max(Math.abs(price - stop), Math.abs(restingPrice - stop));
        const more = held * Math.abs(entryPrice - stop) + (decision.nativeSize + LOT) * perLot;
        expect(more).toBeGreaterThan(maxLoss - 1e-6);
      }
      checked++;
    }
    expect(checked).toBeGreaterThan(100);
  });
});
