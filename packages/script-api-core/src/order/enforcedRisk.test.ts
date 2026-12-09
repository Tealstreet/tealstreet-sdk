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
  type EnforcedRiskReservation,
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

  it('keeps an Unknown send reserved against the budget', () => {
    const state = reserveUnknownSend([], reservation);
    const book = { ...workedExamples.linearFirstEntry(), extraEntries: reservedEntries(state, 'main', 'BTCUSDT') };
    expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'cap', availableSize: 0.049 });
  });

  it('releases only on the order showing up, the position growing by it, or dismissal', () => {
    const state = reserveUnknownSend([], reservation);
    const nothingSeen = {
      orders: [{ id: 'other', status: OrderStatus.Open, filledNative: 0 }],
      positionNative: { long: 0.1, short: 0 },
    };
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', nothingSeen)).toBe(state);
    expect(
      releaseSeenReservations(state, 'main', 'BTCUSDT', {
        ...nothingSeen,
        orders: [{ id: 'x', clientOrderId: 'c1', status: OrderStatus.Open, filledNative: 0 }],
      }),
    ).toEqual([]);
    expect(
      releaseSeenReservations(state, 'main', 'BTCUSDT', { orders: [], positionNative: { long: 0.129, short: 0 } }),
    ).toEqual([]);
    // unknown position size proves nothing
    expect(
      releaseSeenReservations(state, 'main', 'BTCUSDT', { orders: [], positionNative: { long: null, short: 0 } }),
    ).toBe(state);
    // other accounts and symbols are untouched
    expect(
      releaseSeenReservations(state, 'alt', 'BTCUSDT', {
        orders: [{ id: 'c1', status: OrderStatus.Open, filledNative: 0 }],
        positionNative: { long: 9, short: 0 },
      }),
    ).toBe(state);
    expect(dismissReservation(state, 'c1')).toEqual([]);
    expect(dismissReservation(state, 'nope')).toBe(state);
  });

  it('a Creating placeholder proves nothing; a venue row matched by either id does', () => {
    const state = reserveUnknownSend([], reservation);
    const flat = { long: 0.089, short: 0 };
    const placeholder = { id: 'c1', clientOrderId: 'c1', status: OrderStatus.Creating, filledNative: 0 };
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', { orders: [placeholder], positionNative: flat })).toBe(
      state,
    );
    for (const order of [
      { id: 'c1', status: OrderStatus.Open, filledNative: 0 },
      { id: '9', clientOrderId: 'c1', status: OrderStatus.Canceled, filledNative: 0 },
    ]) {
      expect(releaseSeenReservations(state, 'main', 'BTCUSDT', { orders: [order], positionNative: flat })).toEqual([]);
    }
  });

  it('spends position growth once: one fill never releases two sends', () => {
    const first = { ...reservation, clientOrderId: 'a', nativeSize: 1, positionNativeAtSend: 0 };
    const second = { ...reservation, clientOrderId: 'b', nativeSize: 1, positionNativeAtSend: 0 };
    const state = reserveUnknownSend(reserveUnknownSend([], first), second);
    const grown = (long: number) => ({ orders: [], positionNative: { long, short: 0 } });
    const afterOne = releaseSeenReservations(state, 'main', 'BTCUSDT', grown(1));
    expect(afterOne.map((r) => [r.clientOrderId, r.positionNativeAtSend])).toEqual([['b', 1]]);
    // a later reconciliation of the same growth still holds the second send
    expect(releaseSeenReservations(afterOne, 'main', 'BTCUSDT', grown(1))).toBe(afterOne);
    expect(releaseSeenReservations(afterOne, 'main', 'BTCUSDT', grown(2))).toEqual([]);
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', grown(2))).toEqual([]);
    // a send whose baseline already includes the first fill needs only its own growth
    const later = reserveUnknownSend(reserveUnknownSend([], first), { ...second, positionNativeAtSend: 1 });
    expect(releaseSeenReservations(later, 'main', 'BTCUSDT', grown(2))).toEqual([]);
    // the 0.04 example: two sends at baseline 0.089, the long reaches 0.129
    const pair = reserveUnknownSend(reserveUnknownSend([], reservation), { ...reservation, clientOrderId: 'c2' });
    expect(releaseSeenReservations(pair, 'main', 'BTCUSDT', grown(0.129))).toHaveLength(1);
  });

  it('a seen order spends the growth its fill made: the same fill never releases a second send', () => {
    const pair = reserveUnknownSend(reserveUnknownSend([], reservation), { ...reservation, clientOrderId: 'c2' });
    const closed = { id: '9', clientOrderId: 'c1', status: OrderStatus.Closed, filledNative: 0.04 };
    // the order and its fill arrive together
    const together = releaseSeenReservations(pair, 'main', 'BTCUSDT', {
      orders: [closed],
      positionNative: { long: 0.129, short: 0 },
    });
    expect(together.map((r) => [r.clientOrderId, r.positionNativeAtSend])).toEqual([['c2', 0.129]]);
    // the order first, its fill in a later call
    const seenFirst = releaseSeenReservations(pair, 'main', 'BTCUSDT', {
      orders: [closed],
      positionNative: { long: 0.089, short: 0 },
    });
    expect(seenFirst.map((r) => r.clientOrderId)).toEqual(['c2']);
    expect(
      releaseSeenReservations(seenFirst, 'main', 'BTCUSDT', { orders: [], positionNative: { long: 0.129, short: 0 } }),
    ).toBe(seenFirst);
    // c2's own fill releases it
    expect(
      releaseSeenReservations(seenFirst, 'main', 'BTCUSDT', { orders: [], positionNative: { long: 0.169, short: 0 } }),
    ).toEqual([]);
  });

  it('a later fill never releases a second reservation at the same baseline', () => {
    const pair = reserveUnknownSend(reserveUnknownSend([], reservation), { ...reservation, clientOrderId: 'c2' });
    // c1 shows up resting, nothing filled yet: it spends everything it may still fill
    const resting = releaseSeenReservations(pair, 'main', 'BTCUSDT', {
      orders: [{ id: '9', clientOrderId: 'c1', status: OrderStatus.Open, filledNative: 0 }],
      positionNative: { long: 0.089, short: 0 },
    });
    expect(resting.map((r) => [r.clientOrderId, r.positionNativeAtSend])).toEqual([['c2', 0.129]]);
    // c1 then fills: the long reaches 0.129, which is c1's growth, not c2's
    const filled = { id: '9', clientOrderId: 'c1', status: OrderStatus.Closed, filledNative: 0.04 };
    expect(
      releaseSeenReservations(resting, 'main', 'BTCUSDT', {
        orders: [filled],
        positionNative: { long: 0.129, short: 0 },
      }),
    ).toBe(resting);
  });

  it('a cancelled order spends only what it filled; an unreadable fill spends the reserved size', () => {
    const pair = reserveUnknownSend(reserveUnknownSend([], reservation), { ...reservation, clientOrderId: 'c2' });
    const seen = (filledNative: number | null, status = OrderStatus.Canceled) =>
      releaseSeenReservations(pair, 'main', 'BTCUSDT', {
        orders: [{ id: '9', clientOrderId: 'c1', status, filledNative }],
        positionNative: { long: 0.089, short: 0 },
      }).map((r) => [r.clientOrderId, r.positionNativeAtSend]);
    expect(seen(0)).toEqual([['c2', 0.089]]);
    expect(seen(0.01)[0][1]).toBeCloseTo(0.099, 12);
    expect(seen(null)).toEqual([['c2', 0.129]]);
    expect(seen(NaN)).toEqual([['c2', 0.129]]);
  });

  it('re-reserving the same client order id replaces it', () => {
    const state = reserveUnknownSend(reserveUnknownSend([], reservation), { ...reservation, nativeSize: 0.01 });
    expect(state).toHaveLength(1);
    expect(state[0].nativeSize).toBe(0.01);
  });
});

describe('order shapes the walk must read correctly', () => {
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
