import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskCandidate } from './enforcedRisk';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { describe, expect, it } from 'vitest';
import { decideStopEdit, enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import {
  enforcedRiskBook,
  limitBuy,
  limitEntry,
  marketBuy,
  openPosition,
  stopOrder,
  workedExamples,
} from './enforcedRisk.fixtures';

const LONG = PositionSide.Long;

/** Auto stop loss places the stop itself, so no text may ask the trader for one (TEAL-615). */
const ASKS_FOR_STOP = /\b(add|place|set|needs?)\b[^.]*\bstop\b/i;

const auto = (book: EnforcedRiskBook): EnforcedRiskBook => ({ ...book, autoStopLoss: true });
const refusal = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate) => {
  const outcome = enforceOpeningRisk(book, candidate, 'refuse');
  if (outcome.send) throw new Error('expected a refusal');
  return outcome;
};

/** Long 1 @ 100 stopped at 95: a stopless buy at 90 fills past the stop, and a stop of its own would bound it. */
const stranded = (entries: readonly Order[], extra: Partial<EnforcedRiskBook> = {}): EnforcedRiskBook => ({
  ...enforcedRiskBook({
    maxLoss: { kind: 'amount', value: 100 },
    referencePrice: 100,
    positions: [openPosition(LONG, 1, 100)],
    orders: [stopOrder(LONG, 95, 0, { id: 'stop' }), ...entries],
    farthestBrackets: { long: 85 },
  }),
  bracketStopOf: (order) => (order.stopLoss === undefined ? null : undefined),
  ...extra,
});
const entry = (id: string, price: number) => limitEntry(LONG, price, 1, { id });
const heardFill = {
  side: OrderSide.Buy,
  price: 59_950,
  nativeSize: 0.01,
  filled: true as const,
  stop: null,
  marketFilled: true,
};
const sizedStops: EnforcedRiskBook = {
  ...enforcedRiskBook({
    positions: [openPosition(LONG, 0.05, 60_000)],
    orders: [stopOrder(LONG, 59_500, 0.03), stopOrder(LONG, 59_300, 0.02)],
  }),
  attachedStopOnResting: false,
};

describe('auto stop loss wording (TEAL-615)', () => {
  it.each<[string, EnforcedRiskBook, EnforcedRiskCandidate, string, string]>([
    [
      'noStop',
      enforcedRiskBook({ positions: [openPosition(LONG, 0.01, 60_000)] }),
      marketBuy(60_000, 0.001),
      'Not sent. The trade has no stop loss.',
      "Not sent. Auto stop loss hasn't placed this trade's stop yet. Try again in a moment.",
    ],
    [
      'notFullyStopped',
      enforcedRiskBook({ positions: [openPosition(LONG, 0.02, 60_000)], orders: [stopOrder(LONG, 59_500, 0.01)] }),
      marketBuy(60_000, 0.001),
      'Not sent. Part of the position has no stop loss.',
      'Not sent. Auto stop loss is still covering the rest of the position. Try again in a moment.',
    ],
    [
      'needsAttachedStop',
      sizedStops,
      marketBuy(60_000, 0.02),
      'Not sent. Every stop is sized, so new size needs its own stop loss.',
      "Not sent. Every stop is sized, and auto stop loss can't give new size its own stop here.",
    ],
    [
      'restingNeedsStop with a market order that fits',
      { ...workedExamples.linearAddMore(), attachedStopOnResting: false },
      limitBuy(59_900, 0.001),
      "Not sent. This venue can't attach a stop loss to a resting order of this type. Send it as a market order instead.",
      "Not sent. Auto stop loss can't attach its stop to this resting order yet. Send it as a market order instead.",
    ],
    [
      'restingNeedsStop with no market order that goes',
      sizedStops,
      limitBuy(59_900, 0.02),
      "Not sent. This venue can't attach a stop loss to a resting order of this type. A market order needs a stop loss for the whole position: add one at 59300, then send it as a market order.",
      "Not sent. Auto stop loss can't attach its stop to this resting order yet. A market order would not be sent either. Every stop is sized, and auto stop loss can't give new size its own stop here.",
    ],
  ])('%s', (_name, book, candidate, without, withAuto) => {
    const off = refusal(book, candidate);
    const on = refusal(auto(book), candidate);
    expect(off.message).toBe(without);
    expect(JSON.stringify(off.messageInfo)).not.toContain('autoStop');
    expect(on.message).toBe(withAuto);
    expect(on.message).not.toMatch(ASKS_FOR_STOP);
    expect(JSON.stringify(on.messageInfo)).toContain('"autoStop":true');
    expect(on.decision).toEqual(off.decision);
  });

  it.each<[string, EnforcedRiskBook, string]>([
    [
      'one resting entry whose stop could be added',
      stranded([entry('u1', 90)], {
        entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }),
      }),
      'The resting entry buy 1 at 90 may fill without a stop loss. Cancel it, or wait: auto stop loss covers it once it fills.',
    ],
    [
      'two resting entries',
      stranded([entry('u1', 90), entry('u2', 88)]),
      'The resting entries buy 1 at 90 and buy 1 at 88 may fill without a stop loss. Cancel them, or wait: auto stop loss covers each one once it fills.',
    ],
    [
      'a fill the position does not hold yet',
      enforcedRiskBook({ plannedStops: { long: 59_000 }, extraEntries: [heardFill] }),
      'The fill buy 0.01 at 59950 may be left without a stop loss. Auto stop loss covers it once the position updates.',
    ],
  ])('the unbounded trade warning, %s', (_name, book, withAuto) => {
    const off = readEnforcedRiskBudget(book, LONG)?.warning;
    const on = readEnforcedRiskBudget(auto(book), LONG)?.warning;
    expect(off?.message).toMatch(/^The trade is still unbounded\./);
    expect(on?.message).toBe(withAuto);
    expect(on?.message).not.toMatch(ASKS_FOR_STOP);
    expect(on?.messageInfo).toMatchObject({ kind: 'unboundedTrade', params: { autoStop: true } });
    expect(on?.entries.some((named) => named.addStopAt !== undefined)).toBe(false);
  });

  it('offers no stop to add for a resting entry it cannot read', () => {
    const book = enforcedRiskBook({
      maxLoss: { kind: 'amount', value: 100 },
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100)],
      orders: [stopOrder(LONG, 80, 0, { id: 'stop' }), entry('u1', 90)],
    });
    const on = refusal(
      auto({ ...book, entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }) }),
      marketBuy(100, 1),
    );
    expect(on.decision).toMatchObject({ reason: 'unknownBracket' });
    expect(on.message).toContain('Cancel it.');
    expect(on.message).not.toMatch(ASKS_FOR_STOP);
    expect(JSON.stringify(on)).not.toContain('addStopAt');
  });

  it("words the warning beside an edit of the trader's own stop", () => {
    const edit = { orderId: 'stop', fromPrice: 95, toPrice: 96, reduceOnly: true };
    const book = stranded([entry('u1', 90)]);
    const off = decideStopEdit(book, LONG, edit, 'refuse');
    const on = decideStopEdit(auto(book), LONG, edit, 'refuse');
    expect(on.kind).toBe(off.kind);
    expect(JSON.stringify(off)).toContain('The trade is still unbounded.');
    expect(JSON.stringify(on)).toContain('auto stop loss covers it once it fills.');
    expect(JSON.stringify(on)).not.toContain('The trade is still unbounded.');
  });
});
