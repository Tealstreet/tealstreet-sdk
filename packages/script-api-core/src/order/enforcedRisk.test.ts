import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskUnknownBracketEntry } from './enforcedRisk';

import { createHash } from 'node:crypto';
import { describe, expect, it } from 'vitest';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  classifyExposure,
  decideEntryStopAmend,
  decideStopEdit,
  enforceOpeningRisk,
  maxLossStopPrice,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
} from './enforcedRisk';
import {
  enforcedRiskBook,
  INVERSE_BTCUSD,
  LINEAR_BTCUSDT,
  limitBuy,
  limitEntry,
  marketBuy,
  marketSell,
  openPosition,
  overRiskedBook,
  QUANTO_ETHUSD,
  stopOrder,
  workedExamples,
} from './enforcedRisk.fixtures';
import {
  acknowledgeSend,
  NO_RESERVATIONS,
  reserveAmend,
  reserveRestingEntries,
  withReservations,
  type EnforcedRiskReservations,
} from './enforcedRiskReservations';
import { LONG, SHORT, decide, editStop, seededRandom } from './enforcedRisk.testHelpers';

/**
 * The shared enforced-risk suite (TEAL-452). Mobile runs the same tests against its synced
 * copy, so a host that drifts from the policy fails here first. Each worked example of the
 * design (§4.6) is one test; numbers are the design's, at its stated precision.
 *
 * Vitest runs one file on one core, so the suite is split by topic into files that run side by side (TEAL-1497):
 * `enforcedRisk.openingSends`, `.reservationLedger`, `.stopEdits`, `.stopEditProperties` and `.lateSends`. What two of
 * them share is in `enforcedRisk.testHelpers.ts`.
 */
describe('worked examples (§4.6)', () => {
  it('A1: linear first entry sizes to 0.089 BTC against a planned stop', () => {
    const decision = decide(workedExamples.linearFirstEntry(), marketBuy(60_000, 1));
    expect(decision).toMatchObject({ kind: 'cap', availableSize: 0.089, committedLoss: 0, maxLoss: 100 });
    // the capped size really is within the max loss: 0.089 × 1,119.0 ≈ 99.59
    const fits = decide(workedExamples.linearFirstEntry(), marketBuy(60_000, 0.089));
    expect(fits.kind).toBe('fits');
    expect(fits.kind === 'fits' && fits.committedLoss).toBeCloseTo(99.59, 2);
    expect(decide(workedExamples.linearFirstEntry(), marketBuy(60_000, 0.09)).kind).toBe('cap');
  });

  it('A2: once filled, only 0.005 BTC more fits', () => {
    const decision = decide(workedExamples.linearAddMore(), marketBuy(60_000, 1));
    expect(decision.kind).toBe('cap');
    if (decision.kind !== 'cap') return;
    expect(decision.committedLoss).toBeCloseTo(94.25, 2);
    expect(decision.availableSize).toBe(0.005);
  });

  it('A3: moving the stop closer to 59,500 frees 0.081 BTC', () => {
    const decision = decide(workedExamples.linearAddMore(59_500), marketBuy(60_000, 1));
    expect(decision.kind).toBe('cap');
    if (decision.kind !== 'cap') return;
    expect(decision.committedLoss).toBeCloseTo(49.79, 2);
    expect(decision.availableSize).toBe(0.081);
  });

  it('A4: dragging the stop farther snaps to 58,935.4, the farthest tick within the max loss', () => {
    const book = workedExamples.linearAddMore();
    expect(maxLossStopPrice(book, LONG, 'stop')).toBe(58_935.4);
    expect(editStop(book, LONG, 'stop', 58_500, 'snap')).toEqual({ kind: 'snap', price: 58_935.4 });
    expect(editStop(book, LONG, 'stop', 58_500, 'refuse')).toEqual({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
      maxLossPrice: 58_935.4,
      messageInfo: expect.any(Object),
      message: 'Stop not moved: that price risks more than the max loss. The farthest stop within it is 58935.4.',
    });
    // one tick farther is over
    expect(editStop(book, LONG, 'stop', 58_935.3, 'refuse').kind).toBe('refuse');
    expect(editStop(book, LONG, 'stop', 58_935.4, 'refuse')).toEqual({ kind: 'allow' });
  });

  it('A4: a book that already holds the edit changes nothing: the old and new price decide', () => {
    const edit = (toPrice: number) => ({ orderId: 'stop', fromPrice: 59_000, toPrice });
    // the host wrote the farther edit into the book first, so the book's stop sits at the new price
    for (const toPrice of [58_500, 50_000]) {
      const held = workedExamples.linearAddMore(toPrice);
      expect(decideStopEdit(held, LONG, edit(toPrice), 'refuse')).toMatchObject({
        kind: 'refuse',
        reason: 'exceedsMaxLoss',
        maxLossPrice: 58_935.4,
      });
      expect(decideStopEdit(held, LONG, edit(toPrice), 'snap')).toEqual({ kind: 'snap', price: 58_935.4 });
    }
    // held at 50,000 the book reads about 794 over, which is why the book's copy can never decide
    expect(readEnforcedRiskBudget(workedExamples.linearAddMore(50_000), LONG)?.overBy).toBeGreaterThan(790);
    // a closer edit already in the book still passes
    expect(decideStopEdit(workedExamples.linearAddMore(59_500), LONG, edit(59_500), 'refuse')).toEqual({
      kind: 'allow',
    });
  });

  it('B: coin-margined inverse sizes 15,819 contracts from the native size, not the mark-driven base size', () => {
    const decision = decide(workedExamples.inverseFirstEntry(), marketBuy(60_000, 1_000_000));
    expect(decision).toMatchObject({ kind: 'cap', availableSize: 15_819, maxLoss: 0.005 });
    // Filled: `contracts` (base units) drifts with the mark; the walk prices the native 15,817.
    const filled = (contracts: number, notional = 15_817) =>
      enforcedRiskBook({
        market: INVERSE_BTCUSD,
        positions: [openPosition(LONG, 15_817, 60_030, INVERSE_BTCUSD, { contracts, notional })],
        orders: [stopOrder(LONG, 59_000)],
      });
    const atStop = 15_817 * (1 / 58_970.5 - 1 / 60_030) + 0.0005 * (15_817 / 58_970.5);
    expect(readEnforcedRiskBudget(filled(0.2635), LONG)?.committedLoss).toBeCloseTo(atStop, 7);
    expect(readEnforcedRiskBudget(filled(0.25), LONG)?.committedLoss).toBeCloseTo(atStop, 7);
    // native evidence that disagrees with the notional is unknown: refuse rather than guess
    expect(decide(filled(0.2635, 15_000), marketBuy(60_000, 1))).toMatchObject({
      kind: 'refuse',
      reason: 'unknownSize',
    });
  });

  it('C: a fixed $300 on a coin-margined market converts at the buffered stop', () => {
    const decision = decide(workedExamples.inverseFixedAmount(), marketBuy(60_000, 1_000_000));
    expect(decision.kind).toBe('cap');
    if (decision.kind !== 'cap') return;
    expect(decision.maxLoss).toBeCloseTo(300 / 58_970.5, 10);
    // The loss-only tolerance also covers the model's rounding noise in the margin coin.
    expect(decision.availableSize).toBe(16_095);
  });

  it('D: a stop past entry counts as locked-in profit (Q3)', () => {
    const decision = decide(workedExamples.lockedProfit(), marketBuy(62_000, 1));
    expect(decision.kind).toBe('cap');
    if (decision.kind !== 'cap') return;
    expect(decision.committedLoss).toBeCloseTo(-93.9, 1);
    expect(decision.availableSize).toBe(0.172);
  });

  it('E: laddered stops price slice by slice; moving the partial stop closer frees size (R2)', () => {
    const budget = readEnforcedRiskBudget(workedExamples.ladder(), LONG);
    expect(budget?.stopState).toBe('fully');
    expect(budget?.committedLoss).toBeCloseTo(80.92, 2);
    expect(budget?.slices.map((s) => [s.orderId, s.closedSize, Math.round(s.loss * 100) / 100])).toEqual([
      ['partial', 0.05, 27.97],
      ['full', 0.05, 52.95],
    ]);
    expect(decide(workedExamples.ladder(), marketBuy(60_000, 1))).toMatchObject({ kind: 'cap', availableSize: 0.017 });
    expect(decide(workedExamples.ladder(59_800), marketBuy(60_000, 1))).toMatchObject({
      kind: 'cap',
      availableSize: 0.03,
    });
  });

  it('E: a sized ladder with no full stop admits new size only with its own stop (Q6)', () => {
    expect(readEnforcedRiskBudget(workedExamples.sizedLadder(), LONG)?.stopState).toBe('sizedLadder');
    expect(decide(workedExamples.sizedLadder(), marketBuy(60_000, 0.001))).toMatchObject({
      kind: 'refuse',
      reason: 'needsAttachedStop',
    });
    // round 14 priced its own stop with the whole position at the last sized stop, the held 0.1 alone about 106 at
    // 59,000, and refused it. TEAL-491: in every venue world the stop closes its own lot at 59,500, or, replacing any of
    // the sized stops, the whole trade there; the sized stops close the rest. The venue's worst is about 81
    expect(decide(workedExamples.sizedLadder(), marketBuy(60_000, 0.001, { attachedStop: 59_500 }))).toMatchObject({
      kind: 'fits',
    });
    const fitted = decide(workedExamples.sizedLadder(), marketBuy(60_000, 0.001, { attachedStop: 59_500 }));
    expect(fitted.kind === 'fits' && fitted.committedLoss).toBeCloseTo(81.543, 2);
  });
});

describe('the gate: allow, fits, cap, refuse', () => {
  it('allows everything while the mode is off or the account is exempt', () => {
    const off = { ...overRiskedBook(), policy: { kind: 'off' as const } };
    const exempt = { ...overRiskedBook(), policy: { kind: 'exempt' as const } };
    expect(decide(off, marketBuy(60_000, 5))).toEqual({ kind: 'allow', why: 'modeOff' });
    expect(decide(exempt, marketBuy(60_000, 5))).toEqual({ kind: 'allow', why: 'exempt' });
  });

  it('does not enforce spot or option markets', () => {
    const spot = enforcedRiskBook({ market: { ...LINEAR_BTCUSDT, isSpot: true } });
    expect(decide(spot, marketBuy(60_000, 5))).toEqual({ kind: 'allow', why: 'notEnforcedMarket' });
  });

  it('refuses an opening order with no stop, and one past the last stop', () => {
    const unstopped = enforcedRiskBook({ positions: [openPosition(LONG, 0.05, 60_000)] });
    expect(decide(unstopped, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'noStop' });
    expect(decide(enforcedRiskBook(), marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'noStop' });
    const beyond = decide(workedExamples.linearAddMore(), limitBuy(58_500, 0.001));
    expect(beyond).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
  });

  it('admits a flat first order that brings its own stop', () => {
    const decision = decide(enforcedRiskBook(), marketBuy(60_000, 1, { attachedStop: 59_000 }));
    expect(decision).toMatchObject({ kind: 'cap', availableSize: 0.089 });
  });

  it('refuses while part of the position has no stop', () => {
    const half = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0.05)],
    });
    expect(readEnforcedRiskBudget(half, LONG)?.stopState).toBe('partially');
    expect(readEnforcedRiskBudget(half, LONG)?.committedLoss).toBe(Infinity);
    expect(decide(half, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'notFullyStopped' });
  });

  it('refuses when positions are not loaded or there is no price, never assuming flat', () => {
    const unloaded = enforcedRiskBook({ positionsLoaded: false, plannedStops: { long: 59_000 } });
    expect(decide(unloaded, marketBuy(60_000, 0.001))).toMatchObject({ reason: 'positionsNotLoaded' });
    const noTicker = enforcedRiskBook({ referencePrice: 0, plannedStops: { long: 59_000 } });
    expect(decide(noTicker, marketBuy(60_000, 0.001))).toMatchObject({ reason: 'noPrice' });
    expect(decide(workedExamples.linearFirstEntry(), marketBuy(0, 0.001))).toMatchObject({ reason: 'noPrice' });
  });

  it('refuses rather than caps below one lot', () => {
    const almostFull = workedExamples.linearAddMore(58_940);
    expect(decide(almostFull, marketBuy(60_000, 0.01))).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
  });

  it('counts working entries, a scaled ladder as one order, and taker fallback when the venue has no fee', () => {
    const withEntry = enforcedRiskBook({
      plannedStops: { long: 59_000 },
      orders: [limitEntry(LONG, 59_800, 0.05, { stopLoss: 59_000 })],
    });
    const capped = decide(withEntry, marketBuy(60_000, 1));
    expect(capped.kind === 'cap' && capped.availableSize).toBeLessThan(0.089);
    const ladder = {
      side: OrderSide.Buy,
      legs: [
        { price: 59_900, nativeSize: 0.05, marketFilled: false },
        { price: 59_800, nativeSize: 0.05, marketFilled: false },
      ],
    };
    const ladderFits = decide(workedExamples.linearFirstEntry(), ladder);
    // 0.05 × (59,900 − 58,970.5) + 0.05 × (59,800 − 58,970.5) plus four fees
    expect(ladderFits.kind === 'fits' && ladderFits.committedLoss).toBeCloseTo(93.89, 2);
    const bigLadder = { ...ladder, legs: ladder.legs.map((leg) => ({ ...leg, nativeSize: 0.1 })) };
    const ladderCap = decide(workedExamples.linearFirstEntry(), bigLadder);
    expect(ladderCap.kind === 'cap' && ladderCap.availableSize).toBe(0.106);
    const feeless = enforcedRiskBook({
      market: { ...LINEAR_BTCUSDT, takerFee: undefined },
      plannedStops: { long: 59_000 },
    });
    const withFallback = decide(feeless, marketBuy(60_000, 1));
    expect(withFallback.kind === 'cap' && withFallback.availableSize).toBe(0.088);
  });

  it('prices a quote-held inverse balance in quote', () => {
    const book = enforcedRiskBook({
      market: INVERSE_BTCUSD,
      balanceInQuote: true,
      adjustedBalance: 30_000,
      plannedStops: { long: 59_000 },
    });
    const decision = decide(book, marketBuy(60_000, 1_000_000));
    expect(decision.kind).toBe('cap');
    if (decision.kind !== 'cap') return;
    expect(decision.maxLoss).toBe(300);
    const atCap = decide(book, marketBuy(60_000, decision.availableSize));
    expect(atCap.kind === 'fits' && atCap.committedLoss).toBeLessThanOrEqual(300);
    expect(decide(book, marketBuy(60_000, decision.availableSize + 1)).kind).toBe('cap');
  });
});

describe('R3: reducing orders always pass', () => {
  const books = {
    overRisked: overRiskedBook(),
    unstopped: enforcedRiskBook({ positions: [openPosition(LONG, 5, 60_000)] }),
    unloaded: enforcedRiskBook({ positions: [openPosition(LONG, 5, 60_000)], positionsLoaded: false }),
  };

  for (const [name, book] of Object.entries(books)) {
    it(`never sizes a reduce-only order or a close (${name})`, () => {
      expect(decide(book, marketSell(60_000, 50, { reduceOnly: true }))).toEqual({ kind: 'allow', why: 'reducing' });
      expect(decide(book, marketSell(60_000, 50, { closesPosition: true }))).toEqual({
        kind: 'allow',
        why: 'reducing',
      });
      expect(enforceOpeningRisk(book, marketSell(60_000, 50, { reduceOnly: true }), 'refuse')).toMatchObject({
        send: true,
        nativeSize: 50,
        capped: false,
      });
    });
  }

  it('lets a hedge-mode order targeting the leg it closes through', () => {
    const hedged = enforcedRiskBook({
      positions: [openPosition(LONG, 0.2, 60_000, LINEAR_BTCUSDT, { positionMode: PositionMode.Hedged })],
    });
    expect(decide(hedged, marketSell(60_000, 0.2, { positionSide: LONG }))).toEqual({ kind: 'allow', why: 'reducing' });
    // the same sell without a target opens a short leg, which needs its own stop
    expect(decide(hedged, marketSell(60_000, 0.2))).toMatchObject({ kind: 'refuse', reason: 'noStop' });
  });

  it('one-way flip: the closing part always goes, only the opening excess is checked', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(LONG, 0.05, 60_000)],
      orders: [stopOrder(LONG, 59_000)],
    });
    const flip = marketSell(60_000, 0.15);
    const exposure = classifyExposure(flip, book.positions, LINEAR_BTCUSDT, { reduceOnlyMarket: true });
    expect(exposure).toMatchObject({ reducingSize: 0.05, openingSide: SHORT, unknown: false });
    expect(exposure.openingSize).toBeCloseTo(0.1, 12);
    expect(decide(book, flip)).toMatchObject({ kind: 'refuse', reason: 'noStop', reducingSize: 0.05 });
    // the closing part goes reduce-only: if anything else closes the long first, it opens nothing
    expect(enforceOpeningRisk(book, flip, 'cap')).toMatchObject({
      send: true,
      nativeSize: 0.05,
      capped: true,
      sends: [{ nativeSize: 0.05, reduceOnly: true, reserve: 'close' }],
    });
    expect(enforceOpeningRisk(book, flip, 'refuse')).toEqual({
      send: false,
      decision: expect.objectContaining({ kind: 'refuse', reason: 'noStop', reducingSize: 0.05 }),
      messageInfo: expect.any(Object),
      message:
        'Not sent: this order would flip the position, and its opening part is refused. The trade has no stop loss. ' +
        'A reduce-only close of the existing position goes through.',
    });
    // the close it names really does go through
    expect(enforceOpeningRisk(book, marketSell(60_000, 0.05, { reduceOnly: true }), 'refuse')).toMatchObject({
      send: true,
      nativeSize: 0.05,
    });

    const withShortStop = { ...book, plannedStops: { short: 61_000 } };
    const capped = decide(withShortStop, flip);
    expect(capped).toMatchObject({ kind: 'cap', reducingSize: 0.05 });
    const outcome = enforceOpeningRisk(withShortStop, flip, 'cap');
    expect(outcome.send && outcome.nativeSize).toBeCloseTo(
      0.05 + (capped.kind === 'cap' ? capped.availableSize : 0),
      9,
    );
    // a flip is two orders: the reduce-only close, and the admitted opening part, plain, priced as if from flat
    expect(outcome).toMatchObject({
      sends: [
        { nativeSize: 0.05, reduceOnly: true, reserve: 'close' },
        {
          nativeSize: capped.kind === 'cap' ? capped.availableSize : NaN,
          reduceOnly: false,
          reserve: 'send',
          bracketStop: 61_000,
        },
      ],
    });
  });
});

describe('R1 and R5: over-risked', () => {
  it('reports the state without acting, and admits only what cuts risk', () => {
    const book = overRiskedBook();
    const budget = readEnforcedRiskBudget(book, LONG);
    expect(budget?.overBy).toBeGreaterThan(100);
    expect(budget?.remaining).toBeLessThan(0);
    expect(decide(book, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
    expect(decide(book, marketBuy(60_000, 0.001, { attachedStop: 59_990 }))).toMatchObject({ reason: 'overRisked' });
    // the trader is told the way out (TEAL-629)
    expect(enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'refuse')).toMatchObject({
      send: false,
      message:
        'Not sent. The trade already risks more than the max loss. Reducing or closing the position still works.',
    });
    // with no position, the risk is all resting entries: there is nothing to reduce or close
    const flat = enforcedRiskBook({ orders: [limitEntry(LONG, 60_000, 0.2, { id: 'entry', stopLoss: 59_000 })] });
    const add = marketBuy(60_000, 0.001, { attachedStop: 59_500 });
    expect(decide(flat, add)).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
    expect(enforceOpeningRisk(flat, add, 'cap')).toMatchObject({
      send: false,
      message: 'Not sent. The trade already risks more than the max loss.',
    });
    // moving the stop closer is allowed even while still over; farther is refused
    expect(editStop(book, LONG, 'stop', 59_200, 'snap')).toEqual({ kind: 'allow' });
    expect(editStop(book, LONG, 'stop', 58_800, 'snap')).toEqual({
      kind: 'refuse',
      reason: 'overRisked',
      maxLossPrice: null,
      messageInfo: expect.any(Object),
      message: 'Stop not moved farther. The trade already risks more than the max loss. Moving it closer still works.',
    });
  });

  it('a lowered max loss or a shrinking balance makes a trade over-risked, and nothing changes on the book', () => {
    const before = workedExamples.linearAddMore();
    const shrunk = { ...before, adjustedBalance: 9_000 };
    expect(readEnforcedRiskBudget(shrunk, LONG)?.overBy).toBeCloseTo(94.25 - 90, 2);
    expect(shrunk.orders).toBe(before.orders);
  });

  it('a stop edit may move farther while it stays within the max loss', () => {
    expect(editStop(workedExamples.linearAddMore(59_500), LONG, 'stop', 59_000, 'refuse')).toEqual({
      kind: 'allow',
    });
  });

  it('a stop moved to the far side of the market closes the trade, so it always passes', () => {
    expect(editStop(overRiskedBook(), LONG, 'stop', 60_500, 'refuse')).toEqual({ kind: 'allow' });
  });

  it('partially stopped: a stop edit is held to R5 on the stopped part', () => {
    const half = enforcedRiskBook({
      positions: [openPosition(LONG, 0.2, 60_000)],
      orders: [stopOrder(LONG, 59_500, 0.1, { id: 'half' })],
    });
    // stopped part: 0.1 × (60,000 − 59,470.25) + fee ≈ 55.95, within the $100 max
    // a stop the book does not hold cannot be priced: closer passes, farther refuses
    expect(
      decideStopEdit(half, LONG, { orderId: 'stop-unknown', fromPrice: 59_500, toPrice: 59_000 }, 'refuse'),
    ).toEqual({
      kind: 'refuse',
      reason: 'stopNotFound',
      maxLossPrice: null,
      messageInfo: expect.any(Object),
      message:
        'Stop not moved farther. That stop is not a working stop loss on this trade, so its risk cannot be measured. Moving it closer still works.',
    });
    expect(
      decideStopEdit(half, LONG, { orderId: 'stop-unknown', fromPrice: 59_000, toPrice: 59_500 }, 'refuse'),
    ).toEqual({ kind: 'allow' });
  });

  // TEAL-496 (#4183 review B N3): unstopped size makes the venue unbounded with no entry involved, so the trade already
  // risks more than the max loss. A farther stop adds to that, however small its stopped part, and is refused.
  for (const [side, stop, farther, closer, stoppedMaxLossPrice] of [
    [LONG, 59_500, 59_200, 59_800, 59_059.1],
    [SHORT, 60_500, 60_800, 60_200, 60_939],
  ] as const) {
    it(`${side}: partially stopped, a farther stop edit is refused and a closer one passes (TEAL-496)`, () => {
      const half = enforcedRiskBook({
        positions: [openPosition(side, 0.2, 60_000)],
        orders: [stopOrder(side, stop, 0.1, { id: 'half' })],
      });
      expect(readEnforcedRiskVenueFloor(half, side)).toBe(Infinity);
      // the stopped part alone, about 86 at the farther price, is within the $100 max loss
      expect(maxLossStopPrice(half, side, 'half')).toBe(stoppedMaxLossPrice);
      for (const mode of ['refuse', 'snap'] as const) {
        expect(editStop(half, side, 'half', farther, mode)).toMatchObject({
          kind: 'refuse',
          reason: 'overRisked',
          maxLossPrice: null,
          message: expect.stringContaining('The trade already risks more than the max loss.'),
        });
      }
      expect(editStop(half, side, 'half', stop, 'refuse')).toMatchObject({ kind: 'allow' });
      expect(editStop(half, side, 'half', closer, 'refuse')).toMatchObject({ kind: 'allow' });
    });

    // reviews A and B of #4293: a farther edit that makes the stop whole bounds the trade, and is held to the max loss
    // as before. Four sized stops put the book past the TEAL-491 listing, so the strict walk decides alone.
    it(`${side}: partially stopped, a farther edit that stops the whole trade keeps the max-loss rule (TEAL-496)`, () => {
      const at = (price: number) => (side === LONG ? price : 120_000 - price);
      const ladder = enforcedRiskBook({
        positions: [openPosition(side, 0.2, 60_000)],
        orders: [
          stopOrder(side, at(59_900), 0.02, { id: 's1' }),
          stopOrder(side, at(59_850), 0.02, { id: 's2' }),
          stopOrder(side, at(59_820), 0.02, { id: 's3' }),
          stopOrder(side, at(59_800), 0.1, { id: 'half', reduceOnly: true }),
        ],
      });
      expect(readEnforcedRiskVenueFloor(ladder, side)).toBe(Infinity);
      const wholeAt = (toPrice: number, mode: 'snap' | 'refuse') =>
        decideStopEdit(
          ladder,
          side,
          {
            orderId: 'half',
            fromPrice: at(59_800),
            toPrice,
            fromNativeSize: 0.1,
            toNativeSize: 'whole',
            reduceOnly: true,
          },
          mode,
        );
      for (const mode of ['refuse', 'snap'] as const) {
        expect(wholeAt(at(59_700), mode)).toEqual({ kind: 'allow' });
      }
      // past the max loss a drag still snaps to a price that bounds the trade within it
      const snapped = wholeAt(at(58_000), 'snap');
      expect(snapped).toMatchObject({ kind: 'snap' });
      if (snapped.kind === 'snap') expect(wholeAt(snapped.price, 'refuse')).toEqual({ kind: 'allow' });
      expect(wholeAt(at(58_000), 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
    });

    // Round 2 of #4293 (review B) accepted this over-refusal: a larger but still sized stop read the trade unbounded,
    // though every world is bounded within the max loss (long 94.58 with e1 cancelled, 147.92 kept). TEAL-512's bracket
    // coverage reads it at the whole-position bound (147.92 of 200), so it passes like the same edit to a whole stop.
    it(`${side}: a larger, still sized stop beside a bracketed entry passes, as made whole (TEAL-496, TEAL-512)`, () => {
      const at = (price: number) => (side === LONG ? price : 120_000 - price);
      const book = enforcedRiskBook({
        maxLoss: { kind: 'percentOfAdjustedBalance', value: 2 },
        positions: [openPosition(side, 0.057, 60_000)],
        orders: [
          stopOrder(side, at(59_000), 0.021, { id: 's0' }),
          limitEntry(side, at(58_607.5), 0.024, { id: 'e1', stopLoss: at(57_827.75) }),
        ],
      });
      expect(readEnforcedRiskVenueFloor(book, side)).toBe(Infinity);
      const edit = (toNativeSize: number | 'whole') => ({
        orderId: 's0',
        fromPrice: at(59_000),
        toPrice: at(58_399),
        fromNativeSize: 0.021,
        toNativeSize,
        reduceOnly: true,
      });
      for (const mode of ['refuse', 'snap'] as const) {
        expect(decideStopEdit(book, side, edit(0.071), mode)).toMatchObject({ kind: 'allow' });
        expect(decideStopEdit(book, side, edit('whole'), mode)).toMatchObject({ kind: 'allow' });
      }
    });
  }

  it('a stop being cancelled no longer protects the trade', () => {
    const cancelling = enforcedRiskBook({
      positions: [openPosition(LONG, 0.089, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0, { status: OrderStatus.Canceling })],
    });
    expect(decide(cancelling, marketBuy(60_000, 0.001))).toMatchObject({ reason: 'noStop' });
  });

  it('flags resting entries and their added risk', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(LONG, 0.05, 60_000)],
      orders: [stopOrder(LONG, 59_000), limitEntry(LONG, 59_500, 0.02)],
      // open, an entry whose stop is unknown prices no nearer than the record (round 15)
      farthestBrackets: { long: 59_000 },
    });
    const budget = readEnforcedRiskBudget(book, LONG);
    expect(budget?.restingEntriesRisk).toBeGreaterThan(0);
    expect(budget?.entriesBeyondLastStop).toBe(0);
  });
});

describe('resting entries past the last stop', () => {
  const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };

  // long 1 @ 100 stopped at 95, with a resting buy for 1 at 90 whose stop is unknown: the record holds the stop alone
  const book = (orders: Parameters<typeof enforcedRiskBook>[0]['orders'] = []) =>
    enforcedRiskBook({
      market,
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 95), limitEntry(LONG, 90, 1), ...orders],
      farthestBrackets: { long: 95 },
    });

  it('a long stopped at 95 with a resting buy at 90 refuses an opening: the buy fills with no stop left', () => {
    expect(decide(book(), marketBuy(100, 0.1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
    expect(enforceOpeningRisk(book(), marketBuy(100, 0.1), 'cap')).toMatchObject({
      send: false,
      messageInfo: expect.any(Object),
      message: 'Not sent. Cancel the resting entry buy 1 at 90, then retry this order.',
    });
    const budget = readEnforcedRiskBudget(book(), LONG);
    expect(budget).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1, overBy: 0 });
    // reducing still passes
    expect(decide(book(), marketSell(100, 1, { reduceOnly: true }))).toEqual({ kind: 'allow', why: 'reducing' });
  });

  it('a stop beyond it sized to cover it bounds the trade; a partial or laddered cover counts, a short one does not', () => {
    const covered = book([stopOrder(LONG, 85, 1)]);
    expect(decide(covered, marketBuy(100, 0.1)).kind).toBe('fits');
    // the buy's unread stop may replace the position's (round 15), and sized stops read fail-closed (round 14):
    // every lot at the farthest stop, 1 × (100 − 84.9575) + 1 × (90 − 84.9575) plus fees, about $20.21
    expect(readEnforcedRiskBudget(covered, LONG)?.committedLoss).toBeCloseTo(
      100 - 84.9575 + 90 - 84.9575 + 0.0005 * (90 + 2 * 84.9575),
      6,
    );
    expect(readEnforcedRiskBudget(covered, LONG)?.entriesBeyondLastStop).toBe(0);
    const laddered = book([stopOrder(LONG, 88, 0.5), stopOrder(LONG, 85, 0.5)]);
    expect(decide(laddered, marketBuy(100, 0.1)).kind).toBe('fits');
    const short = book([stopOrder(LONG, 85, 0.5)]);
    expect(decide(short, marketBuy(100, 0.1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
  });

  it('a sized ladder that closes the position leaves a later entry with no stop', () => {
    const ladder = enforcedRiskBook({
      market,
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 95, 1), limitEntry(LONG, 90, 1)],
      farthestBrackets: { long: 95 },
    });
    expect(decide(ladder, marketBuy(100, 0.1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
  });

  it('flat, a resting entry past the planned stop refuses too', () => {
    const flat = enforcedRiskBook({ plannedStops: { long: 59_000 }, orders: [limitEntry(LONG, 58_000, 0.01)] });
    expect(decide(flat, marketBuy(60_000, 0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
  });

  it('an order past the last stop is priced when a stop beyond it covers it', () => {
    const covered = enforcedRiskBook({
      market,
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 95), stopOrder(LONG, 85, 1)],
    });
    expect(decide(covered, limitBuy(90, 1)).kind).toBe('fits');
    // round 16: past what the sized stop covers, a resting rider carries its own stop at the farthest one, 85
    expect(enforceOpeningRisk(covered, limitBuy(90, 2), 'refuse')).toMatchObject({
      send: true,
      sends: [{ nativeSize: 2, bracketStop: 85 }],
    });
    // where the host cannot attach it, a market order is past the last stop, and a resting one needs its own stop
    const unattached = { ...covered, attachedStopOnResting: false };
    expect(decide(unattached, limitBuy(90, 2))).toMatchObject({ kind: 'refuse', reason: 'restingNeedsStop' });
    expect(decide(unattached, limitBuy(90, 2, { attachedStop: 84 })).kind).toBe('fits');
  });
});

describe('available size for the slider', () => {
  it('matches the gate at the assumed fill', () => {
    const budget = readEnforcedRiskBudget(workedExamples.linearAddMore(), LONG, { price: 60_000, marketFilled: true });
    expect(budget?.availableSize).toBe(0.005);
    expect(budget?.availableSizeIsLowerBound).toBe(false);
    const overRisked = readEnforcedRiskBudget(overRiskedBook(), LONG, { price: 60_000, marketFilled: true });
    expect(overRisked).toMatchObject({ availableSize: 0, availableSizeIsLowerBound: false });
    expect(readEnforcedRiskBudget(workedExamples.linearAddMore(), LONG)).not.toHaveProperty('availableSize');
  });
});

describe('TEAL-479: hosts without replacement capability use the current decision baseline', () => {
  // Project decision data explicitly; messages and messageInfo are presentation metadata.
  // unknownBracketEntries is advice metadata #4244 adds on purpose; it does not change admission.
  // Keep every real decision field here and in the master baseline.
  const entries = (rows: readonly EnforcedRiskUnknownBracketEntry[] | undefined) =>
    rows?.map(({ orderId, side, price, nativeSize, filled, addStopAt }) => ({
      orderId,
      side,
      price,
      nativeSize,
      filled,
      addStopAt,
    }));

  const budget = (value: ReturnType<typeof readEnforcedRiskBudget>) =>
    value === null
      ? null
      : {
          side: value.side,
          stopState: value.stopState,
          committedLoss: value.committedLoss,
          maxLoss: value.maxLoss,
          remaining: value.remaining,
          overBy: value.overBy,
          restingEntriesRisk: value.restingEntriesRisk,
          entriesBeyondLastStop: value.entriesBeyondLastStop,
          slices: value.slices.map(({ orderId, price, closedSize, loss }) => ({ orderId, price, closedSize, loss })),
          availableSize: value.availableSize,
          availableSizeIsLowerBound: value.availableSizeIsLowerBound,
        };

  const amend = (value: ReturnType<typeof decideEntryStopAmend>) => {
    switch (value.kind) {
      case 'allow':
        return { kind: value.kind, warning: value.warning && { entries: entries(value.warning.entries) } };
      case 'snap':
        return { kind: value.kind, price: value.price, nativeSize: value.nativeSize };
      case 'refuse':
        return {
          kind: value.kind,
          reason: value.reason,
          maxLossPrice: value.maxLossPrice,
        };
    }
  };

  const decision = (value: ReturnType<typeof enforceOpeningRisk>['decision']) => {
    switch (value.kind) {
      case 'allow':
        return { kind: value.kind, why: value.why };
      case 'fits':
        return {
          kind: value.kind,
          reducingSize: value.reducingSize,
          openingSize: value.openingSize,
          committedLoss: value.committedLoss,
          maxLoss: value.maxLoss,
        };
      case 'cap':
        return {
          kind: value.kind,
          reducingSize: value.reducingSize,
          openingSize: value.openingSize,
          availableSize: value.availableSize,
          committedLoss: value.committedLoss,
          maxLoss: value.maxLoss,
        };
      case 'refuse':
        return {
          kind: value.kind,
          reason: value.reason,
          reducingSize: value.reducingSize,
          openingSize: value.openingSize,
          committedLoss: value.committedLoss,
          maxLoss: value.maxLoss,
        };
    }
  };

  const openingOutcome = (value: ReturnType<typeof enforceOpeningRisk>) =>
    value.send
      ? {
          send: value.send,
          nativeSize: value.nativeSize,
          capped: value.capped,
          decision: decision(value.decision),
          sends: value.sends.map(({ nativeSize, reduceOnly, reserve, bracketStop }) => ({
            nativeSize,
            reduceOnly,
            reserve,
            bracketStop,
          })),
        }
      : { send: value.send, decision: decision(value.decision) };

  // TEAL-479/512 baseline includes TEAL-736's exact-world correction for duplicate known-bracket evidence.
  // Both old digests were reproduced; all 80k books match a control containing only that exact-walk fix.
  // Newly admitted sizes were checked against the independent venue walk before refreshing this baseline.
  // TEAL-559 moved 24 of the 320k answers, each onto an independent brute force's loss; no admitted size changed.
  const baselineDigests = [
    '20a4995b149c9358b95654b5aaef63366821315fbb52fee4a2fc633d281c6d87',
    '8ce432bac56262499cebf4bc11e033b7414b692a3287be3b5220a8b3a201fac0',
  ];

  it.each([1_400_001, 21_400_001])(
    'matches the baseline across 40k absent-capability books (seed %i)',
    (seed) => {
      const hash = createHash('sha256');
      for (let run = 0; run < 40_000; run++) {
        const random = seededRandom(seed + run);
        const pick = (n: number) => Math.floor(random() * n);
        const side = random() < 0.5 ? LONG : SHORT;
        const isLong = side === LONG;
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        const at = (price: number) => (isLong ? price : 200 - price);
        const held = (1 + pick(15)) / 10;
        const stop = at(80 + pick(19));
        const maxLoss = 10 + pick(91);
        const record = random() < 0.5 ? undefined : at(65 + pick(20));
        const rows = Array.from({ length: 1 + pick(2) }, (_, index) =>
          limitEntry(side, at(90 + pick(9)), (1 + pick(10)) / 10, {
            id: `entry-${index}`,
            ...(random() < 0.25 ? { stopLoss: at(85) } : {}),
          }),
        );
        const toStop = at((isLong ? rows[0].price : 200 - rows[0].price) - 1 - pick(30));
        const book = enforcedRiskBook({
          referencePrice: 100,
          positions: [openPosition(side, held, 100)],
          market: { ...LINEAR_BTCUSDT, precision: { price: 0.01, amount: 0.1 } },
          maxLoss: { kind: 'amount', value: maxLoss },
          orders: [stopOrder(side, stop, 0, { id: 'position' }), ...rows],
          farthestBrackets: record === undefined ? {} : isLong ? { long: record } : { short: record },
        });
        const state = reserveRestingEntries(NO_RESERVATIONS, book, 'dormant', 'BTCUSDT', { at: 0, hedged: false });
        const pending = reserveAmend(state, {
          amendId: 'amend',
          venueOrderId: rows[0].id,
          account: 'dormant',
          symbol: 'BTCUSDT',
          side: entrySide,
          leg: 'net',
          price: rows[0].price,
          nativeFilled: 0,
          nativeRemaining: rows[0].amount,
          marketFilled: false,
          bracketStop: toStop,
        });
        const gated = (ledger: EnforcedRiskReservations) => withReservations(book, ledger, 'dormant', 'BTCUSDT');
        const accepted = acknowledgeSend(pending, 'amend', { readAfter: 2, accepted: true });
        const opening = {
          side: entrySide,
          legs: [{ price: 100, nativeSize: 0.3, marketFilled: true }],
          attachedStop: at(99),
        };
        hash.update(
          JSON.stringify(
            [
              budget(readEnforcedRiskBudget(gated(state), side)),
              amend(decideEntryStopAmend(gated(state), gated(pending), side, { orderId: rows[0].id, toStop })),
              budget(readEnforcedRiskBudget(gated(accepted), side)),
              openingOutcome(enforceOpeningRisk(gated(accepted), opening, 'cap')),
            ],
            (_, value) => (value === Infinity ? 'Infinity' : value),
          ),
        );
      }
      expect(hash.digest('hex')).toBe(baselineDigests[seed === 1_400_001 ? 0 : 1]);
    },
    300_000,
  );
});

describe('restingNeedsStop offers only what the gate admits (TEAL-482)', () => {
  const NO_ATTACH = "Not sent. This venue can't attach a stop loss to a resting order of this type.";

  const unattached = (book: EnforcedRiskBook): EnforcedRiskBook => ({ ...book, attachedStopOnResting: false });

  const ladderLong = () =>
    unattached(
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.05, 60_000)],
        orders: [stopOrder(LONG, 59_500, 0.03), stopOrder(LONG, 59_300, 0.03)],
      }),
    );

  const withWholeStop = (book: EnforcedRiskBook, side: PositionSide, price: number): EnforcedRiskBook => ({
    ...book,
    orders: [...book.orders, stopOrder(side, price)],
  });

  it('offers the market order when the same size at the market is admitted', () => {
    const book = unattached(workedExamples.linearAddMore());
    expect(enforceOpeningRisk(book, limitBuy(59_900, 0.005), 'refuse')).toMatchObject({
      send: false,
      decision: { reason: 'restingNeedsStop' },
      messageInfo: expect.any(Object),
      message: `${NO_ATTACH} Send it as a market order instead.`,
    });
    expect(decide(book, marketBuy(60_000, 0.005)).kind).toBe('fits');
  });

  it('names the size that fits when only part of it fits at the market', () => {
    const book = unattached(workedExamples.linearAddMore());
    for (const mode of ['cap', 'refuse'] as const) {
      expect(enforceOpeningRisk(book, limitBuy(59_900, 0.01), mode)).toMatchObject({
        send: false,
        decision: { kind: 'refuse', reason: 'restingNeedsStop' },
        messageInfo: expect.any(Object),
        message: `${NO_ATTACH} Send a market order of 0.005 instead; that size fits within the max loss.`,
      });
    }
    expect(decide(book, marketBuy(60_000, 0.005)).kind).toBe('fits');
    expect(decide(book, marketBuy(60_000, 0.006)).kind).toBe('cap');
    // short: the same, mirrored
    const short = unattached(
      enforcedRiskBook({
        positions: [openPosition(SHORT, 0.089, 60_000)],
        orders: [stopOrder(SHORT, 61_000, 0, { id: 'stop' })],
      }),
    );
    expect(enforceOpeningRisk(short, { ...limitBuy(60_100, 0.01), side: OrderSide.Sell }, 'refuse')).toMatchObject({
      decision: { reason: 'restingNeedsStop' },
      messageInfo: expect.any(Object),
      message: `${NO_ATTACH} Send a market order of 0.004 instead; that size fits within the max loss.`,
    });
    expect(decide(short, marketSell(60_000, 0.004)).kind).toBe('fits');
  });

  it('says why when not even one lot fits at the market', () => {
    const book = unattached(workedExamples.linearAddMore(58_940));
    expect(enforceOpeningRisk(book, limitBuy(59_900, 0.01), 'cap')).toMatchObject({
      send: false,
      decision: { reason: 'restingNeedsStop' },
      messageInfo: expect.any(Object),
      message: `${NO_ATTACH} A market order would not be sent either. Even the smallest size would take this trade past its max loss.`,
    });
    expect(decide(book, marketBuy(60_000, 0.01))).toMatchObject({ reason: 'exceedsMaxLoss' });
  });

  it('beside sized stops, names the whole-position stop that lets the market order go', () => {
    const book = ladderLong();
    // at the market, new size rides only the sized stops' spare 0.01 (TEAL-491: every venue world closes that much)
    expect(decide(book, marketBuy(60_000, 0.02))).toMatchObject({ kind: 'cap', availableSize: 0.01 });
    expect(enforceOpeningRisk(book, limitBuy(59_900, 0.02), 'refuse')).toMatchObject({
      decision: { reason: 'restingNeedsStop' },
      messageInfo: expect.any(Object),
      message: `${NO_ATTACH} Send a market order of 0.01 instead; that size fits within the max loss.`,
    });
    // with no spare size on the sized stops, new size at the market rides no stop
    const exact = unattached(
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.05, 60_000)],
        orders: [stopOrder(LONG, 59_500, 0.03), stopOrder(LONG, 59_300, 0.02)],
      }),
    );
    expect(decide(exact, marketBuy(60_000, 0.02))).toMatchObject({ reason: 'needsAttachedStop' });
    expect(enforceOpeningRisk(exact, limitBuy(59_900, 0.02), 'refuse')).toMatchObject({
      decision: { reason: 'restingNeedsStop' },
      messageInfo: expect.any(Object),
      message: `${NO_ATTACH} A market order needs a stop loss for the whole position: add one at 59300, then send it as a market order.`,
    });
    expect(decide(withWholeStop(exact, LONG, 59_300), marketBuy(60_000, 0.02)).kind).toBe('fits');
    expect(enforceOpeningRisk(exact, limitBuy(59_900, 0.1), 'refuse')).toMatchObject({
      messageInfo: expect.any(Object),
      message: `${NO_ATTACH} A market order needs a stop loss for the whole position: add one at 59300, then send a market order of 0.083.`,
    });
    expect(decide(withWholeStop(exact, LONG, 59_300), marketBuy(60_000, 0.083)).kind).toBe('fits');
    expect(decide(withWholeStop(exact, LONG, 59_300), marketBuy(60_000, 0.084)).kind).toBe('cap');
  });

  it('never offers an order the gate would refuse (property, long and short)', () => {
    const seen: Record<string, number> = {};
    // Include the fixed no-lot control; the generated books may instead get whole-stop advice.
    for (let run = -1; run < 4_000; run++) {
      const random = seededRandom(run + 4_820_001);
      const side = run === -1 || random() < 0.5 ? LONG : SHORT;
      // prices are a long's; a short mirrors them about the 60,000 market
      const at = (price: number) => (side === LONG ? price : 120_000 - price);
      const open = random() < 0.6;
      const stop = 58_930 + Math.round(random() * 970);
      const orders = [];
      if (open && random() < 0.35) {
        orders.push(stopOrder(side, at(stop), 0.03), stopOrder(side, at(stop - 200), 0.03));
      } else if (open) {
        orders.push(stopOrder(side, at(stop)));
      }
      if (random() < 0.3) orders.push(limitEntry(side, at(59_000 + Math.round(random() * 1_000)), 0.01));
      const book =
        run === -1
          ? unattached(workedExamples.linearAddMore(58_940))
          : unattached(
              enforcedRiskBook({
                positions: open ? [openPosition(side, 0.01 + Math.round(random() * 80) / 1_000, 60_000)] : [],
                orders,
                ...(open ? {} : { plannedStops: { [side]: at(stop) } }),
                farthestBrackets: { [side]: at(stop - 200) },
              }),
            );
      const orderSide = side === LONG ? OrderSide.Buy : OrderSide.Sell;
      const size = 0.001 + Math.round(random() * 120) / 1_000;
      const resting = {
        side: orderSide,
        legs: [{ price: at(59_100 + Math.round(random() * 890)), nativeSize: size, marketFilled: false }],
      };
      const outcome = enforceOpeningRisk(book, resting, random() < 0.5 ? 'cap' : 'refuse');
      if (outcome.send || outcome.decision.kind !== 'refuse' || outcome.decision.reason !== 'restingNeedsStop')
        continue;
      const market = (nativeSize: number) => ({
        side: orderSide,
        legs: [{ price: 60_000, nativeSize, marketFilled: true }],
      });
      const admitted = (b: EnforcedRiskBook, nativeSize: number) =>
        ['fits', 'allow'].includes(decide(b, market(nativeSize)).kind);
      const fail = (why: string) => new Error(`run ${run}: ${why}: ${outcome.message}`);
      const advice = outcome.message.slice(NO_ATTACH.length + 1);
      let match: RegExpMatchArray | null;
      if (advice === 'Send it as a market order instead.') {
        if (!admitted(book, size)) throw fail('the same-size market order is not admitted');
        seen.market = (seen.market ?? 0) + 1;
      } else if (
        (match = advice.match(/^Send a market order of (\S+) instead; that size fits within the max loss\.$/))
      ) {
        const fitting = Number(match[1]);
        if (!(fitting < size) || !admitted(book, fitting)) throw fail('the named size is not admitted');
        // The exact gate's bisection may return a conservative cap; the named size itself must pass.
        seen.smaller = (seen.smaller ?? 0) + 1;
      } else if (
        (match = advice.match(
          /^A market order needs a stop loss for the whole position: add one at (\S+), then send (it as a market order|a market order of (\S+))\.$/,
        ))
      ) {
        const covered = withWholeStop(book, side, Number(match[1]));
        const nativeSize = match[3] === undefined ? size : Number(match[3]);
        if (!admitted(covered, nativeSize)) throw fail('the market order beside the named stop is not admitted');
        if (decide(book, market(size)).kind !== 'refuse') throw fail('a stop was named where none is needed');
        seen.wholeStop = (seen.wholeStop ?? 0) + 1;
      } else if (advice.startsWith('A market order would not be sent either. ')) {
        if (decide(book, market(size)).kind !== 'refuse') throw fail('the market order is admitted');
        seen.refused = (seen.refused ?? 0) + 1;
      } else {
        throw fail('unrecognised advice');
      }
    }
    // every branch is reached, so the property has teeth on each
    expect(Object.keys(seen).sort()).toEqual(['market', 'refused', 'smaller', 'wholeStop']);
  }, 120_000);
});

describe('order shapes the walk must read correctly', () => {
  describe('a conditional entry fills no earlier than its trigger, at its own limit', () => {
    const conditionalBuy = (trigger: number, size: number, limit?: number) =>
      limitEntry(LONG, trigger, size, {
        type: OrderType.Conditional,
        ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: limit } }),
      });
    // these entries' stops are unknown: the record holds the farthest stop alone (round 15)
    const book = (orders: ReturnType<typeof stopOrder>[]) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.03, 60_000)],
        orders,
        farthestBrackets: { long: Math.min(...orders.filter((o) => o.reduceOnly).map((o) => o.price)) },
      });

    it('a trigger past the last stop activates only after the stop has flattened the trade', () => {
      // stop 59,000; a buy that triggers at 58,500 and rests at 59,500 opens a long nothing covers
      const past = book([stopOrder(LONG, 59_000), conditionalBuy(58_500, 0.01, 59_500)]);
      expect(readEnforcedRiskBudget(past, LONG)?.entriesBeyondLastStop).toBe(1);
      expect(decide(past, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      // a conditional market buy there too
      const market = book([stopOrder(LONG, 59_000), conditionalBuy(58_500, 0.01)]);
      expect(decide(market, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      // an ordinary resting limit at 59,500 still fills before the stop
      const resting = book([stopOrder(LONG, 59_000), limitEntry(LONG, 59_500, 0.01)]);
      expect(decide(resting, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'fits' });
    });

    it('once activated it pays its limit, and a limit beyond the trigger rests until price reaches it', () => {
      const exit = 58_000 * (1 - 0.0005);
      const lossWithEntry = (fill: number) =>
        0.03 * (60_000 - exit) + 0.01 * (fill - exit) + 0.0005 * 0.01 * fill + 0.0005 * 0.04 * exit;
      const covered = book([stopOrder(LONG, 58_000), conditionalBuy(58_500, 0.01, 59_500)]);
      expect(readEnforcedRiskBudget(covered, LONG)?.committedLoss).toBeCloseTo(lossWithEntry(59_500), 6);
      // trigger 59,500, limit 58,500: activated first, then rests at 58,500
      const restsBeyond = book([stopOrder(LONG, 58_000), conditionalBuy(59_500, 0.01, 58_500)]);
      expect(readEnforcedRiskBudget(restsBeyond, LONG)?.committedLoss).toBeCloseTo(lossWithEntry(58_500), 6);
      // a conditional market buy pays its trigger plus the buffer
      const market = book([stopOrder(LONG, 58_000), conditionalBuy(58_500, 0.01)]);
      expect(readEnforcedRiskBudget(market, LONG)?.committedLoss).toBeCloseTo(lossWithEntry(58_500 * 1.0005), 6);
      // a profit-side trigger fills before price turns: at its limit, as before
      const breakout = book([stopOrder(LONG, 58_000), conditionalBuy(61_000, 0.01, 61_100)]);
      expect(readEnforcedRiskBudget(breakout, LONG)?.committedLoss).toBeCloseTo(lossWithEntry(61_100), 6);
    });

    it('a candidate leg with a trigger is walked from its trigger; an unreadable trigger refuses', () => {
      const stopped = book([stopOrder(LONG, 59_000)]);
      expect(
        decide(stopped, { side: OrderSide.Buy, legs: [{ price: 59_500, nativeSize: 0.001, marketFilled: false }] }),
      ).toMatchObject({ kind: 'fits' });
      expect(
        decide(stopped, {
          side: OrderSide.Buy,
          legs: [{ price: 59_500, nativeSize: 0.001, marketFilled: false, trigger: 58_500 }],
        }),
      ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      expect(
        decide(stopped, {
          side: OrderSide.Buy,
          legs: [{ price: 59_500, nativeSize: 0.001, marketFilled: false, trigger: NaN }],
        }),
      ).toMatchObject({ kind: 'refuse', reason: 'noPrice' });
      // a working trigger entry with no readable trigger is unknown, never dropped
      expect(decide(book([stopOrder(LONG, 59_000), conditionalBuy(0, 0.01)]), marketBuy(60_000, 0.001))).toMatchObject({
        kind: 'refuse',
        reason: 'noPrice',
      });
    });
  });

  it("a protective stop-limit exits at its limit where that is worse: Bybit's StopLoss with a limit", () => {
    const stopLimit = (limit: number) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.04, 60_000)],
        orders: [stopOrder(LONG, 59_000, 0, { extra: { conditionalOrderPrice: limit } })],
      });
    expect(readEnforcedRiskBudget(stopLimit(58_000), LONG)?.committedLoss).toBeCloseTo(
      0.04 * 2_000 + 0.0005 * 0.04 * 58_000,
      6,
    );
    // 80 + 1.16 fits a 100 max; at the trigger alone it read 41.2 + 1.18 and admitted far more
    expect(decide(stopLimit(58_000), marketBuy(60_000, 0.01))).toMatchObject({ kind: 'cap', availableSize: 0.009 });
    // TEAL-485: a limit on the wrong side of the trigger never fills as protection, so the trade is unstopped
    expect(readEnforcedRiskBudget(stopLimit(59_200), LONG)).toMatchObject({
      stopState: 'none',
      committedLoss: Infinity,
    });
    const exit = 59_000 * (1 - 0.0005);
    // a limit within the buffer of its trigger exits no better than a market stop there
    expect(readEnforcedRiskBudget(stopLimit(58_980), LONG)?.committedLoss).toBeCloseTo(
      0.04 * (60_000 - exit) + 0.0005 * 0.04 * exit,
      6,
    );
  });

  describe('one-way: resting and reserved entries never earn closing credit, and take the credit they could', () => {
    const PER_UNIT = 1_121.0; // a market sell at 60,000 stopped by the planned 61,000 stop
    const longBook = (extra: Partial<Parameters<typeof enforcedRiskBook>[0]> = {}) =>
      enforcedRiskBook({ positions: [openPosition(LONG, 0.05, 60_000)], plannedStops: { short: 61_000 }, ...extra });
    const reservedSell = (nativeSize: number) => ({
      side: OrderSide.Sell,
      price: 60_000,
      nativeSize,
      marketFilled: true,
      stop: 61_000,
    });
    const restingSell = (nativeSize: number) =>
      limitEntry(SHORT, 60_000, nativeSize, { type: OrderType.Market, stopLoss: 61_000 });

    it('lead (a): a resting sell smaller than the long counts fully as a short opening', () => {
      // the long can close first (its own stop, a reduce-only close) and leave the sell opening ungated
      const book = longBook({ orders: [restingSell(0.03)] });
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(0.03 * PER_UNIT, 4);
      // the resting sell may close 0.03 of the long first, so the candidate closes only 0.02 and opens 0.06
      // beside it: 0.09 x 1,121 is past 100, and 0.03 + x must fit 100 / 1,121
      const decision = decide(book, marketSell(60_000, 0.08));
      expect(decision).toMatchObject({ kind: 'cap', availableSize: 0.059 });
      expect(decision.kind === 'cap' && decision.reducingSize).toBeCloseTo(0.02, 12);
      expect(decision.kind === 'cap' && decision.openingSize).toBeCloseTo(0.06, 12);
    });

    it('a reserved sell earns no closing credit either, and takes what it may close', () => {
      const book = longBook({ extraEntries: [reservedSell(0.03)] });
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(0.03 * PER_UNIT, 4);
      const past = longBook({ extraEntries: [reservedSell(0.08)] });
      expect(readEnforcedRiskBudget(past, SHORT)?.committedLoss).toBeCloseTo(0.08 * PER_UNIT, 4);
      // the reserved 0.08 may close the whole long first: the candidate is all opening, and 0.08 + x must fit
      expect(decide(past, marketSell(60_000, 0.08))).toMatchObject({
        kind: 'cap',
        reducingSize: 0,
        openingSize: 0.08,
        availableSize: 0.009,
      });
    });

    it('a candidate over a side its resting sells over-risk still sends its reducing part in cap mode', () => {
      // credited, the resting 0.09 opened nothing past the 0.2 long; in full it is 100.89 against 100
      const book = longBook({ positions: [openPosition(LONG, 0.2, 60_000)], orders: [restingSell(0.09)] });
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(0.09 * PER_UNIT, 4);
      // the long less the resting 0.09 leaves 0.11 to close
      const flip = marketSell(60_000, 0.15);
      const decision = decide(book, flip);
      expect(decision).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      expect(decision.kind === 'refuse' && decision.reducingSize).toBeCloseTo(0.11, 12);
      const outcome = enforceOpeningRisk(book, flip, 'cap');
      expect(outcome).toMatchObject({ send: true, capped: true, sends: [{ reduceOnly: true, reserve: 'close' }] });
      expect(outcome.send && outcome.nativeSize).toBeCloseTo(0.11, 12);
      expect(enforceOpeningRisk(book, flip, 'refuse').send).toBe(false);
    });

    it('a resting plain sell earns no closing credit either: anything may close the long before it fills', () => {
      // the long's own stop, a reduce-only close or a take profit may close it first; the sell then opens
      const book = longBook();
      const resting = { side: OrderSide.Sell, legs: [{ price: 60_050, nativeSize: 0.05, marketFilled: false }] };
      expect(classifyExposure(resting, book.positions, LINEAR_BTCUSDT)).toMatchObject({
        reducingSize: 0,
        openingSize: 0.05,
      });
      expect(decide(book, resting)).toMatchObject({ kind: 'fits', reducingSize: 0, openingSize: 0.05 });
      expect(decide({ ...book, plannedStops: undefined }, resting)).toMatchObject({ kind: 'refuse', reason: 'noStop' });
      expect(enforceOpeningRisk({ ...book, plannedStops: undefined }, resting, 'cap')).toMatchObject({
        send: false,
        messageInfo: expect.any(Object),
        message:
          'Not sent: an order that rests and is not reduce-only opens if anything else closes the position first. ' +
          'The trade has no stop loss. A reduce-only order goes through.',
      });
      // as a reduce-only order it is a take profit, and always passes
      expect(decide({ ...book, plannedStops: undefined }, { ...resting, reduceOnly: true })).toEqual({
        kind: 'allow',
        why: 'reducing',
      });
    });

    it('NX doc review F1: a plain order gets no closing credit an over-risked side has already taken', () => {
      // the resting 0.09 and the reserved 0.05 may close the whole 0.05 long first: a plain sell would open
      const book = longBook({ orders: [restingSell(0.09)], extraEntries: [reservedSell(0.05)] });
      const plain = marketSell(60_000, 0.05);
      expect(decide(book, plain)).toMatchObject({ kind: 'refuse', reason: 'overRisked', reducingSize: 0 });
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(book, plain, mode)).toEqual({
          send: false,
          decision: expect.objectContaining({ kind: 'refuse', reason: 'overRisked' }),
          messageInfo: expect.any(Object),
          message:
            'Not sent: orders already working close the position first, so this order would open. ' +
            'The trade already risks more than the max loss. A reduce-only close goes through.',
        });
      }
    });

    it('reduce-only orders and closes still pass over an over-risked side', () => {
      const book = longBook({ orders: [restingSell(0.09)], extraEntries: [reservedSell(0.05)] });
      for (const candidate of [
        marketSell(60_000, 0.2, { reduceOnly: true }),
        marketSell(60_000, 0.2, { closesPosition: true }),
      ]) {
        expect(decide(book, candidate)).toEqual({ kind: 'allow', why: 'reducing' });
        for (const mode of ['cap', 'refuse'] as const) {
          // the venue caps these at the position: they reserve only as pending closes
          expect(enforceOpeningRisk(book, candidate, mode)).toMatchObject({
            send: true,
            nativeSize: 0.2,
            sends: [{ nativeSize: 0.2, reduceOnly: true, reserve: 'close' }],
          });
        }
      }
    });

    it('review A: a resting sell with an unreadable price or trigger refuses the flip, whose close still goes', () => {
      const flipBook = (resting: ReturnType<typeof limitEntry>) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 1, 60_000)],
          orders: [stopOrder(SHORT, 61_000), resting],
          farthestBrackets: { short: 61_000 },
        });
      const flip = marketSell(60_000, 1.01);
      // priced at 60,500, the resting sell opens 0.5 short whatever the long does: far past $100
      expect(decide(flipBook(limitEntry(SHORT, 60_500, 0.5)), flip)).toMatchObject({
        kind: 'refuse',
        reason: 'overRisked',
      });
      for (const resting of [
        limitEntry(SHORT, NaN, 0.5),
        limitEntry(SHORT, 0, 0.5),
        limitEntry(SHORT, 0, 0.5, { type: OrderType.Conditional }),
      ]) {
        const book = flipBook(resting);
        // the resting 0.5 may close half the long first, so the flip closes only the other half
        expect(decide(book, flip)).toMatchObject({ kind: 'refuse', reason: 'noPrice', reducingSize: 0.5 });
        expect(enforceOpeningRisk(book, flip, 'refuse').send).toBe(false);
        expect(enforceOpeningRisk(book, flip, 'cap')).toMatchObject({ send: true, nativeSize: 0.5, capped: true });
      }
    });

    it('CodeRabbit: a sell past the last stop opens there, whatever order the sells are listed in', () => {
      const pastStop = { side: OrderSide.Sell, price: 61_000, nativeSize: 0.05, marketFilled: false };
      const sentSell = reservedSell(0.05);
      for (const extraEntries of [
        [pastStop, sentSell],
        [sentSell, pastStop],
      ]) {
        // the market sell opens a short at once; the 61,000 sell opens another after the 60,500 stop has fired
        const book = enforcedRiskBook({
          positions: [openPosition(LONG, 0.05, 60_000)],
          orders: [stopOrder(SHORT, 60_500)],
          extraEntries,
          farthestBrackets: { short: 60_500 },
        });
        const budget = readEnforcedRiskBudget(book, SHORT);
        expect(budget?.entriesBeyondLastStop).toBe(1);
        expect(budget?.committedLoss).toBe(Infinity);
        expect(decide(book, marketSell(60_000, 0.06))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      }
    });

    it('sells that fill together all open in full, however they are listed', () => {
      // both fill at once: a market sell (59,970 with the buffer) and a marketable limit sell at 59,000
      const exit = 61_000 * 1.0005;
      const opened = (fill: number) => 0.04 * (exit - fill) + 0.0005 * 0.04 * (fill + exit);
      const marketable = limitEntry(SHORT, 59_000, 0.04);
      const sent = reservedSell(0.04);
      for (const [orders, extraEntries] of [
        [[marketable], [sent]],
        [[], [sent, { side: OrderSide.Sell, price: 59_000, nativeSize: 0.04, marketFilled: false }]],
        [[], [{ side: OrderSide.Sell, price: 59_000, nativeSize: 0.04, marketFilled: false }, sent]],
      ] as const) {
        const book = enforcedRiskBook({
          positions: [openPosition(LONG, 0.04, 60_000)],
          orders: [stopOrder(SHORT, 61_000), ...orders],
          extraEntries,
          farthestBrackets: { short: 61_000 },
        });
        expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(opened(59_000) + opened(59_970), 6);
      }
    });
  });

  it('a stop-limit exits at its limit, a sized trailing stop closes its size, a close flag is a full stop', () => {
    const stopLimit = enforcedRiskBook({
      positions: [openPosition(LONG, 0.089, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0, { type: OrderType.Conditional, extra: { conditionalOrderPrice: 58_900 } })],
    });
    const atLimit = readEnforcedRiskBudget(stopLimit, LONG);
    expect(atLimit?.committedLoss).toBeCloseTo(0.089 * (60_000 - 58_900) + 0.0005 * 0.089 * 58_900, 6);

    const trailing = (size: number, overrides: Parameters<typeof stopOrder>[3] = {}) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [stopOrder(LONG, 59_000, size, { type: OrderType.TrailingStopLoss, ...overrides })],
      });
    // a sized trailing stop protects only its own size; the rest of the position is unstopped
    expect(readEnforcedRiskBudget(trailing(0.01), LONG)?.stopState).toBe('partially');
    expect(decide(trailing(0.01), marketBuy(60_000, 0.001))).toMatchObject({ reason: 'notFullyStopped' });
    // a whole-position trailing stop says so: amount 0 or the close flag
    expect(readEnforcedRiskBudget(trailing(0), LONG)?.stopState).toBe('fully');
    expect(readEnforcedRiskBudget(trailing(0.01, { close: true }), LONG)?.stopState).toBe('fully');

    const closeFlag = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0.1, { close: true })],
    });
    expect(readEnforcedRiskBudget(closeFlag, LONG)?.stopState).toBe('fully');
  });

  it('Binance COIN-M: a reduce-only trailing stop for 2 contracts with close false covers only 2 contracts', () => {
    const coinM = (orders: ReturnType<typeof stopOrder>[]) =>
      enforcedRiskBook({ market: INVERSE_BTCUSD, positions: [openPosition(LONG, 10, 60_000, INVERSE_BTCUSD)], orders });
    const trailingTwo = stopOrder(LONG, 59_000, 2, {
      id: 'trail',
      type: OrderType.TrailingStopLoss,
      close: false,
      reduceOnly: true,
    });
    const alone = readEnforcedRiskBudget(coinM([trailingTwo]), LONG);
    expect(alone?.stopState).toBe('partially');
    expect(alone?.committedLoss).toBe(Infinity);
    expect(alone?.slices.map((slice) => [slice.orderId, slice.closedSize])).toEqual([['trail', 2]]);
    expect(decide(coinM([trailingTwo]), marketBuy(60_000, 1))).toMatchObject({
      kind: 'refuse',
      reason: 'notFullyStopped',
    });
    // a full stop beyond it takes the other 8
    const withFull = readEnforcedRiskBudget(coinM([trailingTwo, stopOrder(LONG, 58_000, 0, { id: 'full' })]), LONG);
    expect(withFull?.stopState).toBe('fully');
    expect(withFull?.slices.map((slice) => [slice.orderId, slice.closedSize])).toEqual([
      ['trail', 2],
      ['full', 8],
    ]);
  });

  it('short side mirrors the long side', () => {
    const book = enforcedRiskBook({ plannedStops: { short: 61_000 } });
    const decision = decide(book, marketSell(60_000, 1));
    // gross 61,030.5 − 59,970 = 1,060.5; fees 0.0005 × (59,970 + 61,030.5) = 60.50
    expect(decision).toMatchObject({ kind: 'cap', availableSize: Math.floor((100 / 1_121.0) * 1000) / 1000 });
  });
});

describe('fail-closed inputs', () => {
  it('refuses a leg whose size is NaN, infinite, negative or missing, and never sends it', () => {
    const book = workedExamples.linearFirstEntry();
    const empty = { side: OrderSide.Buy, legs: [] };
    for (const candidate of [
      marketBuy(60_000, NaN),
      marketBuy(60_000, Infinity),
      marketBuy(60_000, -5),
      marketBuy(60_000, 0),
      empty,
    ]) {
      expect(decide(book, candidate)).toEqual({
        kind: 'refuse',
        reason: 'unknownSize',
        reducingSize: 0,
        openingSize: 0,
      });
      expect(enforceOpeningRisk(book, candidate, 'refuse').send).toBe(false);
      expect(enforceOpeningRisk(book, candidate, 'cap').send).toBe(false);
    }
    // a one-way flip with an unreadable leg sends not even its closing part
    const long = enforcedRiskBook({ positions: [openPosition(LONG, 0.05, 60_000)], orders: [stopOrder(LONG, 59_000)] });
    expect(enforceOpeningRisk(long, marketSell(60_000, NaN), 'cap').send).toBe(false);
    // R3 still needs no size
    expect(decide(book, marketSell(60_000, NaN, { reduceOnly: true }))).toEqual({ kind: 'allow', why: 'reducing' });
  });

  it('treats a position with no entry price as unknown, never as profit', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(LONG, 0.089, 0)],
      orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' })],
    });
    expect(decide(book, marketBuy(60_000, 50))).toMatchObject({ kind: 'refuse', reason: 'unknownSize' });
    expect(readEnforcedRiskBudget(book, LONG)).toBeNull();
    expect(maxLossStopPrice(book, LONG, 'stop')).toBeNull();
  });

  it('counts every open row on the side, one lot each', () => {
    // isolated and cross rows for one symbol: together they are A2's 0.089 BTC
    const book = enforcedRiskBook({
      positions: [
        openPosition(LONG, 0.05, 60_000, LINEAR_BTCUSDT, { id: 'isolated' }),
        openPosition(LONG, 0.039, 60_000, LINEAR_BTCUSDT, { id: 'cross' }),
      ],
      orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' })],
    });
    expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeCloseTo(94.25, 2);
    expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'cap', availableSize: 0.005 });
  });

  it('prices a working market row with no price at the market, and refuses a resting row with none', () => {
    const marketRow = limitEntry(LONG, 0, 0.05, {
      type: OrderType.Market,
      status: OrderStatus.Creating,
      stopLoss: 59_000,
    });
    const book = enforcedRiskBook({ plannedStops: { long: 59_000 }, orders: [marketRow] });
    const decision = decide(book, marketBuy(60_000, 50));
    expect(decision.kind).toBe('cap');
    // the row costs what a 0.05 market buy at 60,000 costs, so 0.089 − 0.05 is left
    expect(decision.kind === 'cap' && decision.availableSize).toBe(0.039);
    const restingRow = enforcedRiskBook({ plannedStops: { long: 59_000 }, orders: [limitEntry(LONG, 0, 0.05)] });
    expect(decide(restingRow, marketBuy(60_000, 50))).toMatchObject({ kind: 'refuse', reason: 'noPrice' });
    expect(readEnforcedRiskBudget(restingRow, LONG)).toBeNull();
    const unreadable = enforcedRiskBook({
      plannedStops: { long: 59_000 },
      orders: [limitEntry(LONG, 59_800, 0.05, { extra: { remainingNative: NaN } })],
    });
    expect(decide(unreadable, marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'unknownSize' });
  });

  it('a sized stop with no native size left protects nothing', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0.05, { extra: { remainingNative: 0 } })],
    });
    expect(readEnforcedRiskBudget(book, LONG)?.stopState).toBe('none');
    expect(decide(book, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'noStop' });
  });

  it('a reserved entry whose stop is already through its fill exits at the market: its loss is the buffer and fees', () => {
    // filled at up to 60,030, stopped at about 59,970: 60 slippage + 0.0005 × (60,030 + 59,970) fees = 120 per BTC
    // (round 13, review B N2)
    const reserved = enforcedRiskBook({
      extraEntries: [{ side: OrderSide.Buy, price: 60_000, nativeSize: 0.833, marketFilled: true, stop: 65_000 }],
    });
    expect(readEnforcedRiskBudget(reserved, LONG)?.committedLoss).toBeCloseTo(0.833 * 120, 4);
  });

  describe('an attached stop at or past the market on the wrong side (TEAL-1281)', () => {
    describe.each([
      [LONG, 'buy'],
      [SHORT, 'sell'],
    ] as const)('%s', (side) => {
      const isLong = side === LONG;
      // every price mirrored around the 60,000 market
      const at = (price: number) => (isLong ? price : 120_000 - price);
      const planned = (stop: number) => enforcedRiskBook({ plannedStops: isLong ? { long: stop } : { short: stop } });
      const order = (leg: Partial<EnforcedRiskLeg>, attachedStop?: number): EnforcedRiskCandidate => ({
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        legs: [{ price: 60_000, nativeSize: 5, marketFilled: false, ...leg }],
        ...(attachedStop === undefined ? {} : { attachedStop }),
      });
      const legs = {
        market: { marketFilled: true },
        restingLimit: { price: at(58_000) },
        crossingLimit: { price: at(62_000) },
      };

      it.each([
        ['market', 60_000],
        ['market', 61_000],
        ['market', 65_000],
        ['restingLimit', 60_000],
        ['restingLimit', 61_000],
        ['crossingLimit', 60_000],
        ['crossingLimit', 61_000],
        ['crossingLimit', 63_000],
      ] as const)('%s with a stop at %s is refused, as a planned stop there is', (kind, stop) => {
        const attached = decide(enforcedRiskBook(), order(legs[kind], at(stop)));
        const off = decide(planned(at(stop)), order(legs[kind]));
        expect(off.kind).toBe('refuse');
        expect(attached).toMatchObject({ kind: 'refuse', reason: 'ownStopWrongSide' });
      });

      it.each([
        ['market', 59_000],
        ['restingLimit', 57_000],
        ['crossingLimit', 59_000],
      ] as const)('%s with a valid stop at %s is sized as the planned stop sizes it', (kind, stop) => {
        const attached = decide(enforcedRiskBook(), order(legs[kind], at(stop)));
        expect(attached.kind).toBe('cap');
        expect(attached).toEqual(decide(planned(at(stop)), order(legs[kind])));
      });

      it('refuses it on an open, fully stopped position too, and on any rung of a ladder', () => {
        const open = enforcedRiskBook({
          positions: [openPosition(side, 0.01, 60_000)],
          orders: [stopOrder(side, at(59_000))],
        });
        expect(decide(open, order(legs.market, at(61_000)))).toMatchObject({
          kind: 'refuse',
          reason: 'ownStopWrongSide',
        });
        expect(decide(open, order(legs.market, at(59_500))).kind).toBe('cap');
        const rungs = [58_000, 59_000].map((price) => ({ price: at(price), nativeSize: 0.01, marketFilled: false }));
        const ladder = (attachedStop: number) => ({ ...order({}, attachedStop), legs: rungs });
        expect(decide(enforcedRiskBook(), ladder(at(61_000))).kind).toBe('refuse');
        expect(decide(enforcedRiskBook(), ladder(at(57_000))).kind).toBe('fits');
      });

      it.each([
        // [trigger, limit, stop, the answer with the stop planned (Auto SL off)]
        [65_000, undefined, 61_000, 'fits'],
        [65_000, undefined, 60_000, 'fits'],
        [65_000, undefined, 59_000, 'fits'],
        [65_000, undefined, 65_000, 'noStop'],
        [65_000, undefined, 66_000, 'noStop'],
        // the nearer of the trigger and the limit to the stop
        [65_000, 65_500, 64_900, 'fits'],
        [65_000, 65_500, 65_200, 'noStop'],
        [65_000, 64_000, 63_000, 'fits'],
        [65_000, 64_000, 64_500, 'noStop'],
        // the trigger is already past the market
        [59_500, undefined, 60_000, 'noStop'],
        [59_500, undefined, 61_000, 'noStop'],
        [59_500, undefined, 59_000, 'fits'],
      ] as const)('trigger %s, limit %s, stop %s: %s, with Auto SL on and off', (trigger, limit, stop, answer) => {
        const entry = {
          price: at(limit ?? trigger),
          trigger: at(trigger),
          marketFilled: limit === undefined,
          nativeSize: 0.01,
        };
        const on = enforceOpeningRisk(enforcedRiskBook(), order(entry, at(stop)), 'cap');
        const off = enforceOpeningRisk(planned(at(stop)), order(entry), 'cap');
        expect(on.decision.kind === 'refuse' ? on.decision.reason : on.decision.kind).toBe(
          answer === 'noStop' ? 'ownStopWrongSide' : answer,
        );
        if (answer === 'noStop') expect(off).toMatchObject({ send: false, decision: { kind: 'refuse', reason: answer } });
        else expect(off).toEqual(on);
        if (on.send) expect(on.sends[0].bracketStop).toBe(at(stop));
      });

      describe.each([
        ['no position', []],
        ['an open position fully stopped', [openPosition(side, 0.01, 60_000)], [stopOrder(side, at(57_500))]],
      ] as const)('%s', (_name, positions, orders: readonly Order[] = []) => {
        const held = enforcedRiskBook({ positions: [...positions], orders: [...orders] });
        const leg = (price: number, extra: Partial<EnforcedRiskLeg> = {}) => ({ price: at(price), ...extra });
        const trigger = (price: number, limit?: number) =>
          leg(limit ?? price, { trigger: at(price), marketFilled: limit === undefined });

        it.each([
          ['a limit past its stop', leg(58_000), 59_000],
          ['a limit at its stop', leg(58_000), 58_000],
          ['a limit with its stop past the market', leg(58_000), 61_000],
          ['a crossing limit', leg(62_000), 61_000],
          ['a market order', leg(60_000, { marketFilled: true }), 61_000],
          ['a market order with its stop at the market', leg(60_000, { marketFilled: true }), 60_000],
          ['a stop entry', trigger(65_000), 65_500],
          ['a stop limit past its stop', trigger(65_000, 59_000), 59_500],
          ['a trigger already past the market', trigger(58_000), 59_000],
        ] as const)('refuses %s', (_kind, entry, stop) => {
          const decision = decide(held, order({ ...entry, nativeSize: 5 }, at(stop)));
          expect(decision).toMatchObject({ kind: 'refuse', reason: 'ownStopWrongSide' });
        });

        it.each([
          ['a limit', leg(58_000), 57_000],
          ['a limit one tick before its stop', leg(58_000), 57_999.9],
          ['a crossing limit', leg(62_000), 59_000],
          ['a market order', leg(60_000, { marketFilled: true }), 59_000],
          ['a stop entry', trigger(65_000), 61_000],
        ] as const)('still sends %s with a valid stop', (_kind, entry, stop) => {
          expect(decide(held, order({ ...entry, nativeSize: 0.001 }, at(stop))).kind).toBe('fits');
        });
      });

      it('refuses a ladder with one rung past its stop, and leaves an add with no typed stop as it was', () => {
        const legs = [59_500, 58_000].map((price) => ({ price: at(price), nativeSize: 0.01, marketFilled: false }));
        const open = enforcedRiskBook({ positions: [openPosition(side, 0.01, 60_000)] });
        const stopped = { ...open, orders: [stopOrder(side, at(57_000))] };
        const ladder = (attachedStop: number) => ({ ...order({}, at(attachedStop)), legs });
        expect(decide(stopped, ladder(59_000))).toMatchObject({ kind: 'refuse', reason: 'ownStopWrongSide' });
        expect(decide(stopped, ladder(57_500)).kind).toBe('fits');
        expect(decide(stopped, { ...order({}), legs }).kind).toBe('fits');
        expect(decide(open, { ...order({}), legs })).toMatchObject({ kind: 'refuse', reason: 'noStop' });
      });

      it('names the venue, not the stop, where it cannot attach one to a trigger order', () => {
        const entry = { price: at(65_000), marketFilled: true, trigger: at(65_000), nativeSize: 0.01 };
        for (const stop of [61_000, 59_000]) {
          const book = { ...planned(at(stop)), attachedStopOnResting: false };
          expect(decide(book, order(entry))).toMatchObject({ kind: 'refuse', reason: 'restingNeedsStop' });
        }
      });

      it('judges a trigger ahead of the market where its order fills', () => {
        const entry = { price: at(65_000), marketFilled: true, trigger: at(65_000), nativeSize: 0.01 };
        expect(decide(enforcedRiskBook(), order(entry, at(61_000))).kind).toBe('fits');
        for (const stop of [65_000, 66_000])
          expect(decide(enforcedRiskBook(), order(entry, at(stop)))).toMatchObject({ reason: 'ownStopWrongSide' });
        const limited = { ...entry, marketFilled: false, price: at(64_000) };
        expect(decide(enforcedRiskBook(), order(limited, at(63_000))).kind).toBe('fits');
        expect(decide(enforcedRiskBook(), order(limited, at(64_500)))).toMatchObject({ reason: 'ownStopWrongSide' });
      });

      it('never holds back a reduce-only order, and no price stays no price', () => {
        const wrong = order(legs.market, at(61_000));
        expect(decide(enforcedRiskBook(), { ...wrong, reduceOnly: true }).kind).toBe('allow');
        const unpriced = { ...enforcedRiskBook(), referencePrice: undefined };
        expect(decide(unpriced, wrong)).toMatchObject({ kind: 'refuse', reason: 'noPrice' });
      });
    });
  });

  it('a resting entry that fills only past its own attached stop refuses, as the book reads it once reserved', () => {
    // a 50,000 buy limit with a stop at 55,000 (a venue refuses such a stop): nothing is sure to close it
    const candidate = limitBuy(50_000, 1, { attachedStop: 55_000 });
    expect(decide(enforcedRiskBook(), candidate)).toMatchObject({ kind: 'refuse', reason: 'ownStopWrongSide' });
    const reserved = enforcedRiskBook({
      extraEntries: [{ side: OrderSide.Buy, price: 50_000, nativeSize: 1, marketFilled: false, stop: 55_000 }],
    });
    expect(readEnforcedRiskBudget(reserved, LONG)?.entriesBeyondLastStop).toBe(1);
  });

  it('refuses on a NaN buffer or a negative or NaN taker fee', () => {
    const planned = { plannedStops: { long: 59_000 } };
    for (const book of [
      enforcedRiskBook({ ...planned, bufferBps: NaN }),
      enforcedRiskBook({ ...planned, bufferBps: -5 }),
      enforcedRiskBook({ ...planned, market: { ...LINEAR_BTCUSDT, takerFee: -0.0005 } }),
      enforcedRiskBook({ ...planned, market: { ...LINEAR_BTCUSDT, takerFee: NaN } }),
    ]) {
      expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'invalidFeeOrBuffer' });
      expect(readEnforcedRiskBudget(book, LONG)).toBeNull();
    }
  });

  it('refuses on a NaN position entry', () => {
    const book = enforcedRiskBook({ positions: [openPosition(LONG, 0.089, NaN)], orders: [stopOrder(LONG, 59_000)] });
    expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'unknownSize' });
  });

  describe('a stop edit while the trade cannot be modelled', () => {
    const longBook = workedExamples.linearAddMore();
    const shortBook = enforcedRiskBook({
      positions: [openPosition(SHORT, 0.089, 60_000)],
      orders: [stopOrder(SHORT, 61_000, 0, { id: 'stop' })],
    });
    const quantoBook = enforcedRiskBook({
      market: QUANTO_ETHUSD,
      referencePrice: 3_000,
      positions: [openPosition(LONG, 1, 3_000, QUANTO_ETHUSD)],
      orders: [stopOrder(LONG, 2_950, 0, { id: 'stop' })],
    });
    const gaps = [
      { name: 'positions not loaded', gap: { positionsLoaded: false }, reason: 'unknownSize' },
      { name: 'no reference price', gap: { referencePrice: undefined }, reason: 'noPrice' },
      {
        name: 'an unreadable position size',
        gap: { positions: [openPosition(LONG, NaN, 60_000), openPosition(SHORT, NaN, 60_000)] },
        reason: 'unknownSize',
      },
    ] as const;
    // [side, book, a closer stop, a farther stop]
    const sides = [
      [LONG, longBook, 59_500, 58_500],
      [SHORT, shortBook, 60_500, 61_500],
    ] as const;

    for (const { name, gap, reason } of gaps) {
      for (const [side, book, closer, farther] of sides) {
        it(`${side}, ${name}: closer passes, farther refuses with ${reason}`, () => {
          const blind = { ...book, ...gap };
          expect(editStop(blind, side, 'stop', closer, 'snap')).toEqual({ kind: 'allow' });
          for (const mode of ['snap', 'refuse'] as const) {
            const refused = editStop(blind, side, 'stop', farther, mode);
            expect(refused).toMatchObject({ kind: 'refuse', reason, maxLossPrice: null });
            expect(refused.kind === 'refuse' && refused.message).toMatch(/^Stop not moved farther\. .*Retry when/);
            expect(refused.kind === 'refuse' && refused.message).toMatch(/Moving it closer still works\.$/);
          }
          const from = book.orders[0].price;
          // a book that already holds the farther edit still reads as farther
          const held = { ...blind, orders: [{ ...book.orders[0], price: farther }] };
          expect(
            decideStopEdit(held, side, { orderId: 'stop', fromPrice: from, toPrice: farther }, 'snap'),
          ).toMatchObject({
            kind: 'refuse',
            reason,
          });
          // a no-move edit is not closer
          expect(editStop(blind, side, 'stop', from, 'snap').kind).toBe('refuse');
          // a stop missing from the book: the edit's own prices still give its direction
          const missing = (toPrice: number) => ({ orderId: 'missing', fromPrice: from, toPrice });
          expect(decideStopEdit(blind, side, missing(closer), 'snap')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(blind, side, missing(farther), 'snap')).toMatchObject({ kind: 'refuse', reason });
        });
      }
    }

    it('quanto without a BTC price: closer passes, farther refuses with noPrice instead of pricing zero loss', () => {
      expect(editStop(quantoBook, LONG, 'stop', 2_980, 'refuse')).toEqual({ kind: 'allow' });
      for (const btcPrice of [undefined, 0]) {
        const blind = { ...quantoBook, ctx: { ...quantoBook.ctx, btcPrice } };
        expect(editStop(blind, LONG, 'stop', 2_900, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'noPrice',
        });
      }
      // with a BTC price the edit is priced: 1 contract to 2,000 loses about 0.0167 BTC, past 0.005
      const priced = { ...quantoBook, ctx: { ...quantoBook.ctx, btcPrice: 60_000 } };
      expect(editStop(priced, LONG, 'stop', 2_000, 'refuse')).toMatchObject({ reason: 'exceedsMaxLoss' });
    });
  });

  describe('a stop edit the walk cannot price, with data present', () => {
    const position = { long: openPosition(LONG, 0.089, 60_000), short: openPosition(SHORT, 0.089, 60_000) };
    // [side, a closer stop, a farther stop]
    const sides = [
      [LONG, 59_500, 10_000],
      [SHORT, 60_500, 90_000],
    ] as const;
    for (const [side, closer, farther] of sides) {
      const from = side === LONG ? 59_000 : 61_000;
      const edit = (toPrice: number) => ({ orderId: 'stop', fromPrice: from, toPrice });
      const withStop = (overrides: Parameters<typeof stopOrder>[3], size = 0.05) =>
        enforcedRiskBook({
          positions: [side === LONG ? position.long : position.short],
          orders: [stopOrder(side, from, size, { id: 'stop', ...overrides })],
        });

      it(`${side}: a sized stop with an unreadable size refuses farther with unknownSize`, () => {
        const book = withStop({ extra: { remainingNative: NaN } });
        expect(decideStopEdit(book, side, edit(closer), 'snap')).toEqual({ kind: 'allow' });
        expect(decideStopEdit(book, side, edit(farther), 'snap')).toMatchObject({
          kind: 'refuse',
          reason: 'unknownSize',
        });
      });

      it(`${side}: a stop missing from the book, not reduce-only, or with nothing left refuses farther`, () => {
        for (const book of [
          enforcedRiskBook({ positions: [side === LONG ? position.long : position.short] }),
          withStop({ reduceOnly: false }),
          withStop({ extra: { remainingNative: 0 } }),
          withStop({ status: OrderStatus.Canceling }),
        ]) {
          expect(decideStopEdit(book, side, edit(closer), 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(book, side, edit(farther), 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'stopNotFound',
            maxLossPrice: null,
          });
          expect(maxLossStopPrice(book, side, 'stop')).toBeNull();
        }
      });
    }
  });

  it('treats an unreadable stop as unknown, never as missing, so a planned stop cannot take over', () => {
    for (const [stop, reason] of [
      [stopOrder(LONG, NaN, 0, { id: 'stop' }), 'noPrice'],
      [stopOrder(LONG, 59_900, 0.05, { id: 'stop', extra: { remainingNative: NaN } }), 'unknownSize'],
      [stopOrder(LONG, 59_900, -1, { id: 'stop' }), 'unknownSize'],
    ] as const) {
      // flat with a planned stop at 59,000: dropping the venue stop would size against the plan
      const book = enforcedRiskBook({ plannedStops: { long: 59_000 }, orders: [stop] });
      expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason });
      expect(readEnforcedRiskBudget(book, LONG)).toBeNull();
      expect(enforceOpeningRisk(book, marketBuy(60_000, 1), 'cap').send).toBe(false);
      // reducing still passes, and so does moving a stop closer
      expect(decide(book, marketSell(60_000, 1, { reduceOnly: true }))).toEqual({ kind: 'allow', why: 'reducing' });
      expect(decideStopEdit(book, LONG, { orderId: 'stop', fromPrice: 59_900, toPrice: 59_950 }, 'refuse')).toEqual({
        kind: 'allow',
      });
    }
  });

  it('refuses a stop edit to an unreadable price', () => {
    for (const price of [NaN, Infinity, 0, -1]) {
      expect(editStop(workedExamples.linearAddMore(), LONG, 'stop', price, 'snap')).toEqual({
        kind: 'refuse',
        reason: 'noPrice',
        maxLossPrice: null,
        messageInfo: expect.any(Object),
        message: 'Stop not moved: the new stop price cannot be read.',
      });
    }
    expect(
      decideStopEdit(
        workedExamples.linearAddMore(),
        LONG,
        { orderId: 'stop', fromPrice: NaN, toPrice: 58_000 },
        'snap',
      ),
    ).toEqual({
      kind: 'refuse',
      reason: 'noPrice',
      maxLossPrice: null,
      messageInfo: expect.any(Object),
      message: "Stop not moved: the stop's current price cannot be read.",
    });
  });
});

describe('quanto', () => {
  const quanto = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
    enforcedRiskBook({ market: QUANTO_ETHUSD, referencePrice: 3_000, plannedStops: { long: 2_950 }, ...extra });

  it('sizes against the BTC-settled loss', () => {
    // (3,001.5 − 2,948.525 + 0.0005 × (3,001.5 + 2,948.525)) / 60,000 BTC per contract; 0.005 BTC max
    expect(decide(quanto({ btcPrice: 60_000 }), marketBuy(3_000, 1_000))).toMatchObject({
      kind: 'cap',
      availableSize: 5,
      maxLoss: 0.005,
    });
    const amount = decide(
      quanto({ btcPrice: 60_000, maxLoss: { kind: 'amount', value: 300 } }),
      marketBuy(3_000, 1_000),
    );
    expect(amount).toMatchObject({ kind: 'cap', availableSize: 5 });
  });

  it('refuses without a BTC price, in either max-loss kind, and reports no budget', () => {
    for (const maxLoss of [undefined, { kind: 'amount' as const, value: 300 }]) {
      expect(decide(quanto({ maxLoss }), marketBuy(3_000, 1_000))).toMatchObject({ kind: 'refuse', reason: 'noPrice' });
    }
    for (const btcPrice of [0, NaN]) {
      expect(decide(quanto({ btcPrice }), marketBuy(3_000, 1))).toMatchObject({ reason: 'noPrice' });
    }
    expect(readEnforcedRiskBudget(quanto(), LONG)).toBeNull();
    // reducing orders still pass
    expect(decide(quanto(), marketSell(3_000, 1, { reduceOnly: true }))).toEqual({ kind: 'allow', why: 'reducing' });
  });
});

describe('the solve and the stop-edit cap', () => {
  it('the max-loss stop price is the farthest tick that fits, never past the max loss', () => {
    // review B: rounding toward the market used to land one tick short, at 57,650.6
    const withStop = (price: number) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.035, 60_450)],
        orders: [stopOrder(LONG, price, 0, { id: 'stop' })],
      });
    const price = maxLossStopPrice(withStop(59_400), LONG, 'stop');
    expect(price).toBe(57_650.5);
    const lossAt = (at: number) => readEnforcedRiskBudget(withStop(at), LONG)?.committedLoss ?? NaN;
    expect(lossAt(57_650.5)).toBeLessThanOrEqual(100);
    expect(lossAt(57_650.4)).toBeGreaterThan(100);
  });

  it('CodeRabbit: the search starts at the first tick past an off-tick market price', () => {
    // short 1 @ 100, last 100.1, tick 1, no costs, $1.05: 101 loses $1 and fits; 101.1 is no tick
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
    const book = enforcedRiskBook({
      market,
      bufferBps: 0,
      maxLoss: { kind: 'amount', value: 1.05 },
      referencePrice: 100.1,
      positions: [openPosition(SHORT, 1, 100, market)],
      orders: [stopOrder(SHORT, 101, 0, { id: 'stop' })],
    });
    expect(maxLossStopPrice(book, SHORT, 'stop')).toBe(101);
    expect(editStop(book, SHORT, 'stop', 102, 'snap')).toEqual({ kind: 'snap', price: 101 });
    // the long mirror: long 1 @ 100, last 99.9, $1.05: 99 fits
    const long = enforcedRiskBook({
      market,
      bufferBps: 0,
      maxLoss: { kind: 'amount', value: 1.05 },
      referencePrice: 99.9,
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 99, 0, { id: 'stop' })],
    });
    expect(maxLossStopPrice(long, LONG, 'stop')).toBe(99);
  });

  it("a short's far bound is a tick, rounded toward the market", () => {
    // a reference off the tick: 100 times it is 6,000,012.34, which is no price the venue takes
    const book = enforcedRiskBook({
      adjustedBalance: 10_000_000,
      referencePrice: 60_000.1234,
      positions: [openPosition(SHORT, 0.001, 60_000)],
      orders: [stopOrder(SHORT, 60_500, 0, { id: 'stop' })],
    });
    expect(maxLossStopPrice(book, SHORT, 'stop')).toBeCloseTo(6_000_012.3, 6);
  });

  const feeless = (precision: number) => ({
    ...LINEAR_BTCUSDT,
    takerFee: 0,
    precision: { amount: precision, price: 0.1 },
  });

  it('searches above the average-cost seed when sized stops make the cost convex', () => {
    // long 1 @ 100, 2 sized at 99, full at 90, $5: 1 + x at 99 and x − 1 at 90 allows 1.3
    const market = feeless(0.1);
    const book = enforcedRiskBook({
      market,
      bufferBps: 0,
      maxLoss: { kind: 'amount', value: 5 },
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 99, 2), stopOrder(LONG, 90)],
    });
    expect(decide(book, marketBuy(100, 10))).toMatchObject({ kind: 'cap', availableSize: 1.3 });
    // with 0.5 lots the seed floors to none, yet 1.0 fits ($2) and 1.5 does not ($7)
    const coarse = { ...book, ctx: { ...book.ctx, market: feeless(0.5) }, lotStep: 0.5 };
    expect(decide(coarse, marketBuy(100, 10))).toMatchObject({ kind: 'cap', availableSize: 1 });
  });

  it('re-prices a resting probe with a bracket strictly beyond its limit', () => {
    // Master reported a >=1,000,000 probe with an invalid bracket equal to the limit (61,000).
    // The nearest valid bracket (60,999.9) instead admits 1999.9, funded by the locked profit.
    const market = feeless(0.001);
    const book = enforcedRiskBook({
      market,
      bufferBps: 0,
      referencePrice: 62_000,
      positions: [openPosition(LONG, 0.1, 60_000, market)],
      orders: [stopOrder(LONG, 61_000)],
    });
    const budget = readEnforcedRiskBudget(book, LONG, { price: 61_000, marketFilled: false });
    expect(budget?.availableSize).toBe(1999.9);
    expect(budget?.availableSizeIsLowerBound).not.toBe(true);
  });

  it('holds a fixed quote max loss at the proposed exit on an inverse stop edit', () => {
    const market = { ...INVERSE_BTCUSD, takerFee: 0 };
    const book = enforcedRiskBook({
      market,
      bufferBps: 0,
      maxLoss: { kind: 'amount', value: 1_000 },
      positions: [openPosition(SHORT, 60_000, 60_000, market)],
      orders: [stopOrder(SHORT, 60_100, 0, { id: 'stop' })],
    });
    // 61,010 loses $1,010; the old exit's BTC cap would have let it through
    expect(editStop(book, SHORT, 'stop', 61_010, 'refuse')).toMatchObject({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
    });
    expect(editStop(book, SHORT, 'stop', 60_900, 'refuse')).toEqual({ kind: 'allow' });
  });
});

describe('stop size edits (NX review)', () => {
  // long 0.1 @ 60,000: a partial stop of 0.05 at 59,800 and a full stop at 58,900, about $71 at risk of $100
  const ladder = (partial = 0.05, overrides: Partial<Parameters<typeof enforcedRiskBook>[0]> = {}) =>
    enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_800, partial, { id: 'partial' }), stopOrder(LONG, 58_900, 0, { id: 'full' })],
      ...overrides,
    });

  const resize = (
    fromNativeSize: number | 'whole',
    toNativeSize: number | 'whole',
    toPrice = 59_800,
    fromPrice = 59_800,
  ) => ({
    orderId: 'partial',
    fromPrice,
    toPrice,
    fromNativeSize,
    toNativeSize,
    reduceOnly: true,
  });

  const lossAt = (book: EnforcedRiskBook, side = LONG) => readEnforcedRiskBudget(book, side)?.committedLoss ?? NaN;

  /** The smallest lot multiple from `to` up to `from` whose book fits, by checking every one. */
  const bruteForce = (from: number, to: number, fitsAt: (size: number) => boolean) => {
    for (let k = Math.ceil(to / 0.001 - 1e-9); k <= Math.floor(from / 0.001 + 1e-9); k++) {
      const size = Math.round(k) / 1000;
      if (fitsAt(size)) return size;
    }
    return null;
  };

  it('review A N4: a stop moved past the market and made smaller says why it is refused', () => {
    for (const mode of ['snap', 'refuse'] as const) {
      expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.04, 60_500), mode)).toEqual({
        kind: 'refuse',
        reason: 'pastMarket',
        maxLossPrice: null,
        messageInfo: expect.any(Object),
        message:
          'Stop not made smaller: past the market it fires at once, and what it would leave unstopped cannot be measured. Keep its size there, or make it smaller on the loss side of the market.',
      });
    }
    // past the market at its size, or larger, it only closes the trade
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.05, 60_500), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.06, 60_500), 'refuse')).toEqual({ kind: 'allow' });
  });

  it('a smaller stop that keeps the max loss passes; one past it refuses programmatically and snaps in the UI', () => {
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.04), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.01), 'refuse')).toMatchObject({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
    });
    const snap = decideStopEdit(ladder(), LONG, resize(0.05, 0.01), 'snap');
    expect(snap).toMatchObject({ kind: 'snap', price: 59_800 });
    const nativeSize = snap.kind === 'snap' ? (snap.nativeSize ?? NaN) : NaN;
    expect(nativeSize).toBe(bruteForce(0.05, 0.01, (size) => lossAt(ladder(size)) <= 100 + 1e-9));
    expect(lossAt(ladder(nativeSize))).toBeLessThanOrEqual(100);
    expect(lossAt(ladder(nativeSize - 0.001))).toBeGreaterThan(100);
  });

  it('a stop made too small to cover the position leaves it unstopped, so it refuses', () => {
    const only = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_800, 0.1, { id: 'partial' })],
    });
    expect(decideStopEdit(only, LONG, resize(0.1, 0.05), 'refuse')).toMatchObject({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
    });
    // the snap can only be the old size, which is no snap at all
    expect(decideStopEdit(only, LONG, resize(0.1, 0.05), 'snap')).toMatchObject({ kind: 'snap', nativeSize: 0.1 });
    // a whole-position stop made sized is smaller too
    const whole = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_800, 0, { id: 'partial' })],
    });
    expect(decideStopEdit(whole, LONG, resize('whole', 0.05), 'refuse')).toMatchObject({ kind: 'refuse' });
    expect(decideStopEdit(whole, LONG, resize('whole', 0.05), 'snap')).toMatchObject({ kind: 'snap', nativeSize: 0.1 });
    // already partially stopped, a smaller stop refuses in either mode
    expect(
      decideStopEdit(
        ladder(0.05, { orders: [stopOrder(LONG, 59_800, 0.05, { id: 'partial' })] }),
        LONG,
        resize(0.05, 0.04),
        'snap',
      ),
    ).toMatchObject({
      kind: 'refuse',
      reason: 'overRisked',
    });
  });

  it('larger, or closer at the same size, always passes; unknown data refuses only what could add risk', () => {
    const unloaded = ladder(0.05, { positionsLoaded: false });
    expect(decideStopEdit(unloaded, LONG, resize(0.05, 0.08), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(unloaded, LONG, resize(0.05, 'whole'), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(unloaded, LONG, resize(0.05, 0.05, 59_900), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(unloaded, LONG, resize(0.05, 0.08, 59_900), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(unloaded, LONG, resize(0.05, 0.04), 'snap')).toMatchObject({
      kind: 'refuse',
      reason: 'unknownSize',
    });
    // a closer stop that is smaller is still modelled
    expect(decideStopEdit(unloaded, LONG, resize(0.05, 0.04, 59_900), 'refuse')).toMatchObject({ kind: 'refuse' });
    // a size that cannot be read is never taken as larger
    for (const [from, to] of [
      [NaN, 0.04],
      [0.05, NaN],
      [0.05, -1],
    ] as const) {
      expect(decideStopEdit(ladder(), LONG, resize(from, to), 'snap')).toMatchObject({
        kind: 'refuse',
        reason: 'unknownSize',
      });
    }
    expect(
      decideStopEdit(
        ladder(),
        LONG,
        { orderId: 'partial', fromPrice: 59_800, toPrice: 59_800, toNativeSize: 0.04 },
        'snap',
      ),
    ).toMatchObject({
      kind: 'refuse',
      reason: 'unknownSize',
    });
    // moved past the market and made smaller, it is modelled, not waved through
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.01, 60_100), 'snap')).toMatchObject({ kind: 'refuse' });
  });

  it('review A: a larger stop passes only when it is reduce-only or a close; otherwise it could open size', () => {
    const { reduceOnly: _, ...plain } = resize(0.05, 0.2, 59_900);
    for (const edit of [plain, { ...plain, reduceOnly: false }, { ...plain, toPrice: 60_100 }]) {
      for (const mode of ['snap', 'refuse'] as const) {
        expect(decideStopEdit(ladder(), LONG, edit, mode)).toMatchObject({ kind: 'refuse', reason: 'notReduceOnly' });
      }
    }
    // a whole-position stop is a close, and the same size or smaller is judged as before
    expect(decideStopEdit(ladder(), LONG, { ...plain, toNativeSize: 'whole' }, 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(ladder(), LONG, { ...plain, toNativeSize: 0.05 }, 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(ladder(), LONG, { ...plain, toNativeSize: 0.04 }, 'refuse')).toEqual({ kind: 'allow' });
  });

  it('farther and smaller together are judged on both; farther and larger snaps the price at the new size', () => {
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.03, 59_700), 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(ladder(), LONG, resize(0.05, 0.01, 59_700), 'refuse')).toMatchObject({ kind: 'refuse' });
    const snapped = decideStopEdit(ladder(), LONG, resize(0.05, 0.01, 59_700), 'snap');
    expect(snapped).toMatchObject({ kind: 'snap', price: 59_700 });
    const fitsAt = (size: number) => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [stopOrder(LONG, 59_700, size, { id: 'partial' }), stopOrder(LONG, 58_900, 0, { id: 'full' })],
      });
      return lossAt(book) <= 100 + 1e-9;
    };
    expect(snapped.kind === 'snap' && snapped.nativeSize).toBe(bruteForce(0.05, 0.01, fitsAt));
    // larger but much farther: the price snaps, priced at the new size
    const farther = decideStopEdit(ladder(), LONG, resize(0.05, 0.06, 58_000), 'snap');
    expect(farther).toMatchObject({ kind: 'snap' });
    expect(farther).not.toHaveProperty('nativeSize');
  });

  it('the short side mirrors it', () => {
    const short = (partial: number) =>
      enforcedRiskBook({
        positions: [openPosition(SHORT, 0.1, 60_000)],
        orders: [stopOrder(SHORT, 60_200, partial, { id: 'partial' }), stopOrder(SHORT, 61_100, 0, { id: 'full' })],
      });
    const edit = resize(0.05, 0.01, 60_200, 60_200);
    expect(decideStopEdit(short(0.05), SHORT, edit, 'refuse')).toMatchObject({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
    });
    const snap = decideStopEdit(short(0.05), SHORT, edit, 'snap');
    expect(snap.kind === 'snap' && snap.nativeSize).toBe(
      bruteForce(0.05, 0.01, (size) => lossAt(short(size), SHORT) <= 100 + 1e-9),
    );
  });

  it('never lets a smaller stop take committed loss past the max loss, and the UI snap matches brute force', () => {
    const RUNS = 1_500;
    const seen = { allow: 0, snap: 0, refuse: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(500_000 + run);
      const pick = (n: number) => Math.floor(random() * n);
      const side = random() < 0.5 ? LONG : SHORT;
      const isLong = side === LONG;
      const away = (distance: number) => (isLong ? 60_000 - distance : 60_000 + distance);
      const size = (20 + pick(100)) * 0.001;
      const fromSize = (1 + pick(Math.round(size / 0.001))) * 0.001;
      const toSize = pick(Math.round(fromSize / 0.001)) * 0.001;
      const stopAt = away(50 + pick(900));
      const toPrice = random() < 0.3 ? away(Math.abs(60_000 - stopAt) + pick(300)) : stopAt;
      const fullAt = random() < 0.85 ? away(Math.abs(60_000 - stopAt) + 100 + pick(1_500)) : null;
      const entry = random() < 0.3 ? [limitEntry(side, away(pick(400)), (1 + pick(30)) * 0.001)] : [];
      const book = (stopSize: number, price: number) =>
        enforcedRiskBook({
          positions: [openPosition(side, size, 60_000)],
          orders: [
            // the fixture reads a stop of size 0 as a whole-position stop: resized to nothing, it is gone
            ...(stopSize > 0 ? [stopOrder(side, price, stopSize, { id: 'partial' })] : []),
            ...(fullAt === null ? [] : [stopOrder(side, fullAt, 0, { id: 'full' })]),
            ...entry,
          ],
        });
      const before = lossAt(book(fromSize, stopAt), side);
      const bound = Math.max(100, Number.isFinite(before) ? before : -Infinity) + 1e-9;
      const fitsAt = (stopSize: number) => lossAt(book(stopSize, toPrice), side) <= bound;
      const edit = resize(fromSize, toSize, toPrice, stopAt);
      for (const mode of ['refuse', 'snap'] as const) {
        const decision = decideStopEdit(book(fromSize, stopAt), side, edit, mode);
        seen[decision.kind]++;
        const context = () =>
          JSON.stringify({ run, side, size, fromSize, toSize, stopAt, toPrice, fullAt, entry, decision });
        if (decision.kind === 'allow' && !fitsAt(toSize)) throw new Error(`allowed past the max loss: ${context()}`);
        if (decision.kind === 'snap') {
          if (mode === 'refuse' || decision.nativeSize !== bruteForce(fromSize, toSize, fitsAt)) {
            throw new Error(`snap differs from brute force ${bruteForce(fromSize, toSize, fitsAt)}: ${context()}`);
          }
        }
        if (decision.kind === 'refuse' && fitsAt(toSize)) throw new Error(`refused a size that fits: ${context()}`);
      }
    }
    expect(seen.allow).toBeGreaterThan(RUNS / 5);
    expect(seen.snap).toBeGreaterThan(RUNS / 20);
    expect(seen.refuse).toBeGreaterThan(RUNS / 5);
  }, 120_000);
});
