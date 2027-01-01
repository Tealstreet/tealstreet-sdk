import type { Market } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook } from './enforcedRisk';

import { PositionSide } from '@tealstreet/safe-cex/src/types';
import { describe, expect, it } from 'vitest';
import { autoStopBook, autoStopOpening, enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import {
  enforcedRiskBook,
  LINEAR_BTCUSDT,
  limitBuy,
  marketBuy,
  openPosition,
  stopOrder,
  workedExamples,
} from './enforcedRisk.fixtures';
import { attachesStopOnResting, entryStopRefusedOn } from './enforcedRiskPlannedStopVenues';

const LONG = PositionSide.Long;
const SHORT = PositionSide.Short;
const NO_ATTACH = "Not sent. This venue can't attach a stop loss to a resting order of this type.";
const NO_ATTACH_AUTO = 'Not sent. Auto stop loss can’t attach its stop to this resting order yet.';

/** The book a host builds for the venue (TEAL-1038). */
const on = (venue: string, book: EnforcedRiskBook = enforcedRiskBook(), market: Market = LINEAR_BTCUSDT) => ({
  ...book,
  attachedStopOnResting: attachesStopOnResting(venue, false),
  entryStopRefused: entryStopRefusedOn(venue, market),
});
const auto = (book: EnforcedRiskBook): EnforcedRiskBook => ({ ...book, autoStopLoss: true });
const resting = (side: PositionSide) => ({ price: side === LONG ? 59_500 : 60_500, marketFilled: false });

const CFM: Market = { ...LINEAR_BTCUSDT, id: 'BIT-29JAN27-CDE' };
const DRB: Market = { ...LINEAR_BTCUSDT, id: 'BTC-PERP-INTX' };

describe('a resting entry the engine refuses with a stop is offered no size (TEAL-1038)', () => {
  it.each<[string, Market]>([
    ['cryptocom', LINEAR_BTCUSDT],
    ['derive', LINEAR_BTCUSDT],
    ['txflow', LINEAR_BTCUSDT],
    ['coinbase', CFM],
  ])('%s: flat, the size views, the plan and the send all refuse it', (venue, market) => {
    const book = on(venue, enforcedRiskBook(), market);
    for (const side of [LONG, SHORT]) {
      expect(readEnforcedRiskBudget(book, side, resting(side), {})?.availableSize).toBe(0);
      expect(autoStopOpening(book, side, [{ ...resting(side), nativeSize: 0.01 }])).toMatchObject({
        kind: 'refused',
        reason: 'restingNeedsStop',
      });
    }
    const candidate = limitBuy(59_500, 0.01, { attachedStop: 59_000 });
    for (const mode of ['cap', 'refuse'] as const) {
      // no market order is offered: from flat it would carry a stop the venue refuses too
      expect(enforceOpeningRisk(book, candidate, mode)).toMatchObject({
        send: false,
        decision: { kind: 'refuse', reason: 'restingNeedsStop' },
        message: NO_ATTACH,
        messageInfo: { params: { why: { kind: 'riskReason', params: { reason: 'restingNeedsStop' } } } },
      });
      expect(enforceOpeningRisk(auto(book), candidate, mode)).toMatchObject({ send: false, message: NO_ATTACH_AUTO });
    }
    // a planned stop is no way round it
    const planned = on(venue, enforcedRiskBook({ plannedStops: { long: 59_000 } }), market);
    expect(readEnforcedRiskBudget(planned, LONG, resting(LONG))?.availableSize).toBe(0);
    expect(enforceOpeningRisk(planned, limitBuy(59_500, 0.01), 'cap')).toMatchObject({
      send: false,
      message: NO_ATTACH,
    });
  });

  it.each<[string, Market]>([
    ['kraken', LINEAR_BTCUSDT],
    ['coinbase', DRB],
    ['paradex', LINEAR_BTCUSDT],
    ['bybit', LINEAR_BTCUSDT],
  ])('%s: a limit entry with a stop still goes', (venue, market) => {
    const book = on(venue, enforcedRiskBook(), market);
    const { entryStopRefused: _unset, ...before } = book;
    for (const side of [LONG, SHORT]) {
      const available = readEnforcedRiskBudget(book, side, resting(side), {})?.availableSize;
      expect(available).toBeGreaterThan(0);
      expect(available).toBe(readEnforcedRiskBudget(before, side, resting(side), {})?.availableSize);
    }
    const leg = { ...resting(LONG), nativeSize: 0.01 };
    const opening = autoStopOpening(book, LONG, [leg]);
    if (opening.kind !== 'price') throw new Error(`expected a price, got ${opening.reason}`);
    const sent = enforceOpeningRisk(
      autoStopBook(book, LONG, opening.price),
      limitBuy(leg.price, leg.nativeSize, { attachedStop: opening.price }),
      'cap',
    );
    expect(sent).toMatchObject({ send: true, sends: [{ nativeSize: 0.01, bracketStop: opening.price }] });
  });

  it('offers no market order from flat where only that one is refused with a stop (Kraken)', () => {
    const book = on('kraken', enforcedRiskBook({ plannedStops: { long: 59_000 } }));
    expect(enforceOpeningRisk(book, limitBuy(59_500, 0.01), 'cap')).toMatchObject({ send: false, message: NO_ATTACH });
  });

  it('beside a stopped position still offers the market order, which carries no stop', () => {
    const book = on('cryptocom', workedExamples.linearAddMore());
    expect(enforceOpeningRisk(book, limitBuy(59_900, 0.005), 'cap')).toMatchObject({
      send: false,
      message: `${NO_ATTACH} Send it as a market order instead.`,
    });
    expect(enforceOpeningRisk(book, marketBuy(60_000, 0.005), 'cap')).toMatchObject({
      send: true,
      sends: [{ bracketStop: null }],
    });
  });

  it('never refuses a reduce-only limit', () => {
    const book = on(
      'cryptocom',
      enforcedRiskBook({ positions: [openPosition(SHORT, 0.05, 60_000)], orders: [stopOrder(SHORT, 61_000)] }),
    );
    expect(enforceOpeningRisk(book, limitBuy(59_500, 0.05, { reduceOnly: true }), 'cap').send).toBe(true);
  });
});
