import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook } from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideStopEdit, maxLossStopPrice, readEnforcedRiskBudget, readEnforcedRiskVenueFloor } from './enforcedRisk';
import { enforcedRiskBook, LINEAR_BTCUSDT, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/**
 * Sam's rules for a UI stop drag (`'snap'`): A, farther past the max loss snaps to the max-loss price; B, over-risked,
 * closer is admitted as dragged when it counts no more loss than before. Every number comes from the shared core.
 */

const LONG = PositionSide.Long;
const SHORT = PositionSide.Short;
const TICK = LINEAR_BTCUSDT.precision.price;
// long-space prices map to the side: a short mirrors the long around 60,000
const sides = [
  { side: LONG, at: (x: number) => x },
  { side: SHORT, at: (x: number) => 120_000 - x },
] as const;
const onTick = (price: number) => Math.round(price / TICK) * TICK;

const fromPriceOf = (book: EnforcedRiskBook, orderId: string) => {
  const price = book.orders.find((order) => order.id === orderId)?.price;
  if (price === undefined) throw new Error(`no order ${orderId}`);
  return price;
};
const drag = (book: EnforcedRiskBook, side: PositionSide, orderId: string, toPrice: number, mode: 'snap' | 'refuse') =>
  decideStopEdit(book, side, { orderId, fromPrice: fromPriceOf(book, orderId), toPrice }, mode);
const moved = (book: EnforcedRiskBook, orderId: string, price: number): EnforcedRiskBook => ({
  ...book,
  orders: book.orders.map((order) => (order.id === orderId ? { ...order, price } : order)),
});
const budget = (book: EnforcedRiskBook, side: PositionSide) => {
  const read = readEnforcedRiskBudget(book, side);
  if (read === null) throw new Error('the book cannot be modelled');
  return read;
};
/** The core's count, or for a trade left partly unstopped what its stops close: R5's measure (§5.5). */
const lossOf = (book: EnforcedRiskBook, side: PositionSide) => {
  const { committedLoss, slices } = budget(book, side);
  return Number.isFinite(committedLoss) ? committedLoss : slices.reduce((total, slice) => total + slice.loss, 0);
};
const overRisked = (book: EnforcedRiskBook, side: PositionSide) => lossOf(book, side) > budget(book, side).maxLoss;

/** Rule A's book: within the max loss before (the venue floor too), past it at the dragged price. */
const expectRuleABook = (book: EnforcedRiskBook, side: PositionSide, orderId: string, toPrice: number) => {
  expect(overRisked(book, side)).toBe(false);
  // the venue floor too, unless surely unbounded: the slices alone miss lots that entries' own brackets close
  const floor = readEnforcedRiskVenueFloor(book, side);
  if (floor !== Infinity) expect(floor).toBeLessThanOrEqual(budget(book, side).maxLoss);
  expect(overRisked(moved(book, orderId, toPrice), side)).toBe(true);
};

/**
 * Rule A: within the max loss before, past it at the dragged price; the drag snaps to the farthest passing tick: the
 * strict walk's max-loss price, or farther where the venue's listed worlds admit it (TEAL-491).
 */
const expectSnapsToMaxLoss = (
  book: EnforcedRiskBook,
  side: PositionSide,
  orderId: string,
  toPrice: number,
  checkBook = true,
  searchCompletes = true,
) => {
  if (checkBook) expectRuleABook(book, side, orderId, toPrice);
  const decision = drag(book, side, orderId, toPrice, 'snap');
  expect(decision).toMatchObject({ kind: 'snap' });
  if (decision.kind !== 'snap') return;
  const farther = side === LONG ? -1 : 1;
  const strict = maxLossStopPrice(book, side, orderId) as number;
  // between the old price and the dragged one, no nearer than the strict max-loss price, admitted as is
  expect(Math.sign(decision.price - fromPriceOf(book, orderId))).toBe(farther);
  expect(Math.sign(toPrice - decision.price)).toBe(farther);
  expect(Math.sign(decision.price - strict)).not.toBe(-farther);
  expect(drag(book, side, orderId, decision.price, 'refuse')).toEqual({ kind: 'allow' });
  // at the strict price the strict walk reads it within the max loss; past it, only the listed worlds do
  if (decision.price === strict) expect(overRisked(moved(book, orderId, decision.price), side)).toBe(false);
  // the nearest passing tick to the dragged price: one tick farther is refused (where the search's shared
  // `MAX_EXACT_STEPS` lasts; otherwise it stops at a passing tick short of it, a closer stop)
  if (searchCompletes) {
    expect(drag(book, side, orderId, onTick(decision.price + farther * TICK), 'refuse')).toMatchObject({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
    });
  }
  // programs are refused, never snapped, naming the same price
  expect(drag(book, side, orderId, toPrice, 'refuse')).toMatchObject({
    kind: 'refuse',
    reason: 'exceedsMaxLoss',
    maxLossPrice: decision.price,
  });
};

/** Rule B's book: over-risked before and still over after, adding no loss. */
const expectRuleBBook = (book: EnforcedRiskBook, side: PositionSide, orderId: string, toPrice: number) => {
  const after = moved(book, orderId, toPrice);
  expect(overRisked(book, side)).toBe(true);
  expect(overRisked(after, side)).toBe(true);
  expect(lossOf(after, side)).toBeLessThanOrEqual(lossOf(book, side));
};

/** Rule B: over-risked before and still over after, a closer drag that adds no loss is admitted unchanged. */
const expectCloserAdmitted = (
  book: EnforcedRiskBook,
  side: PositionSide,
  orderId: string,
  toPrice: number,
  checkBook = true,
) => {
  if (checkBook) expectRuleBBook(book, side, orderId, toPrice);
  expect(drag(book, side, orderId, toPrice, 'snap')).toEqual({ kind: 'allow' });
  expect(drag(book, side, orderId, toPrice, 'refuse')).toEqual({ kind: 'allow' });
};

const hedged = { positionMode: PositionMode.Hedged };

/**
 * Bracket coverage is counted before the first flat (TEAL-512); venue-world pairing keeps rule B safe (TEAL-491).
 */

describe("stop drags in enforced risk mode: Sam's rules A and B", () => {
  for (const { side, at } of sides) {
    const other = side === LONG ? SHORT : LONG;
    const otherAt = (x: number) => 120_000 - at(x);
    // max loss 100 (1% of 10,000); long 0.1 @ 60,000 throughout, so 1,000 of distance is about 100 before costs
    const book = (orders: Order[], positions: Position[] = [openPosition(side, 0.1, 60_000)]) =>
      enforcedRiskBook({ positions, orders });
    const whole = (price: number, id = 'stop') => stopOrder(side, at(price), 0, { id });
    const sized = (price: number, size: number, id: string) => stopOrder(side, at(price), size, { id });
    const entry = (price: number, size: number, stop: number, id: string) =>
      limitEntry(side, at(price), size, { id, stopLoss: at(stop) });
    const scaled = (stop: number) => [
      entry(59_900, 0.01, stop, 'scale1'),
      entry(59_800, 0.01, stop, 'scale2'),
      entry(59_700, 0.01, stop, 'scale3'),
    ];
    // the other leg, open and stopped, on the same symbol in hedge mode
    const hedgeBook = (orders: Order[]) =>
      book(
        [...orders, stopOrder(other, otherAt(59_500), 0, { id: 'otherStop' })],
        [
          openPosition(side, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
          openPosition(other, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
        ],
      );

    describe(`${side}: rule A, a farther drag past the max loss snaps to the max-loss price`, () => {
      it('a whole stop', () => {
        expectSnapsToMaxLoss(book([whole(59_500)]), side, 'stop', at(58_000));
      });

      it('a whole stop beside resting entries with their own stops', () => {
        expectSnapsToMaxLoss(book([whole(59_500), entry(59_800, 0.02, 59_300, 'entry')]), side, 'stop', at(58_000));
      });

      // Three bracketed entries: TEAL-559's surviving-Partial scopes and TEAL-587's flat that drops every bracket list
      // more worlds than one search budget walks, so the snap stops 0.4 short (a closer stop); a larger budget lands on
      // master's tick. The farther-tick refusal stopped holding at the TEAL-559 merge of #4302.
      it('a whole stop beside scaled entries', () => {
        expectSnapsToMaxLoss(book([whole(59_500), ...scaled(59_400)]), side, 'stop', at(58_000), true, false);
      });

      it('one rung of a sized ladder, the far rung', () => {
        const ladder = book([sized(59_500, 0.05, 'near'), sized(59_000, 0.05, 'far')]);
        expectSnapsToMaxLoss(ladder, side, 'far', at(57_000));
      });

      it('one rung of a sized ladder, the near rung dragged past the far one', () => {
        const ladder = book([sized(59_500, 0.05, 'near'), sized(59_000, 0.05, 'far')]);
        expectSnapsToMaxLoss(ladder, side, 'near', at(57_500));
      });

      it('a partial stop beside a whole stop', () => {
        const ladder = book([sized(59_500, 0.05, 'partial'), whole(59_000, 'full')]);
        expectSnapsToMaxLoss(ladder, side, 'partial', at(57_000));
        expectSnapsToMaxLoss(ladder, side, 'full', at(57_000));
      });

      // TEAL-496: the unstopped part makes the venue unbounded already, so a farther drag is refused, never snapped,
      // though its stopped part alone would fit
      it('a sized stop that leaves part of the position unstopped is refused, not snapped', () => {
        const partial = book([sized(59_500, 0.05, 'partial')]);
        expect(readEnforcedRiskVenueFloor(partial, side)).toBe(Infinity);
        expect(maxLossStopPrice(partial, side, 'partial')).not.toBeNull();
        for (const mode of ['snap', 'refuse'] as const) {
          expect(drag(partial, side, 'partial', at(57_000), mode)).toMatchObject({
            kind: 'refuse',
            reason: 'overRisked',
          });
        }
        expect(drag(partial, side, 'partial', at(59_800), 'snap')).toMatchObject({ kind: 'allow' });
      });

      // Check the book separately from the drag so its coverage and loss stay pinned.
      const ladderBesideScaled = () =>
        book([sized(59_600, 0.05, 'near'), sized(59_300, 0.05, 'far'), ...scaled(59_400)]);
      it('a sized ladder beside scaled entries: the book is within the max loss before and over after', () => {
        expectRuleABook(ladderBesideScaled(), side, 'far', at(57_000));
        const read = budget(ladderBesideScaled(), side);
        expect(read.stopState).toBe('sizedLadder');
        expect(Number.isFinite(read.committedLoss)).toBe(true);
      });
      // TEAL-491's listed worlds admit past the strict price here, farther than one search budget reaches
      it('a sized ladder beside scaled entries', () => {
        expectSnapsToMaxLoss(ladderBesideScaled(), side, 'far', at(57_000), false, false);
      });

      it('hedge mode with both legs open: only the dragged leg is priced', () => {
        const hedge = hedgeBook([whole(59_500)]);
        expectSnapsToMaxLoss(hedge, side, 'stop', at(58_000));
        expect(budget(hedge, other).overBy).toBe(0);
      });

      // Check the book separately from the drag so its coverage and loss stay pinned.
      const hedgeLadder = () => hedgeBook([sized(59_600, 0.05, 'near'), sized(59_300, 0.05, 'far'), ...scaled(59_400)]);
      it('hedge mode with a sized ladder and entries: the book is within the max loss before and over after', () => {
        expectRuleABook(hedgeLadder(), side, 'far', at(57_000));
        expect(budget(hedgeLadder(), side).stopState).toBe('sizedLadder');
      });
      // as beside scaled entries, the listed worlds admit past what one search budget reaches
      it('hedge mode with a sized ladder and entries', () => {
        expectSnapsToMaxLoss(hedgeLadder(), side, 'far', at(57_000), false, false);
      });
    });

    describe(`${side}: rule B, over-risked, a closer drag is admitted unchanged even while still over`, () => {
      it('a whole stop', () => {
        expectCloserAdmitted(book([whole(58_500)]), side, 'stop', at(59_000));
      });

      it('a whole stop beside resting entries with their own stops', () => {
        expectCloserAdmitted(book([whole(58_500), entry(59_800, 0.02, 59_000, 'entry')]), side, 'stop', at(59_000));
      });

      // Check rule B's book separately from the admitted drag.
      const closerPastBracketed = () => book([whole(58_500), entry(58_800, 0.02, 58_000, 'entry')]);
      it('a whole stop moved closer past a resting entry that carries its own stop: the book is over before and after', () => {
        expectRuleBBook(closerPastBracketed(), side, 'stop', at(59_000));
      });
      // Every venue world loses no more after the drag (TEAL-491).
      it('a whole stop moved closer past a resting entry that carries its own stop', () => {
        expectCloserAdmitted(closerPastBracketed(), side, 'stop', at(59_000), false);
      });

      it('a whole stop beside scaled entries', () => {
        expectCloserAdmitted(book([whole(58_500), ...scaled(58_700)]), side, 'stop', at(59_000));
      });

      it('one rung of a sized ladder', () => {
        const ladder = book([sized(58_500, 0.05, 'near'), sized(58_000, 0.05, 'far')]);
        expectCloserAdmitted(ladder, side, 'far', at(58_200));
        expectCloserAdmitted(ladder, side, 'near', at(58_800));
      });

      it('a partial stop beside a whole stop', () => {
        const ladder = book([sized(58_500, 0.05, 'partial'), whole(58_000, 'full')]);
        expectCloserAdmitted(ladder, side, 'partial', at(58_800));
        expectCloserAdmitted(ladder, side, 'full', at(58_300));
      });

      it('a sized stop that leaves part of the position unstopped', () => {
        expectCloserAdmitted(book([sized(57_500, 0.05, 'partial')]), side, 'partial', at(58_000));
      });

      it('a sized ladder beside scaled entries', () => {
        const ladder = book([sized(58_500, 0.05, 'near'), sized(58_000, 0.05, 'far'), ...scaled(58_700)]);
        expectCloserAdmitted(ladder, side, 'far', at(58_200));
      });

      it('hedge mode with both legs open', () => {
        expectCloserAdmitted(hedgeBook([whole(58_500)]), side, 'stop', at(59_000));
      });

      it('hedge mode with a sized ladder and entries', () => {
        const hedge = hedgeBook([sized(58_500, 0.05, 'near'), sized(58_000, 0.05, 'far'), ...scaled(58_700)]);
        expectCloserAdmitted(hedge, side, 'far', at(58_200));
      });
    });
  }
});

describe('a closer drag that strands a resting entry anew (#4183, kept as is pending a lead ruling)', () => {
  const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
  for (const { side, at } of [
    { side: LONG, at: (x: number) => x },
    { side: SHORT, at: (x: number) => 200 - x },
  ] as const) {
    // Luke's example: long 1 @ 100 stopped at 90, a buy for 1 resting at 95 with no stop of its own, the stop to 97
    const book = (maxLoss?: { kind: 'amount'; value: number }) =>
      enforcedRiskBook({
        market,
        referencePrice: 100,
        ...(maxLoss ? { maxLoss } : {}),
        positions: [openPosition(side, 1, 100, market)],
        orders: [stopOrder(side, at(90), 0, { id: 'stop' }), limitEntry(side, at(95), 1, { id: 'entry' })],
        farthestBrackets: side === LONG ? { long: at(90) } : { short: at(90) },
      });

    for (const [name, maxLoss] of [
      ['within the max loss', undefined],
      ['over-risked', { kind: 'amount', value: 5 } as const],
    ] as const) {
      it(`${side}, ${name}: the UI drag snaps one tick short of the entry; a program is refused naming it`, () => {
        const b = book(maxLoss);
        expect(overRisked(b, side)).toBe(maxLoss !== undefined);
        expect(drag(b, side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        expect(drag(b, side, 'stop', at(97), 'refuse')).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        // short of the entry the drag closer passes as is
        expect(drag(b, side, 'stop', at(93), 'snap')).toEqual({ kind: 'allow' });
      });
    }
  }
});
