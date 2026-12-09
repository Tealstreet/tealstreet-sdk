import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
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
    expect(decideStopEdit(book, LONG, 'stop', 58_500, 'snap')).toEqual({ kind: 'snap', price: 58_935.4 });
    expect(decideStopEdit(book, LONG, 'stop', 58_500, 'refuse')).toEqual({
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
      maxLossPrice: 58_935.4,
    });
    // one tick farther is over
    expect(decideStopEdit(book, LONG, 'stop', 58_935.3, 'refuse').kind).toBe('refuse');
    expect(decideStopEdit(book, LONG, 'stop', 58_935.4, 'refuse')).toEqual({ kind: 'allow' });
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
    expect(enforceOpeningRisk(book, flip, 'refuse')).toMatchObject({ send: false });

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
    expect(decideStopEdit(book, LONG, 'stop', 59_200, 'snap')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(book, LONG, 'stop', 58_800, 'snap')).toEqual({
      kind: 'refuse',
      reason: 'overRisked',
      maxLossPrice: null,
    });
  });

  it('a lowered max loss or a shrinking balance makes a trade over-risked, and nothing changes on the book', () => {
    const before = workedExamples.linearAddMore();
    const shrunk = { ...before, adjustedBalance: 9_000 };
    expect(readEnforcedRiskBudget(shrunk, LONG)?.overBy).toBeCloseTo(94.25 - 90, 2);
    expect(shrunk.orders).toBe(before.orders);
  });

  it('a stop edit may move farther while it stays within the max loss', () => {
    expect(decideStopEdit(workedExamples.linearAddMore(59_500), LONG, 'stop', 59_000, 'refuse')).toEqual({
      kind: 'allow',
    });
  });

  it('a stop moved to the far side of the market closes the trade, so it always passes', () => {
    expect(decideStopEdit(overRiskedBook(), LONG, 'stop', 60_500, 'refuse')).toEqual({ kind: 'allow' });
  });

  it('partially stopped: a stop edit is held to R5 on the stopped part', () => {
    const half = enforcedRiskBook({
      positions: [openPosition(LONG, 0.2, 60_000)],
      orders: [stopOrder(LONG, 59_500, 0.1, { id: 'half' })],
    });
    // stopped part: 0.1 × (60,000 − 59,470.25) + fee ≈ 55.95, within the $100 max
    expect(decideStopEdit(half, LONG, 'stop-unknown', 59_000, 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(half, LONG, 'half', 59_200, 'refuse')).toEqual({ kind: 'allow' });
    const snapped = decideStopEdit(half, LONG, 'half', 58_000, 'snap');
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
      orders: [stopOrder(LONG, 59_000), limitEntry(LONG, 59_500, 0.02), limitEntry(LONG, 58_000, 0.01)],
    });
    const budget = readEnforcedRiskBudget(book, LONG);
    expect(budget?.restingEntriesRisk).toBeGreaterThan(0);
    expect(budget?.entriesBeyondLastStop).toBe(1);
  });
});

describe('available size for the slider', () => {
  it('matches the gate at the assumed fill', () => {
    const budget = readEnforcedRiskBudget(workedExamples.linearAddMore(), LONG, { price: 60_000, marketFilled: true });
    expect(budget?.availableSize).toBe(0.005);
    expect(readEnforcedRiskBudget(overRiskedBook(), LONG, { price: 60_000, marketFilled: true })?.availableSize).toBe(
      0,
    );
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
    const nothingSeen = { orders: [{ id: 'other' }], positionNative: { long: 0.1, short: 0 } };
    expect(releaseSeenReservations(state, 'main', 'BTCUSDT', nothingSeen)).toBe(state);
    expect(
      releaseSeenReservations(state, 'main', 'BTCUSDT', { ...nothingSeen, orders: [{ id: 'x', clientOrderId: 'c1' }] }),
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
        orders: [{ id: 'c1' }],
        positionNative: { long: 9, short: 0 },
      }),
    ).toBe(state);
    expect(dismissReservation(state, 'c1')).toEqual([]);
    expect(dismissReservation(state, 'nope')).toBe(state);
  });

  it('re-reserving the same client order id replaces it', () => {
    const state = reserveUnknownSend(reserveUnknownSend([], reservation), { ...reservation, nativeSize: 0.01 });
    expect(state).toHaveLength(1);
    expect(state[0].nativeSize).toBe(0.01);
  });
});

describe('order shapes the walk must read correctly', () => {
  it('a stop-limit exits at its limit, a trailing stop closes everything, a close flag is a full stop', () => {
    const stopLimit = enforcedRiskBook({
      positions: [openPosition(LONG, 0.089, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0, { type: OrderType.Conditional, extra: { conditionalOrderPrice: 58_900 } })],
    });
    const atLimit = readEnforcedRiskBudget(stopLimit, LONG);
    expect(atLimit?.committedLoss).toBeCloseTo(0.089 * (60_000 - 58_900) + 0.0005 * 0.089 * 58_900, 6);

    const trailing = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0.01, { type: OrderType.TrailingStopLoss })],
    });
    expect(readEnforcedRiskBudget(trailing, LONG)?.stopState).toBe('fully');

    const closeFlag = enforcedRiskBook({
      positions: [openPosition(LONG, 0.1, 60_000)],
      orders: [stopOrder(LONG, 59_000, 0.1, { close: true })],
    });
    expect(readEnforcedRiskBudget(closeFlag, LONG)?.stopState).toBe('fully');
  });

  it('short side mirrors the long side', () => {
    const book = enforcedRiskBook({ plannedStops: { short: 61_000 } });
    const decision = decide(book, marketSell(60_000, 1));
    // gross 61,030.5 − 59,970 = 1,060.5; fees 0.0005 × (59,970 + 61,030.5) = 60.50
    expect(decision).toMatchObject({ kind: 'cap', availableSize: Math.floor((100 / 1_121.0) * 1000) / 1000 });
  });
});
