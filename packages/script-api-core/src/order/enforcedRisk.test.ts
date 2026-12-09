import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  classifyExposure,
  decideEnforcedRisk,
  decideStopEdit,
  enforceOpeningRisk,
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
  dismissReservation,
  releaseSeenReservations,
  reservedEntries,
  reserveUnknownSend,
  NO_RESERVATIONS,
  type EnforcedRiskReservation,
  type EnforcedRiskReservations,
  type ReservationEvidence,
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

const reservedIds = (state: EnforcedRiskReservations) =>
  state.sends.filter((r) => !r.releasedByGrowth && r.seenGrowth === undefined).map((r) => r.clientOrderId);
const spentGrowth = (state: EnforcedRiskReservations) => state.ledgers.map((ledger) => ledger.spentGrowth);

/** mulberry32: a small seeded generator, so a failing run is reproducible by its number. */
const seededRandom = (seed: number) => () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

describe('Unknown-outcome reservations (TEAL-43)', () => {
  const reservation: EnforcedRiskReservation = {
    clientOrderId: 'c1',
    account: 'main',
    symbol: 'BTCUSDT',
    side: OrderSide.Buy,
    price: 60_000,
    nativeSize: 0.04,
    marketFilled: true,
    positionNativeAtSend: 0.089,
  };
  const reserveAll = (...sends: EnforcedRiskReservation[]) => sends.reduce(reserveUnknownSend, NO_RESERVATIONS);
  const grown = (long: number | null, orders: ReservationEvidence['orders'] = []) => ({
    orders,
    positionNative: { long, short: 0 },
  });
  const order = (clientOrderId: string, status: OrderStatus, filledNative: number | null) => ({
    id: `v-${clientOrderId}`,
    clientOrderId,
    status,
    filledNative,
  });

  it('keeps an Unknown send reserved against the budget', () => {
    const state = reserveAll(reservation);
    const book = { ...workedExamples.linearFirstEntry(), extraEntries: reservedEntries(state, 'main', 'BTCUSDT') };
    expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'cap', availableSize: 0.049 });
  });

  it('releases only on the order showing up, the position growing by it, or dismissal', () => {
    const state = reserveAll(reservation);
    const nothingSeen = grown(0.1, [{ id: 'other', status: OrderStatus.Open, filledNative: 0 }]);
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', nothingSeen)).toBe(state);
    // a resting order is no longer reserved; it is kept, unreserved, while it may still fill
    const resting = releaseSeenReservations(state, 'main', 'BTCUSDT', {
      ...nothingSeen,
      orders: [{ id: 'x', clientOrderId: 'c1', status: OrderStatus.Open, filledNative: 0 }],
    });
    expect(reservedEntries(resting, 'main', 'BTCUSDT')).toEqual([]);
    expect(resting.sends).toMatchObject([{ clientOrderId: 'c1', seenGrowth: 0.04 }]);
    // and dropped once it is gone from the store (or final), closing the side's ledger
    expect(releaseSeenReservations(resting, 'main', 'BTCUSDT', nothingSeen)).toEqual(NO_RESERVATIONS);
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(0.129))).toEqual(NO_RESERVATIONS);
    // unknown position size proves nothing
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(null))).toBe(state);
    // other accounts and symbols are untouched
    expect(
      releaseSeenReservations(state, 'alt', 'BTCUSDT', {
        orders: [{ id: 'c1', status: OrderStatus.Open, filledNative: 0 }],
        positionNative: { long: 9, short: 0 },
      }),
    ).toBe(state);
    // dismissed, it counts as filled and leaves once its order is final or absent from the store
    const dismissed = dismissReservation(state, 'c1');
    expect(reservedEntries(dismissed, 'main', 'BTCUSDT')).toEqual([]);
    expect(releaseSeenReservations(dismissed, 'main', 'BTCUSDT', grown(0.089))).toEqual(NO_RESERVATIONS);
    expect(dismissReservation(state, 'nope')).toBe(state);
  });

  it('a Creating placeholder proves nothing; a venue row matched by either id does', () => {
    const state = reserveAll(reservation);
    const placeholder = { id: 'c1', clientOrderId: 'c1', status: OrderStatus.Creating, filledNative: 0 };
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(0.089, [placeholder]))).toBe(state);
    for (const seen of [
      { id: 'c1', status: OrderStatus.Open, filledNative: 0 },
      { id: '9', clientOrderId: 'c1', status: OrderStatus.Canceled, filledNative: 0 },
    ]) {
      expect(reservedIds(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(0.089, [seen])))).toEqual([]);
    }
  });

  it('spends position growth once: one fill never releases two sends', () => {
    const first = { ...reservation, clientOrderId: 'a', nativeSize: 1, positionNativeAtSend: 0 };
    const second = { ...reservation, clientOrderId: 'b', nativeSize: 1, positionNativeAtSend: 0 };
    const state = reserveAll(first, second);
    const afterOne = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(1));
    expect(reservedIds(afterOne)).toEqual(['b']);
    // a later reconciliation of the same growth still holds the second send
    expect(releaseSeenReservations(afterOne, 'main', 'BTCUSDT', grown(1))).toBe(afterOne);
    expect(releaseSeenReservations(afterOne, 'main', 'BTCUSDT', grown(2))).toEqual(NO_RESERVATIONS);
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(2))).toEqual(NO_RESERVATIONS);
    // a send whose baseline already includes the first fill needs only its own growth
    const later = reserveAll(first, { ...second, positionNativeAtSend: 1 });
    expect(releaseSeenReservations(later, 'main', 'BTCUSDT', grown(2))).toEqual(NO_RESERVATIONS);
    // but never growth from before it went Unknown
    expect(reservedIds(releaseSeenReservations(later, 'main', 'BTCUSDT', grown(1)))).toEqual(['b']);
    // the 0.04 example: two sends at baseline 0.089, the long reaches 0.129
    const pair = reserveAll(reservation, { ...reservation, clientOrderId: 'c2' });
    expect(reservedIds(releaseSeenReservations(pair, 'main', 'BTCUSDT', grown(0.129)))).toHaveLength(1);
  });

  describe('growth first, then the order of the send that really filled', () => {
    const buy = (clientOrderId: string, nativeSize: number, positionNativeAtSend: number) => ({
      ...reservation,
      clientOrderId,
      nativeSize,
      positionNativeAtSend,
    });

    it("review B: c1 fills, growth releases c0, then c1's order shows: c0 is reserved again", () => {
      const state = reserveAll(buy('c0', 3, 5), buy('c1', 3, 5));
      const afterGrowth = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(8));
      expect(reservedIds(afterGrowth)).toEqual(['c1']);
      const seen = releaseSeenReservations(
        afterGrowth,
        'main',
        'BTCUSDT',
        grown(8, [order('c1', OrderStatus.Closed, 3)]),
      );
      expect(reservedIds(seen)).toEqual(['c0']);
      expect(seen.sends).toHaveLength(1);
      expect(spentGrowth(seen)).toEqual([3]);
      // c0's own fill releases it
      expect(releaseSeenReservations(seen, 'main', 'BTCUSDT', grown(11))).toEqual(NO_RESERVATIONS);
    });

    it('review A: r1 fills, growth releases r2, then r1 shows: r2 is reserved again', () => {
      const state = reserveAll(buy('r2', 1, 0), buy('r1', 1, 0));
      const afterGrowth = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(1));
      expect(reservedIds(afterGrowth)).toEqual(['r1']);
      const seen = releaseSeenReservations(
        afterGrowth,
        'main',
        'BTCUSDT',
        grown(1, [order('r1', OrderStatus.Closed, 1)]),
      );
      expect(reservedIds(seen)).toEqual(['r2']);
    });

    it('the guess confirmed by its own order stands, and its growth stays spent', () => {
      const state = reserveAll(buy('c0', 3, 5), buy('c1', 3, 5));
      const afterGrowth = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(8));
      const confirmed = releaseSeenReservations(
        afterGrowth,
        'main',
        'BTCUSDT',
        grown(8, [order('c0', OrderStatus.Closed, 3)]),
      );
      expect(reservedIds(confirmed)).toEqual(['c1']);
      expect(confirmed.sends).toHaveLength(1);
      expect(spentGrowth(confirmed)).toEqual([3]);
    });

    it('both filled: growth releases both, and a late order changes nothing', () => {
      const state = reserveAll(buy('c0', 3, 5), buy('c1', 3, 5));
      const afterGrowth = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(8));
      const both = releaseSeenReservations(afterGrowth, 'main', 'BTCUSDT', grown(11));
      expect(both).toEqual(NO_RESERVATIONS);
      expect(releaseSeenReservations(both, 'main', 'BTCUSDT', grown(11, [order('c1', OrderStatus.Closed, 3)]))).toBe(
        both,
      );
    });

    it('dismissing a growth release keeps the growth it took spent', () => {
      const afterGrowth = releaseSeenReservations(
        reserveAll(buy('c0', 3, 5), buy('c1', 3, 5)),
        'main',
        'BTCUSDT',
        grown(8),
      );
      const dismissed = dismissReservation(afterGrowth, 'c0');
      expect(reservedIds(dismissed)).toEqual(['c1']);
      expect(spentGrowth(dismissed)).toEqual([3]);
      const next = releaseSeenReservations(dismissed, 'main', 'BTCUSDT', grown(8));
      expect(reservedIds(next)).toEqual(['c1']);
      expect(spentGrowth(next)).toEqual([3]);
      expect(releaseSeenReservations(next, 'main', 'BTCUSDT', grown(8))).toBe(next);
    });

    it('a position that falls back reserves the guess again while another send is still reserved', () => {
      const afterGrowth = releaseSeenReservations(
        reserveAll(buy('c0', 3, 5), buy('c1', 3, 5)),
        'main',
        'BTCUSDT',
        grown(8),
      );
      expect(reservedIds(releaseSeenReservations(afterGrowth, 'main', 'BTCUSDT', grown(5)))).toEqual(['c0', 'c1']);
    });

    it('review A: dismissing the send that really filled reserves the growth release again', () => {
      // c1 fills; growth releases c0 as a guess; the trader checks c1, sees it filled and dismisses it
      const afterGrowth = releaseSeenReservations(
        reserveAll(buy('c0', 1, 0), buy('c1', 1, 0)),
        'main',
        'BTCUSDT',
        grown(1),
      );
      expect(reservedIds(afterGrowth)).toEqual(['c1']);
      const dismissed = dismissReservation(afterGrowth, 'c1');
      expect(spentGrowth(dismissed)).toEqual([1]);
      // c0 is live and unseen: the dismissal never proves the release, so c0 is reserved again
      const next = releaseSeenReservations(dismissed, 'main', 'BTCUSDT', grown(1));
      expect(reservedIds(next)).toEqual(['c0']);
      expect(releaseSeenReservations(next, 'main', 'BTCUSDT', grown(1))).toBe(next);
      // c0's own fill releases it
      expect(releaseSeenReservations(next, 'main', 'BTCUSDT', grown(2))).toEqual(NO_RESERVATIONS);
    });

    it("review B's and review A's earlier sequences, ending in a dismissal of the send that filled", () => {
      const afterB = releaseSeenReservations(reserveAll(buy('c0', 3, 5), buy('c1', 3, 5)), 'main', 'BTCUSDT', grown(8));
      const b = releaseSeenReservations(dismissReservation(afterB, 'c1'), 'main', 'BTCUSDT', grown(8));
      expect(reservedIds(b)).toEqual(['c0']);
      const afterA = releaseSeenReservations(reserveAll(buy('r2', 1, 0), buy('r1', 1, 0)), 'main', 'BTCUSDT', grown(1));
      const a = releaseSeenReservations(dismissReservation(afterA, 'r1'), 'main', 'BTCUSDT', grown(1));
      expect(reservedIds(a)).toEqual(['r2']);
    });

    it('a dismissal with growth enough for every release leaves them released', () => {
      const state = reserveAll(buy('c0', 1, 0), buy('c1', 1, 0), buy('c2', 1, 0));
      const afterGrowth = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(2));
      expect(reservedIds(afterGrowth)).toEqual(['c2']);
      // two filled, one dismissed: the side settles only once its growth covers every release
      const dismissed = releaseSeenReservations(dismissReservation(afterGrowth, 'c2'), 'main', 'BTCUSDT', grown(2));
      expect(reservedIds(dismissed)).toEqual(['c1']);
      expect(releaseSeenReservations(dismissed, 'main', 'BTCUSDT', grown(3))).toEqual(NO_RESERVATIONS);
    });

    it('review B: a dismissal reserves the growth release again at once, not at the next reconcile', () => {
      // s1 fills; growth releases s0 as a guess; the trader dismisses s1, which really filled
      const afterGrowth = releaseSeenReservations(
        reserveAll(buy('s0', 1, 0), buy('s1', 1, 0), buy('s2', 1, 0)),
        'main',
        'BTCUSDT',
        grown(1),
      );
      expect(reservedIds(afterGrowth)).toEqual(['s1', 's2']);
      const dismissed = dismissReservation(afterGrowth, 's1');
      // s0 and s2 are live and unseen: both stay reserved straight after the dismissal
      expect(reservedIds(dismissed)).toEqual(['s0', 's2']);
      expect(reservedEntries(dismissed, 'main', 'BTCUSDT').reduce((total, e) => total + e.nativeSize, 0)).toBe(2);
    });
  });

  describe('a seen order keeps its charge linked and current', () => {
    const buy = (clientOrderId: string) => ({ ...reservation, clientOrderId, nativeSize: 1, positionNativeAtSend: 0 });

    it('re-recording a seen send keeps its charge: its cancel refunds it, with or without the replay', () => {
      const state = reserveAll(buy('a'), buy('b'));
      const seen = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(0, [order('a', OrderStatus.Open, 0)]));
      expect(spentGrowth(seen)).toEqual([1]);
      const replayed = reserveUnknownSend(seen, buy('a'));
      expect(replayed.sends.find((r) => r.clientOrderId === 'a')).toMatchObject({ chargedGrowth: 1 });
      expect(reservedIds(replayed)).toEqual(['b', 'a']);
      // a is cancelled unfilled; the long reaches 1, which is b's own fill
      const cancelled = grown(1, [order('a', OrderStatus.Canceled, 0)]);
      expect(releaseSeenReservations(seen, 'main', 'BTCUSDT', cancelled)).toEqual(NO_RESERVATIONS);
      expect(releaseSeenReservations(replayed, 'main', 'BTCUSDT', cancelled)).toEqual(NO_RESERVATIONS);
    });

    it('a re-recorded send seen again resting charges only the growth past what it was already charged', () => {
      const seen = releaseSeenReservations(
        reserveAll(buy('a'), buy('b')),
        'main',
        'BTCUSDT',
        grown(0, [order('a', OrderStatus.Open, 0)]),
      );
      const again = releaseSeenReservations(
        reserveUnknownSend(seen, buy('a')),
        'main',
        'BTCUSDT',
        grown(0, [order('a', OrderStatus.Open, 0)]),
      );
      expect(spentGrowth(again)).toEqual([1]);
      expect(again.sends.find((r) => r.clientOrderId === 'a')).toMatchObject({ seenGrowth: 1 });
      expect(again.sends.find((r) => r.clientOrderId === 'a')).not.toHaveProperty('chargedGrowth');
    });

    it('dismissing a re-recorded send spends only its size past what it was already charged', () => {
      const seen = releaseSeenReservations(
        reserveAll(buy('a'), buy('b')),
        'main',
        'BTCUSDT',
        grown(0, [order('a', OrderStatus.Open, 0)]),
      );
      expect(spentGrowth(dismissReservation(reserveUnknownSend(seen, buy('a')), 'a'))).toEqual([1]);
    });

    it('a dismissed send whose order is still working keeps its later fills from releasing a new send', () => {
      // a shows resting before any reconcile sees it; the trader dismisses it, then b goes Unknown
      const dismissed = dismissReservation(reserveAll(buy('a')), 'a');
      const later = reserveUnknownSend(
        releaseSeenReservations(dismissed, 'main', 'BTCUSDT', grown(0, [order('a', OrderStatus.Open, 0)])),
        buy('b'),
      );
      // a fills: the long's growth is a's, not b's
      const filled = releaseSeenReservations(later, 'main', 'BTCUSDT', grown(1, [order('a', OrderStatus.Open, 1)]));
      expect(reservedIds(filled)).toEqual(['b']);
      // a dismissed send seen cancelled unfilled gives its growth back
      const cancelled = releaseSeenReservations(
        later,
        'main',
        'BTCUSDT',
        grown(1, [order('a', OrderStatus.Canceled, 0)]),
      );
      expect(cancelled).toEqual(NO_RESERVATIONS);
    });

    it('a resting order that fills past its first charge spends the extra growth', () => {
      // a shows resting and charges its size; it is amended to 3 and fills 2 while still Open
      const seen = releaseSeenReservations(
        reserveAll(buy('a'), buy('b')),
        'main',
        'BTCUSDT',
        grown(0, [order('a', OrderStatus.Open, 0)]),
      );
      const filledPast = releaseSeenReservations(seen, 'main', 'BTCUSDT', grown(2, [order('a', OrderStatus.Open, 2)]));
      expect(spentGrowth(filledPast)).toEqual([2]);
      expect(reservedIds(filledPast)).toEqual(['b']);
      // a later reconcile of the same fill changes nothing; b's own fill releases it
      expect(releaseSeenReservations(filledPast, 'main', 'BTCUSDT', grown(2, [order('a', OrderStatus.Open, 2)]))).toBe(
        filledPast,
      );
      expect(
        reservedIds(
          releaseSeenReservations(filledPast, 'main', 'BTCUSDT', grown(3, [order('a', OrderStatus.Open, 2)])),
        ),
      ).toEqual([]);
    });
  });

  it('never reserves less than the placed sends nobody can see yet, over random interleavings', () => {
    // A small venue simulator. Each send is placed or not; a placed one fills in random chunks, may be
    // cancelled, and shows in the store at a random point; the trader truthfully dismisses up to three
    // sends. Every reconciliation and every dismissal checks that what is reserved covers what is live
    // and unseen, so the gate never under-counts.
    const RUNS = 20_000;
    let reconciliations = 0;
    let maxSends = 0;
    let dismissals = 0;
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + 1);
      const pick = (n: number) => Math.floor(random() * n);
      const count = 2 + pick(4);
      maxSends = Math.max(maxSends, count);
      type Send = {
        id: string;
        size: number;
        placed: boolean;
        sent: boolean;
        filled: number;
        shown: boolean;
        cancelled: boolean;
      };
      const sends: Send[] = Array.from({ length: count }, (_, i) => ({
        id: `s${i}`,
        size: 1 + pick(4),
        placed: random() < 0.75,
        sent: false,
        filled: 0,
        shown: false,
        cancelled: false,
      }));
      let position = pick(5);
      let state = NO_RESERVATIONS;
      let dismissalsLeft = 3;
      const dismissed = new Set<string>();
      const assertCovered = (after: string) => {
        const reserved = reservedEntries(state, 'main', 'BTCUSDT').reduce(
          (total, entry) => total + entry.nativeSize,
          0,
        );
        const liveUnseen = sends
          .filter((send) => send.sent && send.placed && !send.shown && !send.cancelled)
          .reduce((total, send) => total + send.size - send.filled, 0);
        if (reserved < liveUnseen) {
          throw new Error(
            `run ${run}, after ${after}: ${reserved} reserved, ${liveUnseen} live and unseen: ${JSON.stringify({ sends, state })}`,
          );
        }
      };
      // A truthful dismissal: the trader checked the venue, so a send live there and unseen is never dismissed.
      const dismissOne = () => {
        const truthful = sends.filter(
          (send) =>
            send.sent &&
            !dismissed.has(send.id) &&
            !(send.placed && !send.shown && !send.cancelled && send.filled < send.size),
        );
        if (truthful.length === 0) return;
        const send = truthful[pick(truthful.length)];
        dismissed.add(send.id);
        dismissalsLeft--;
        dismissals++;
        state = dismissReservation(state, send.id);
        // a dismissal must keep the invariant on its own, not wait for the next reconcile
        assertCovered(`dismissal of ${send.id}`);
      };
      // each send's own steps, in order: send, then fill chunks with its showing (and maybe a cancel) mixed in
      const queues = sends.map((send) => {
        const own: (() => void)[] = [
          () => {
            send.sent = true;
            state = reserveUnknownSend(state, {
              ...reservation,
              clientOrderId: send.id,
              nativeSize: send.size,
              positionNativeAtSend: random() < 0.05 ? null : position,
            });
          },
        ];
        if (!send.placed) return own;
        const chunks: number[] = [];
        for (let left = send.size; left > 0;) {
          const chunk = 1 + pick(left);
          chunks.push(chunk);
          left -= chunk;
        }
        const cancelAt = random() < 0.2 ? pick(chunks.length + 1) : -1;
        const tail: (() => void)[] = [];
        chunks.forEach((chunk, i) => {
          if (i === cancelAt) tail.push(() => (send.cancelled = true));
          tail.push(() => {
            if (send.cancelled) return;
            send.filled += chunk;
            position += chunk;
          });
        });
        tail.splice(pick(tail.length + 1), 0, () => (send.shown = true));
        return [...own, ...tail];
      });
      const reconcile = () => {
        reconciliations++;
        state = releaseSeenReservations(state, 'main', 'BTCUSDT', {
          orders: sends
            .filter((send) => send.shown)
            .map((send) => ({
              id: `v-${send.id}`,
              clientOrderId: send.id,
              status: send.cancelled
                ? OrderStatus.Canceled
                : send.filled === send.size
                  ? OrderStatus.Closed
                  : OrderStatus.Open,
              filledNative: random() < 0.1 ? null : send.filled,
            })),
          positionNative: { long: random() < 0.05 ? null : position, short: 0 },
        });
        assertCovered('reconcile');
      };
      for (let pending = queues; pending.length > 0; pending = queues.filter((queue) => queue.length > 0)) {
        (pending[pick(pending.length)].shift() as () => void)();
        if (dismissalsLeft > 0 && random() < 0.15) dismissOne();
        if (random() < 0.6) reconcile();
      }
      for (const send of sends) send.shown = true;
      reconcile();
      // every placed send has shown and finished, so none of them is still held
      const held = state.sends.map((r) => r.clientOrderId);
      expect(sends.filter((send) => send.placed && held.includes(send.id))).toEqual([]);
    }
    expect({ runs: RUNS, maxSends }).toEqual({ runs: 20_000, maxSends: 5 });
    expect(reconciliations).toBeGreaterThan(RUNS * 5);
    expect(dismissals).toBeGreaterThan(RUNS / 2);
    // 20,000 runs take about 9 s on a CI runner; vitest's 5 s default would fail them
  }, 60_000);

  it('a seen order spends the growth its fill made: the same fill never releases a second send', () => {
    const pair = reserveAll(reservation, { ...reservation, clientOrderId: 'c2' });
    const closed = order('c1', OrderStatus.Closed, 0.04);
    // the order and its fill arrive together
    const together = releaseSeenReservations(pair, 'main', 'BTCUSDT', grown(0.129, [closed]));
    expect(reservedIds(together)).toEqual(['c2']);
    expect(spentGrowth(together)).toEqual([0.04]);
    // the order first, its fill in a later call
    const seenFirst = releaseSeenReservations(pair, 'main', 'BTCUSDT', grown(0.089, [closed]));
    expect(reservedIds(seenFirst)).toEqual(['c2']);
    expect(releaseSeenReservations(seenFirst, 'main', 'BTCUSDT', grown(0.129))).toBe(seenFirst);
    // c2's own fill releases it
    expect(releaseSeenReservations(seenFirst, 'main', 'BTCUSDT', grown(0.169))).toEqual(NO_RESERVATIONS);
  });

  it('a later fill never releases a second reservation at the same baseline', () => {
    const pair = reserveAll(reservation, { ...reservation, clientOrderId: 'c2' });
    // c1 shows up resting, nothing filled yet: it spends everything it may still fill
    const resting = releaseSeenReservations(pair, 'main', 'BTCUSDT', grown(0.089, [order('c1', OrderStatus.Open, 0)]));
    expect(reservedIds(resting)).toEqual(['c2']);
    expect(spentGrowth(resting)).toEqual([0.04]);
    // c1 then fills: the long reaches 0.129, which is c1's growth, not c2's
    const filled = releaseSeenReservations(
      resting,
      'main',
      'BTCUSDT',
      grown(0.129, [order('c1', OrderStatus.Closed, 0.04)]),
    );
    expect(reservedIds(filled)).toEqual(['c2']);
    expect(filled.sends).toHaveLength(1);
  });

  it('a send made while a seen order may still fill never takes that fill as its own', () => {
    // c1 shows resting for 0.04 with nothing filled; c2 goes Unknown afterwards at the same position
    const resting = releaseSeenReservations(
      reserveAll(reservation),
      'main',
      'BTCUSDT',
      grown(0.089, [order('c1', OrderStatus.Open, 0)]),
    );
    const later = reserveUnknownSend(resting, { ...reservation, clientOrderId: 'c2' });
    // c1's fill reaching the position is not c2's
    expect(
      reservedIds(
        releaseSeenReservations(later, 'main', 'BTCUSDT', grown(0.129, [order('c1', OrderStatus.Open, 0.04)])),
      ),
    ).toEqual(['c2']);
    expect(
      reservedIds(
        releaseSeenReservations(later, 'main', 'BTCUSDT', grown(0.129, [order('c1', OrderStatus.Closed, 0.04)])),
      ),
    ).toEqual(['c2']);
  });

  it('a cancelled order spends only what it filled; an unreadable fill spends the reserved size', () => {
    const pair = reserveAll(reservation, { ...reservation, clientOrderId: 'c2' });
    const seen = (filledNative: number | null) =>
      spentGrowth(
        releaseSeenReservations(
          pair,
          'main',
          'BTCUSDT',
          grown(0.089, [order('c1', OrderStatus.Canceled, filledNative)]),
        ),
      );
    expect(seen(0)).toEqual([0]);
    expect(seen(0.01)).toEqual([0.01]);
    expect(seen(null)).toEqual([0.04]);
    expect(seen(NaN)).toEqual([0.04]);
  });

  it('a send with no baseline is never released by growth, and growth with no ledger baseline releases nothing', () => {
    const blind = reserveAll({ ...reservation, positionNativeAtSend: null });
    expect(releaseSeenReservations(blind, 'main', 'BTCUSDT', grown(9))).toBe(blind);
    const opened = reserveAll({ ...reservation, positionNativeAtSend: null }, { ...reservation, clientOrderId: 'c2' });
    expect(releaseSeenReservations(opened, 'main', 'BTCUSDT', grown(9))).toBe(opened);
  });

  it('CodeRabbit: zero growth never releases a send, however small; its own growth does', () => {
    // at 1,000 the position values' rounding slack (about 3.6e-12) exceeds a 1e-12 send
    for (const [nativeSize, at] of [
      [1e-9, 0.089],
      [1e-12, 0.089],
      [1e-12, 1_000],
      [1e-9, 1_000_000],
    ]) {
      const state = reserveAll({ ...reservation, nativeSize, positionNativeAtSend: at });
      expect(reservedIds(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(at)))).toEqual(['c1']);
      expect(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(at + nativeSize))).toEqual(NO_RESERVATIONS);
    }
  });

  it('CodeRabbit: an Unknown conditional send keeps its trigger, so it activates past a stop like a live one', () => {
    // long 0.03, stop 59,000; an Unknown market buy that triggers at 58,500 opens a long nothing covers
    const conditional = reserveAll({ ...reservation, price: 58_500, marketFilled: true, trigger: 58_500 });
    expect(reservedEntries(conditional, 'main', 'BTCUSDT')).toEqual([
      { side: OrderSide.Buy, price: 58_500, nativeSize: 0.04, marketFilled: true, trigger: 58_500 },
    ]);
    const book = enforcedRiskBook({
      positions: [openPosition(LONG, 0.03, 60_000)],
      orders: [stopOrder(LONG, 59_000)],
      extraEntries: reservedEntries(conditional, 'main', 'BTCUSDT'),
    });
    expect(readEnforcedRiskBudget(book, LONG)?.entriesBeyondLastStop).toBe(1);
    expect(decide(book, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
    // an ordinary market send carries no trigger
    expect(reservedEntries(reserveAll(reservation), 'main', 'BTCUSDT')[0]).not.toHaveProperty('trigger');
  });

  it('re-reserving the same client order id replaces it', () => {
    const state = reserveAll(reservation, { ...reservation, nativeSize: 0.01 });
    expect(state.sends).toHaveLength(1);
    expect(state.sends[0].nativeSize).toBe(0.01);
  });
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

    it('a reserved Unknown sell earns no closing credit either', () => {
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
