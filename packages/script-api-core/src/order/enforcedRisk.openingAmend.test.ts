import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook } from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { PositionSide } from '@tealstreet/safe-cex/src/types';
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

      it("a person's price-worsening amend pulls the price back to the farthest tick that fits", () => {
        const size = 0.05;
        const toPrice = worse(from, 150);
        expect(fits(book(), side, size, from)).toBe(true);
        expect(fits(book(), side, size, toPrice)).toBe(false);
        const decision = decideOpeningAmend(book(), { orderId: 'entry', toPrice, toNativeSize: size }, 'snap');
        expect(decision).toMatchObject({ kind: 'cap', nativeSize: size });
        if (decision.kind !== 'cap') return;
        expect(fits(book(), side, size, decision.price)).toBe(true);
        expect(fits(book(), side, size, worse(decision.price, TICK))).toBe(false);
        expect(Math.abs(decision.price / TICK - Math.round(decision.price / TICK))).toBeLessThan(1e-6);
        expect(decision.message).toContain('Price moved');
      });

      it("a program's price-worsening amend refuses, naming the farthest price that fits", () => {
        const decision = decideOpeningAmend(
          book(),
          { orderId: 'entry', toPrice: worse(from, 150), toNativeSize: 0.05 },
          'refuse',
        );
        expect(decision).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        if (decision.kind !== 'refuse') return;
        const snapped = decideOpeningAmend(
          book(),
          { orderId: 'entry', toPrice: worse(from, 150), toNativeSize: 0.05 },
          'snap',
        );
        expect(snapped.kind).toBe('cap');
        if (snapped.kind !== 'cap') return;
        expect(decision.fittingPrice).toBe(snapped.price);
        expect(decision.message).toContain(String(snapped.price));
      });

      it('a price amend no tick of which fits refuses in either mode', () => {
        let full = 0.02;
        while (fits(book(), side, full + LOT, from)) full += LOT;
        const atFull = amendedBook(book(), 'entry', full, from);
        for (const mode of ['snap', 'refuse'] as const) {
          expect(
            decideOpeningAmend(atFull, { orderId: 'entry', toPrice: worse(from, 50), toNativeSize: full + LOT }, mode),
          ).toMatchObject({ kind: 'refuse' });
        }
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

      it('the row keeps its bracket and reservation hooks: the cap equals the gate reading of the projected book', () => {
        const decision = decideOpeningAmend(book(), { orderId: 'entry', toPrice: from, toNativeSize: 0.2 }, 'refuse');
        if (decision.kind !== 'cap') throw new Error('expected a cap');
        expect(decision.committedLoss).toBeCloseTo(lossAt(book(), side, decision.nativeSize, from), 6);
      });
    });
  }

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
      const priceMove = rand() < 0.5 ? 0 : Math.round(rand() * 400) / 10;
      const toPrice = Math.round((restingPrice + dir * priceMove) * 10) / 10;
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
        // brute force: one more lot at the asked price does not fit
        const more = held * Math.abs(entryPrice - stop) + (decision.nativeSize + LOT) * Math.abs(price - stop);
        expect(more).toBeGreaterThan(maxLoss - 1e-6);
      }
      checked++;
    }
    expect(checked).toBeGreaterThan(100);
  });
});
