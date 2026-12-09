import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  classifyExposure,
  decideEnforcedRisk,
  decideStopEdit,
  enforceOpeningRisk,
  isWorkingOpeningOrder,
  maxLossStopPrice,
  readEnforcedRiskBudget,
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
  absorbFills,
  acknowledgeSend,
  amendSendId,
  applyVenueRead,
  clearReservation,
  NO_RESERVATIONS,
  recordFill,
  releaseNotSent,
  reserveAmend,
  reserveSend,
  withReservations,
  type EnforcedRiskReservations,
  type NewReservation,
  type ReservationVenueRead,
} from './enforcedRiskReservations';

/**
 * The shared enforced-risk suite (TEAL-452). Mobile runs this same file against its synced
 * copy, so a host that drifts from the policy fails here first. Each worked example of the
 * design (§4.6) is one test; numbers are the design's, at its stated precision.
 */

const LONG = PositionSide.Long;
const SHORT = PositionSide.Short;

const decide = (...args: Parameters<typeof decideEnforcedRisk>) => decideEnforcedRisk(...args);

/** A stop edit from the price `book` holds for the stop: the fixtures hold the pre-edit price. */
const editStop = (
  book: EnforcedRiskBook,
  side: PositionSide,
  orderId: string,
  toPrice: number,
  mode: 'snap' | 'refuse',
) =>
  decideStopEdit(
    book,
    side,
    { orderId, fromPrice: book.orders.find((o) => o.id === orderId)?.price ?? NaN, toPrice },
    mode,
  );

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

  it('B: coin-margined inverse sizes 15,817 contracts from the native size, not the mark-driven base size', () => {
    const decision = decide(workedExamples.inverseFirstEntry(), marketBuy(60_000, 1_000_000));
    expect(decision).toMatchObject({ kind: 'cap', availableSize: 15_817, maxLoss: 0.005 });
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
    // the design rounds 16,093.9 to 16,094; a cap floors to the lot
    expect(decision.availableSize).toBe(16_093);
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
    expect(decide(workedExamples.sizedLadder(), marketBuy(60_000, 0.001, { attachedStop: 59_500 })).kind).toBe('fits');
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
      orders: [limitEntry(LONG, 59_800, 0.05)],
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
    const exposure = classifyExposure(flip, book.positions, LINEAR_BTCUSDT);
    expect(exposure).toMatchObject({ reducingSize: 0.05, openingSide: SHORT, unknown: false });
    expect(exposure.openingSize).toBeCloseTo(0.1, 12);
    expect(decide(book, flip)).toMatchObject({ kind: 'refuse', reason: 'noStop', reducingSize: 0.05 });
    expect(enforceOpeningRisk(book, flip, 'cap')).toMatchObject({ send: true, nativeSize: 0.05, capped: true });
    expect(enforceOpeningRisk(book, flip, 'refuse')).toEqual({
      send: false,
      decision: expect.objectContaining({ kind: 'refuse', reason: 'noStop', reducingSize: 0.05 }),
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
    // moving the stop closer is allowed even while still over; farther is refused
    expect(editStop(book, LONG, 'stop', 59_200, 'snap')).toEqual({ kind: 'allow' });
    expect(editStop(book, LONG, 'stop', 58_800, 'snap')).toEqual({
      kind: 'refuse',
      reason: 'overRisked',
      maxLossPrice: null,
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
      message:
        'Stop not moved farther. That stop is not a working stop loss on this trade, so its risk cannot be measured. Moving it closer still works.',
    });
    expect(
      decideStopEdit(half, LONG, { orderId: 'stop-unknown', fromPrice: 59_000, toPrice: 59_500 }, 'refuse'),
    ).toEqual({ kind: 'allow' });
    expect(editStop(half, LONG, 'half', 59_200, 'refuse')).toEqual({ kind: 'allow' });
    const snapped = editStop(half, LONG, 'half', 58_000, 'snap');
    expect(snapped.kind).toBe('snap');
    // 6,000 − 0.09995 S′ = 100 with S′ = 0.9995 S  →  S ≈ 59,059.0, rounded toward the market
    expect(snapped).toEqual({ kind: 'snap', price: 59_059.1 });
  });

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
    });
    const budget = readEnforcedRiskBudget(book, LONG);
    expect(budget?.restingEntriesRisk).toBeGreaterThan(0);
    expect(budget?.entriesBeyondLastStop).toBe(0);
  });
});

describe('resting entries past the last stop', () => {
  const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
  // long 1 @ 100 stopped at 95, with a resting buy for 1 at 90
  const book = (orders: Parameters<typeof enforcedRiskBook>[0]['orders'] = []) =>
    enforcedRiskBook({
      market,
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100, market)],
      orders: [stopOrder(LONG, 95), limitEntry(LONG, 90, 1), ...orders],
    });

  it('a long stopped at 95 with a resting buy at 90 refuses an opening: the buy fills with no stop left', () => {
    expect(decide(book(), marketBuy(100, 0.1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
    expect(enforceOpeningRisk(book(), marketBuy(100, 0.1), 'cap')).toMatchObject({
      send: false,
      message: 'Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it.',
    });
    const budget = readEnforcedRiskBudget(book(), LONG);
    expect(budget).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1, overBy: 0 });
    // reducing still passes
    expect(decide(book(), marketSell(100, 1, { reduceOnly: true }))).toEqual({ kind: 'allow', why: 'reducing' });
  });

  it('a stop beyond it sized to cover it bounds the trade; a partial or laddered cover counts, a short one does not', () => {
    const covered = book([stopOrder(LONG, 85, 1)]);
    expect(decide(covered, marketBuy(100, 0.1)).kind).toBe('fits');
    // 1 × (100 − 94.9525) + 1 × (90 − 84.9575) plus fees, under $11
    expect(readEnforcedRiskBudget(covered, LONG)?.committedLoss).toBeLessThan(11);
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
    expect(decide(covered, limitBuy(90, 2))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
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

/** mulberry32: a small seeded generator, so a failing run is reproducible by its number. */
const seededRandom = (seed: number) => () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

describe('reservations: every admitted opening send (§4.4)', () => {
  const ACCOUNT = 'main';
  const SYMBOL = 'BTCUSDT';
  const send = (sendId: string, nativeSize: number, extra: Partial<NewReservation> = {}): NewReservation => ({
    sendId,
    orderIds: [sendId],
    account: ACCOUNT,
    symbol: SYMBOL,
    side: OrderSide.Buy,
    price: 60_000,
    nativeSize,
    marketFilled: true,
    ...extra,
  });
  const reserveAll = (...sends: NewReservation[]) => sends.reduce(reserveSend, NO_RESERVATIONS);
  const held = (state: EnforcedRiskReservations) => state.sends.map((r) => r.sendId);
  const counted = (state: EnforcedRiskReservations, book = enforcedRiskBook()) =>
    (withReservations(book, state, ACCOUNT, SYMBOL).extraEntries ?? []).reduce(
      (total, entry) => total + entry.nativeSize,
      0,
    );
  const fill = (orderId: string, nativeSize: number, heardAt = 0, price = 60_000) => ({
    account: ACCOUNT,
    symbol: SYMBOL,
    leg: 'net' as const,
    side: OrderSide.Buy,
    nativeSize,
    price,
    orderId,
    heardAt,
  });
  const read = (issuedAt: number, net: number, orders: ReservationVenueRead['orders'] = []) => ({
    issuedAt,
    orders,
    positions: { net },
  });

  it('a second send reads the first one admitted, before anything shows', () => {
    const state = reserveAll(send('c1', 0.04));
    const book = withReservations(workedExamples.linearFirstEntry(), state, ACCOUNT, SYMBOL);
    expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'cap', availableSize: 0.049 });
    expect(() => reserveSend(state, send('c1', 0.01))).toThrow('already reserved');
  });

  it('its own live row deduplicates: the row and the reservation count once, never both', () => {
    const state = reserveAll(send('c1', 0.04, { marketFilled: false, price: 59_500 }));
    const row = (remaining: number, status = OrderStatus.Open) =>
      limitEntry(LONG, 59_500, 0.04, { id: 'v1', clientOrderId: 'c1', remaining, status });
    expect(counted(state, enforcedRiskBook({ orders: [row(0.04)] }))).toBe(0);
    // this app's Creating placeholder is counted by the walk, so it deduplicates too
    expect(counted(state, enforcedRiskBook({ orders: [row(0.04, OrderStatus.Creating)] }))).toBe(0);
    // the row shrank by a fill the position may not hold yet: the reservation counts that part again
    expect(counted(state, enforcedRiskBook({ orders: [row(0.01)] }))).toBeCloseTo(0.03, 12);
    // the row left (filled, cancelled, or a ghost retired): nothing is released by it
    expect(counted(state, enforcedRiskBook({ orders: [row(0.04, OrderStatus.Closed)] }))).toBe(0.04);
    expect(counted(state)).toBe(0.04);
    // another order's row, or a reduce-only one, deduplicates nothing
    expect(counted(state, enforcedRiskBook({ orders: [{ ...row(0.04), clientOrderId: 'other' }] }))).toBe(0.04);
    expect(counted(state, enforcedRiskBook({ orders: [{ ...row(0.04), reduceOnly: true }] }))).toBe(0.04);
  });

  it('a chase or TWAP row deduplicates by its algo id', () => {
    const state = reserveAll(send('algo-1', 0.04));
    const book = enforcedRiskBook({
      extraEntries: [{ id: 'algo-1', side: OrderSide.Buy, price: 60_000, nativeSize: 0.025, marketFilled: true }],
    });
    // the book's own 0.025 plus the 0.015 the running chase no longer shows
    expect(counted(state, book)).toBeCloseTo(0.04, 12);
  });

  it('rule 1: a throw before the send or a definitive refusal releases it', () => {
    const state = reserveAll(send('c1', 0.04), send('c2', 0.02));
    expect(held(releaseNotSent(state, 'c1'))).toEqual(['c2']);
    expect(releaseNotSent(state, 'nope')).toBe(state);
  });

  it('rule 3: its own fills release it once the position holds them, at their fill price until then', () => {
    let state = reserveAll(send('c1', 0.04));
    state = recordFill(state, fill('c1', 0.03, 1, 60_010), 0.089);
    const entries = withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries;
    expect(entries).toEqual([
      { side: OrderSide.Buy, price: 60_010, nativeSize: 0.03, marketFilled: true },
      { side: OrderSide.Buy, price: 60_000, nativeSize: expect.closeTo(0.01, 12), marketFilled: true },
    ]);
    // the position moved more than the 0.01 still unfilled could explain: the heard 0.03 has landed
    const partly = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.119 });
    expect(partly.sends[0].absorbedNative).toBeCloseTo(0.03, 12);
    expect(counted(partly)).toBeCloseTo(0.01, 12);
    // a move the unheard rest alone could explain absorbs nothing
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.099 })).toBe(state);
    state = recordFill(state, fill('c1', 0.01, 2), 0.089);
    expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.089 }))).toEqual(['c1']);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.129 })).toEqual(NO_RESERVATIONS);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: null })).toBe(state);
  });

  it('NX review: a fill another send may have made unheard never releases the wrong send', () => {
    // c1 and c2 overlap; c2 fills, the position shows it, but its fill event has not arrived. c1's fill is
    // heard. Position growth "matches" c1, yet c1's fill is not in the position: releasing c1 would leave
    // its fill counted nowhere.
    let state = reserveAll(send('c1', 1), send('c2', 1, { price: 59_000, marketFilled: false }));
    state = recordFill(state, fill('c1', 1, 1), 0);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 })).toBe(state);
    expect(counted(state)).toBe(2);
    // once c2's fill is heard too, both are explained and the position holding both releases both
    state = recordFill(state, fill('c2', 1, 2, 59_000), 1);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 })).toBe(state);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 2 })).toEqual(NO_RESERVATIONS);
  });

  it('rule 3: a move larger than every unheard fill could make proves the heard fill landed', () => {
    // c2 rests for 0.5 and may have filled unheard; c1's heard 1 is the only way the position moved by 1
    let state = reserveAll(send('c1', 1), send('c2', 0.5, { price: 59_000, marketFilled: false }));
    state = recordFill(state, fill('c1', 1, 1), 0);
    expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 }))).toEqual(['c2']);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.5 })).toBe(state);
  });

  it('rule 3: an equal fill of either send is never credited to one of them by guess', () => {
    let state = reserveAll(send('c1', 1), send('c2', 1));
    state = recordFill(state, fill('c1', 1, 1), 0);
    state = recordFill(state, fill('c2', 1, 2), 0);
    // one of the two landed, and either could be it
    const after = absorbFills(state, ACCOUNT, SYMBOL, { net: 1 });
    expect(after).toBe(state);
    expect(counted(after)).toBe(2);
  });

  it('rule 3: a reduce-only fill on the trade is journaled, so a net move is never misread', () => {
    let state = reserveAll(send('c1', 1));
    state = recordFill(state, fill('c1', 1, 1), 5);
    state = recordFill(state, { ...fill('tp', 1, 2), side: OrderSide.Sell }, 5);
    // net 5: neither landed, or both did
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 5 })).toBe(state);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 6 })).toEqual(NO_RESERVATIONS);
    // an unreadable fill size stops absorption until a venue read resyncs the journal
    const blind = recordFill(reserveAll(send('c1', 1)), fill('c1', NaN, 1), 5);
    expect(absorbFills(blind, ACCOUNT, SYMBOL, { net: 6 })).toBe(blind);
  });

  it('rule 4: never on a timer; a venue read issued after readAfter that shows it gone releases it', () => {
    const sent = reserveAll(send('c1', 0.04));
    // in flight: no read can release it
    expect(applyVenueRead(sent, ACCOUNT, SYMBOL, read(1_000_000, 0))).toEqual(sent);
    const acked = acknowledgeSend(sent, 'c1', { orderIds: ['v1'], readAfter: 100 });
    expect(acked.sends[0]).toMatchObject({ orderIds: ['c1', 'v1'], readAfter: 100 });
    // a read issued before readAfter proves nothing, however late it lands
    expect(applyVenueRead(acked, ACCOUNT, SYMBOL, read(99, 0))).toEqual(acked);
    // a fresh read showing it open holds it, by either id
    const open = { id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy };
    expect(held(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0, [open])))).toEqual(['c1']);
    expect(
      held(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0, [{ ...open, id: 'x', clientOrderId: 'c1' }]))),
    ).toEqual(['c1']);
    // absent, or terminal: released
    expect(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0))).toEqual(NO_RESERVATIONS);
    expect(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0.04, [{ ...open, status: OrderStatus.Closed }]))).toEqual(
      NO_RESERVATIONS,
    );
  });

  it('rule 4: a send with no id needs no opening order open on its side at all', () => {
    const state = acknowledgeSend(reserveAll(send('s1', 0.04, { orderIds: [] })), 's1', { readAfter: 10 });
    const order = (side: OrderSide, reduceOnly = false) => ({ id: 'z', status: OrderStatus.Open, side, reduceOnly });
    expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [order(OrderSide.Buy)])))).toEqual(['s1']);
    expect(
      applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [order(OrderSide.Sell), order(OrderSide.Buy, true)])),
    ).toEqual(NO_RESERVATIONS);
  });

  it('rule 4: fills heard before the read are in its positions, so the read absorbs them', () => {
    let state = acknowledgeSend(reserveAll(send('c1', 1, { marketFilled: false })), 'c1', { readAfter: 10 });
    state = recordFill(state, fill('c1', 0.25, 5), 3);
    state = recordFill(state, fill('c1', 0.25, 20), 3);
    const open = { id: 'c1', status: OrderStatus.Open, side: OrderSide.Buy };
    const resynced = applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 3.25, [open]));
    expect(resynced.sends[0].absorbedNative).toBe(0.25);
    expect(resynced.journals[0]).toMatchObject({ baseline: 3.25, fills: [{ heardAt: 20 }] });
  });

  it('rule 5: Clear releases it; a cleared send that may have filled unheard stops absorption until a read', () => {
    let state = reserveAll(send('c1', 1), send('c2', 1));
    state = recordFill(state, fill('c2', 1, 1), 0);
    const cleared = clearReservation(state, 'c1', 3);
    expect(held(cleared)).toEqual(['c2']);
    // c1 might have filled and landed unheard: the position's move cannot be read as c2's
    expect(absorbFills(cleared, ACCOUNT, SYMBOL, { net: 1 })).toBe(cleared);
    const acked = acknowledgeSend(cleared, 'c2', { readAfter: 5 });
    const open = { id: 'c2', status: OrderStatus.Open, side: OrderSide.Buy };
    const resynced = applyVenueRead(acked, ACCOUNT, SYMBOL, read(5, 2, [open]));
    expect(resynced).toEqual(NO_RESERVATIONS);
    expect(clearReservation(state, 'nope', 3)).toBe(state);
  });

  it('a risk-adding amend holds the new worst case and replaces its row until the venue shows it', () => {
    const resting = limitEntry(LONG, 59_500, 0.02, { id: 'v1', clientOrderId: 'c1' });
    const book = enforcedRiskBook({ orders: [resting], plannedStops: { long: 59_000 } });
    const amend = {
      orderId: 'v1',
      account: ACCOUNT,
      symbol: SYMBOL,
      side: OrderSide.Buy,
      price: 59_800,
      marketFilled: false,
      nativeRemaining: 0.05,
    };
    // an order no send of this tab holds: the amend creates its reservation
    const fresh = reserveAmend(NO_RESERVATIONS, amend);
    expect(amendSendId(fresh, 'v1')).toBe('amend:v1');
    const before = withReservations(book, fresh, ACCOUNT, SYMBOL);
    expect(before.orders).toEqual([]);
    expect(before.extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_800, nativeSize: 0.05, marketFilled: false },
    ]);
    // the venue shows the new terms: the row counts and the reservation only deduplicates
    const shown = enforcedRiskBook({ orders: [{ ...resting, price: 59_800, remaining: 0.05 }] });
    expect(withReservations(shown, fresh, ACCOUNT, SYMBOL).extraEntries).toEqual([]);
    // refused: nothing reached the venue
    expect(releaseNotSent(fresh, 'amend:v1')).toEqual(NO_RESERVATIONS);

    // an order its send still holds: the amend raises that reservation, and a refusal reverts it
    let held1 = reserveAll(send('c1', 0.02, { price: 59_500, marketFilled: false }));
    held1 = acknowledgeSend(held1, 'c1', { orderIds: ['v1'], readAfter: 1 });
    held1 = recordFill(held1, fill('v1', 0.005, 2, 59_500), 0);
    const raised = reserveAmend(held1, amend);
    expect(amendSendId(raised, 'v1')).toBe('c1');
    expect(raised.sends[0]).toMatchObject({ nativeSize: 0.055, price: 59_800, amended: true });
    expect(releaseNotSent(raised, 'c1')).toEqual(held1);
    // answered: no read can release it until one issued after the amend's own readAfter
    const answered = acknowledgeSend(raised, 'c1', { readAfter: 50 });
    expect(answered.sends[0]).not.toHaveProperty('pendingAmend');
    expect(applyVenueRead(answered, ACCOUNT, SYMBOL, read(49, 0.005)).sends.map((r) => r.sendId)).toEqual(['c1']);
  });

  it('a conditional send keeps its trigger, so the walk activates it there like a live one', () => {
    const state = reserveAll(send('c1', 0.2, { price: 58_000, trigger: 58_000 }));
    expect(withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries).toEqual([
      { side: OrderSide.Buy, price: 58_000, nativeSize: 0.2, marketFilled: true, trigger: 58_000 },
    ]);
    const book = withReservations(
      enforcedRiskBook({ plannedStops: { long: 59_000 }, orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' })] }),
      state,
      ACCOUNT,
      SYMBOL,
    );
    expect(decide(book, marketBuy(60_000, 0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
  });

  it('never undercounts concurrent opening sends, over random fills, cancels, reads and evidence order', () => {
    // A venue simulator: 2-5 overlapping opening sends, each placed, refused or silently lost; placed ones
    // fill in random chunks and may be cancelled; a reduce-only close sometimes trims the position. The page
    // hears fills in any order (some never), the store position lands any later prefix of the executions,
    // rows appear, go stale or vanish, venue reads are issued at random times (before an ack included) and
    // land later, and the trader truthfully clears finished sends. After every step the book the gate reads
    // must cover what the venue may still put on the trade, in size and in committed loss.
    const RUNS = 20_000;
    const LOT = 0.001;
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    const stats = {
      steps: 0,
      lossChecks: 0,
      absorbed: 0,
      absorbedBesideHeld: 0,
      read: 0,
      notSent: 0,
      cleared: 0,
      maxSends: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + 1);
      const pick = (n: number) => Math.floor(random() * n);
      const count = 2 + pick(4);
      stats.maxSends = Math.max(stats.maxSends, count);
      type Send = {
        id: string;
        vid: string;
        size: number;
        price: number;
        market: boolean;
        clientId: boolean;
        admitted: boolean;
        venue: 'pending' | 'placed' | 'refused' | 'lost';
        acked: boolean;
        filled: number;
        cancelled: boolean;
        row: { remaining: number; status: OrderStatus } | null;
      };
      const sends: Send[] = Array.from({ length: count }, (_, i) => {
        const market = random() < 0.5;
        return {
          id: `c${i}`,
          vid: `v${i}`,
          size: (1 + pick(4)) * LOT,
          price: market ? 60_000 : 59_900 + pick(99),
          market,
          clientId: random() < 0.8,
          admitted: false,
          venue: 'pending',
          acked: false,
          filled: 0,
          cancelled: false,
          row: null,
        };
      });
      type Execution = { send: number; signed: number; price: number; lost: boolean; heard: boolean };
      const start = pick(4) * LOT;
      const executions: Execution[] = [];
      let landed = 0;
      let clock = 0;
      let state = NO_RESERVATIONS;
      type Snapshot = { issuedAt: number; orders: ReservationVenueRead['orders']; executed: number };
      const reads: Snapshot[] = [];
      // size and cost after the first `n` executions; a reduce leaves the average entry where it was
      const positionAfter = (n: number) => {
        let size = start;
        let cost = start * 60_000;
        for (const e of executions.slice(0, n)) {
          if (e.signed < 0) cost -= (cost / size) * -e.signed;
          else cost += e.signed * e.price;
          size += e.signed;
        }
        return { size, entry: size > 1e-12 ? cost / size : 60_000 };
      };
      const isOpen = (s: Send) => s.venue === 'placed' && !s.cancelled && s.filled < s.size - 1e-12;
      const venueRemaining = (s: Send) =>
        !s.admitted ? 0 : s.venue === 'pending' ? s.size : isOpen(s) ? s.size - s.filled : 0;
      const rows = () =>
        sends.flatMap((s) =>
          s.row
            ? [
                limitEntry(LONG, s.price, s.size, {
                  id: s.row.status === OrderStatus.Creating ? `ghost-${s.id}` : s.vid,
                  clientOrderId: s.clientId ? s.id : undefined,
                  remaining: s.row.remaining,
                  status: s.row.status,
                  type: s.market ? OrderType.Market : OrderType.Limit,
                }),
              ]
            : [],
        );
      const check = (after: string) => {
        stats.steps++;
        const store = positionAfter(landed);
        const venue = positionAfter(executions.length);
        const book = withReservations(
          enforcedRiskBook({
            positions: store.size > 1e-12 ? [openPosition(LONG, store.size, store.entry)] : [],
            orders: [STOP, ...rows()],
          }),
          state,
          ACCOUNT,
          SYMBOL,
        );
        const working =
          book.orders
            .filter((o) => isWorkingOpeningOrder(o, OrderSide.Buy))
            .reduce((t, o) => t + book.nativeRemaining(o), 0) +
          (book.extraEntries ?? []).reduce((t, e) => t + e.nativeSize, 0);
        const truth = sends.reduce((t, s) => t + venueRemaining(s), 0);
        const fail = (what: string) =>
          new Error(`run ${run}, after ${after}: ${what}: ${JSON.stringify({ sends, executions, landed, state })}`);
        if (store.size + working < venue.size + truth - 1e-9) {
          throw fail(`counts ${store.size + working}, the venue may reach ${venue.size + truth}`);
        }
        if (random() < 0.25) {
          stats.lossChecks++;
          const trueBook = enforcedRiskBook({
            positions: venue.size > 1e-12 ? [openPosition(LONG, venue.size, venue.entry)] : [],
            orders: [STOP],
            extraEntries: sends
              .filter((s) => venueRemaining(s) > 1e-12)
              .map((s) => ({
                side: OrderSide.Buy,
                price: s.price,
                nativeSize: venueRemaining(s),
                marketFilled: s.market,
              })),
          });
          const countedLoss = readEnforcedRiskBudget(book, LONG)?.committedLoss;
          const trueLoss = readEnforcedRiskBudget(trueBook, LONG)?.committedLoss;
          // float noise only: one lot here is about $1 of loss
          if (countedLoss === undefined || trueLoss === undefined || countedLoss < trueLoss * (1 - 1e-6)) {
            throw fail(`committed loss ${countedLoss}, true ${trueLoss}`);
          }
        }
      };
      const tally = (before: EnforcedRiskReservations, key: 'absorbed' | 'read' | 'notSent' | 'cleared') => {
        stats[key] += Math.max(0, before.sends.length - state.sends.length);
      };
      const land = (to: number) => {
        landed = Math.max(landed, to);
        const before = state;
        state = absorbFills(state, ACCOUNT, SYMBOL, { net: positionAfter(landed).size });
        // a fill released its send while another send stayed held
        if (state.sends.length > 0 && state.sends.length < before.sends.length) stats.absorbedBesideHeld++;
        tally(before, 'absorbed');
      };
      const hear = (e: Execution) => {
        e.heard = true;
        const s = sends[e.send];
        state = recordFill(
          state,
          {
            account: ACCOUNT,
            symbol: SYMBOL,
            leg: 'net',
            side: e.signed > 0 ? OrderSide.Buy : OrderSide.Sell,
            nativeSize: Math.abs(e.signed),
            price: e.price,
            orderId: s ? s.vid : 'tp',
            clientOrderId: s?.clientId ? s.id : undefined,
            heardAt: clock,
          },
          positionAfter(landed).size,
        );
      };
      const actions: (() => boolean)[] = [
        // admit: written in the same step as the check that admitted it
        () => {
          const s = sends.find((o) => !o.admitted);
          if (!s) return false;
          s.admitted = true;
          state = reserveSend(state, {
            sendId: s.id,
            orderIds: s.clientId ? [s.id] : [],
            account: ACCOUNT,
            symbol: SYMBOL,
            side: OrderSide.Buy,
            price: s.price,
            nativeSize: s.size,
            marketFilled: s.market,
          });
          if (s.clientId && random() < 0.5) s.row = { remaining: s.size, status: OrderStatus.Creating };
          return true;
        },
        // the venue decides
        () => {
          const ready = sends.filter((o) => o.admitted && o.venue === 'pending');
          if (ready.length === 0) return false;
          const r = random();
          const i = sends.indexOf(ready[pick(ready.length)]);
          const s = sends[i];
          s.venue = r < 0.75 ? 'placed' : r < 0.85 ? 'refused' : 'lost';
          // a market send fills at once, in one or two executions
          if (s.venue === 'placed' && s.market) {
            const first = s.size > LOT && random() < 0.5 ? LOT : s.size;
            for (const size of first < s.size ? [first, s.size - first] : [first]) {
              s.filled += size;
              executions.push({ send: i, signed: size, price: 60_000 - pick(5), lost: random() < 0.05, heard: false });
            }
          }
          return true;
        },
        // the answer, or a timeout; nothing still in flight can land after readAfter
        () => {
          const ready = sends.filter(
            (o) => o.admitted && !o.acked && o.venue !== 'pending' && state.sends.some((r) => r.sendId === o.id),
          );
          if (ready.length === 0) return false;
          const s = ready[pick(ready.length)];
          s.acked = true;
          const before = state;
          if (s.venue === 'refused' && random() < 0.6) {
            state = releaseNotSent(state, s.id);
            tally(before, 'notSent');
          } else {
            const orderIds = s.venue === 'placed' && random() < 0.85 ? [s.vid] : [];
            state = acknowledgeSend(state, s.id, { orderIds, readAfter: clock + 1 + pick(3) });
          }
          return true;
        },
        // a fill, its event maybe lost
        () => {
          const open = sends.map((o, i) => [o, i] as const).filter(([o]) => isOpen(o));
          if (open.length === 0) return false;
          const [s, i] = open[pick(open.length)];
          const lots = Math.round((s.size - s.filled) / LOT);
          const size = (1 + pick(lots)) * LOT;
          s.filled += size;
          executions.push({
            send: i,
            signed: size,
            price: s.market ? 60_000 - pick(5) : s.price,
            lost: random() < 0.05,
            heard: false,
          });
          return true;
        },
        () => {
          const open = sends.filter(isOpen);
          if (open.length === 0) return false;
          open[pick(open.length)].cancelled = true;
          return true;
        },
        // a reduce-only close: its event reaches the page before any frame that holds it
        () => {
          if (positionAfter(executions.length).size < 2 * LOT || random() < 0.7) return false;
          const e: Execution = { send: -1, signed: -LOT, price: 60_000, lost: false, heard: false };
          executions.push(e);
          hear(e);
          return true;
        },
        // the store position lands a later prefix of the executions
        () => {
          if (landed >= executions.length) return false;
          land(landed + 1 + pick(executions.length - landed));
          return true;
        },
        // a fill event arrives, in any order
        () => {
          const waiting = executions.filter((e) => !e.heard && !e.lost);
          if (waiting.length === 0) return false;
          hear(waiting[pick(waiting.length)]);
          return true;
        },
        // a row appears, goes stale, or vanishes (a retired ghost, a TTL)
        () => {
          const s = sends[pick(count)];
          if (!s.admitted) return false;
          if (random() < 0.3) s.row = null;
          else if (isOpen(s)) s.row = { remaining: s.size - s.filled, status: OrderStatus.Open };
          else if (s.venue !== 'pending') s.row = null;
          return true;
        },
        // a venue read is issued now, and lands later
        () => {
          reads.push({
            issuedAt: clock,
            orders: sends.filter(isOpen).map((o) => ({
              id: o.vid,
              ...(o.clientId ? { clientOrderId: o.id } : {}),
              status: OrderStatus.Open,
              side: OrderSide.Buy,
            })),
            executed: executions.length,
          });
          return true;
        },
        () => {
          if (reads.length === 0) return false;
          const [snapshot] = reads.splice(pick(reads.length), 1);
          landed = Math.max(landed, snapshot.executed);
          const before = state;
          state = applyVenueRead(state, ACCOUNT, SYMBOL, {
            issuedAt: snapshot.issuedAt,
            orders: snapshot.orders,
            positions: { net: positionAfter(snapshot.executed).size },
          });
          tally(before, 'read');
          return true;
        },
        // a truthful Clear: the venue has finished it and the store position holds all its fills
        () => {
          const done = sends.filter(
            (o, i) =>
              state.sends.some((r) => r.sendId === o.id) &&
              o.venue !== 'pending' &&
              !isOpen(o) &&
              executions.every((e, at) => e.send !== i || at < landed),
          );
          if (done.length === 0 || random() < 0.8) return false;
          const before = state;
          state = clearReservation(state, done[pick(done.length)].id, clock);
          tally(before, 'cleared');
          return true;
        },
      ];
      // fills, their events and position frames come often; venue reads are rarer
      const weights = [2, 2, 2, 3, 1, 1, 3, 3, 1, 0.4, 0.4, 1];
      const total = weights.reduce((t, w) => t + w, 0);
      for (let step = 0; step < 60; step++) {
        clock++;
        let roll = random() * total;
        const action = weights.findIndex((w) => (roll -= w) < 0);
        if (actions[action]()) check(`action ${action} at step ${step}`);
      }
      // drain: every send is decided and finished at the venue, every surviving event is heard and
      // landed, and a read issued after every readAfter lands
      for (const s of sends) {
        if (!s.admitted) actions[0]();
        if (s.venue === 'pending') s.venue = 'lost';
        s.cancelled = true;
      }
      for (const s of sends)
        if (!s.acked && state.sends.some((r) => r.sendId === s.id)) {
          s.acked = true;
          state = acknowledgeSend(state, s.id, { readAfter: clock });
        }
      clock += 10;
      for (const e of executions) if (!e.heard && !e.lost) hear(e);
      land(executions.length);
      check('drain');
      clock++;
      const before = state;
      state = applyVenueRead(state, ACCOUNT, SYMBOL, {
        issuedAt: clock,
        orders: [],
        positions: { net: positionAfter(executions.length).size },
      });
      tally(before, 'read');
      check('final read');
      expect(state).toEqual(NO_RESERVATIONS);
    }
    expect(stats.maxSends).toBe(5);
    expect(stats.steps).toBeGreaterThan(RUNS * 15);
    expect(stats.lossChecks).toBeGreaterThan(RUNS * 4);
    // every release path is exercised, and fills release sends while others are still held
    expect(stats.absorbed).toBeGreaterThan(RUNS / 8);
    expect(stats.absorbedBesideHeld).toBeGreaterThan(RUNS / 20);
    expect(stats.read).toBeGreaterThan(RUNS * 2);
    expect(stats.notSent).toBeGreaterThan(RUNS / 10);
    expect(stats.cleared).toBeGreaterThan(RUNS / 5);
    // about ten times slower on a CI runner than on a laptop; vitest's 5 s default would fail it
  }, 180_000);
});

describe('order shapes the walk must read correctly', () => {
  describe('a conditional entry fills no earlier than its trigger, at its own limit', () => {
    const conditionalBuy = (trigger: number, size: number, limit?: number) =>
      limitEntry(LONG, trigger, size, {
        type: OrderType.Conditional,
        ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: limit } }),
      });
    const book = (orders: ReturnType<typeof stopOrder>[]) =>
      enforcedRiskBook({ positions: [openPosition(LONG, 0.03, 60_000)], orders });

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
    // a limit better than the trigger may never fill: the exit is the trigger as a market exit
    const exit = 59_000 * (1 - 0.0005);
    expect(readEnforcedRiskBudget(stopLimit(59_200), LONG)?.committedLoss).toBeCloseTo(
      0.04 * (60_000 - exit) + 0.0005 * 0.04 * exit,
      6,
    );
    // a limit within the buffer of its trigger exits no better than a market stop there
    expect(readEnforcedRiskBudget(stopLimit(58_980), LONG)?.committedLoss).toBeCloseTo(
      0.04 * (60_000 - exit) + 0.0005 * 0.04 * exit,
      6,
    );
  });

  describe('one-way: resting and reserved entries never earn closing credit', () => {
    const PER_UNIT = 1_121.0; // a market sell at 60,000 stopped by the planned 61,000 stop
    const longBook = (extra: Partial<Parameters<typeof enforcedRiskBook>[0]> = {}) =>
      enforcedRiskBook({ positions: [openPosition(LONG, 0.05, 60_000)], plannedStops: { short: 61_000 }, ...extra });
    const reservedSell = (nativeSize: number) => ({
      side: OrderSide.Sell,
      price: 60_000,
      nativeSize,
      marketFilled: true,
    });
    const restingSell = (nativeSize: number) => limitEntry(SHORT, 60_000, nativeSize, { type: OrderType.Market });

    it('lead (a): a resting sell smaller than the long counts fully as a short opening', () => {
      // the long can close first (its own stop, a reduce-only close) and leave the sell opening ungated
      const book = longBook({ orders: [restingSell(0.03)] });
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(0.03 * PER_UNIT, 4);
      // the candidate's reducing part closes the long; its 0.03 excess opens beside the resting 0.03
      const decision = decide(book, marketSell(60_000, 0.08));
      expect(decision).toMatchObject({ kind: 'fits', reducingSize: 0.05, openingSize: 0.03 });
      expect(decision.kind === 'fits' && decision.committedLoss).toBeCloseTo(0.06 * PER_UNIT, 4);
    });

    it('a reserved sell earns no closing credit either', () => {
      const book = longBook({ extraEntries: [reservedSell(0.03)] });
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(0.03 * PER_UNIT, 4);
      const past = longBook({ extraEntries: [reservedSell(0.08)] });
      expect(readEnforcedRiskBudget(past, SHORT)?.committedLoss).toBeCloseTo(0.08 * PER_UNIT, 4);
      // 0.08 + x must fit 100 / 1,121
      expect(decide(past, marketSell(60_000, 0.08))).toMatchObject({
        kind: 'cap',
        reducingSize: 0.05,
        openingSize: 0.03,
        availableSize: 0.009,
      });
    });

    it('a candidate over a side its resting sells over-risk still sends its reducing part in cap mode', () => {
      // credited, the resting 0.09 opened only 0.04 past the long; in full it is 100.89 against 100
      const book = longBook({ orders: [restingSell(0.09)] });
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(0.09 * PER_UNIT, 4);
      const flip = marketSell(60_000, 0.06);
      expect(decide(book, flip)).toMatchObject({ kind: 'refuse', reason: 'overRisked', reducingSize: 0.05 });
      expect(enforceOpeningRisk(book, flip, 'cap')).toMatchObject({ send: true, nativeSize: 0.05, capped: true });
      expect(enforceOpeningRisk(book, flip, 'refuse').send).toBe(false);
    });

    it('reduce-only orders and closes still pass over an over-risked side', () => {
      const book = longBook({ orders: [restingSell(0.09)], extraEntries: [reservedSell(0.05)] });
      for (const candidate of [
        marketSell(60_000, 0.05),
        marketSell(60_000, 0.2, { reduceOnly: true }),
        marketSell(60_000, 0.2, { closesPosition: true }),
      ]) {
        expect(decide(book, candidate)).toEqual({ kind: 'allow', why: 'reducing' });
        expect(enforceOpeningRisk(book, candidate, 'refuse').send).toBe(true);
      }
    });

    it('review A: a resting sell with an unreadable price or trigger refuses the flip, whose close still goes', () => {
      const flipBook = (resting: ReturnType<typeof limitEntry>) =>
        enforcedRiskBook({ positions: [openPosition(LONG, 1, 60_000)], orders: [stopOrder(SHORT, 61_000), resting] });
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
        expect(decide(book, flip)).toMatchObject({ kind: 'refuse', reason: 'noPrice', reducingSize: 1 });
        expect(enforceOpeningRisk(book, flip, 'refuse').send).toBe(false);
        expect(enforceOpeningRisk(book, flip, 'cap')).toMatchObject({ send: true, nativeSize: 1, capped: true });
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
    const marketRow = limitEntry(LONG, 0, 0.05, { type: OrderType.Market, status: OrderStatus.Creating });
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

  it('an attached stop already through its fill exits at the fill, so its loss is the buffer and fees', () => {
    // a 50,000 buy limit with a stop at 55,000: once filled the stop fires at about 49,975
    const decision = decide(enforcedRiskBook(), limitBuy(50_000, 900, { attachedStop: 55_000 }));
    // 25 slippage + 0.0005 × (50,000 + 49,975) fees = 74.99 per BTC
    expect(decision).toMatchObject({ kind: 'cap', availableSize: 1.333 });
    const fits = decide(enforcedRiskBook(), limitBuy(50_000, 1.333, { attachedStop: 55_000 }));
    expect(fits.kind === 'fits' && fits.committedLoss).toBeCloseTo(1.333 * 74.9875, 4);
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

  it('reports the probe size when even the probe fits', () => {
    // locked profit, no fees or buffer: entries resting at the stop add no loss
    const market = feeless(0.001);
    const book = enforcedRiskBook({
      market,
      bufferBps: 0,
      referencePrice: 62_000,
      positions: [openPosition(LONG, 0.1, 60_000, market)],
      orders: [stopOrder(LONG, 61_000)],
    });
    const budget = readEnforcedRiskBudget(book, LONG, { price: 61_000, marketFilled: false });
    expect(budget?.availableSize).toBe(0.001 * 1e9);
    expect(budget?.availableSizeIsLowerBound).toBe(true);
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
