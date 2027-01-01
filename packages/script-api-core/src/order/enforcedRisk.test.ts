import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskUnknownBracketEntry, EnforcedRiskWorkingEntry } from './enforcedRisk';

import { createHash } from 'node:crypto';
import { describe, expect, it } from 'vitest';

import {
  OrderSide,
  OrderStatus,
  OrderStopScope,
  OrderType,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  classifyExposure,
  decideEnforcedRisk,
  decideEntryStopAmend,
  decideOpeningAmend,
  decideStopEdit,
  enforceOpeningRisk,
  isWorkingOpeningOrder,
  listExactVenueWorlds,
  maxLossStopPrice,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
  unknownBracketMessage,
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
  applyVenueRead,
  clearReservation,
  EnforcedRiskReservationError,
  NO_RESERVATIONS,
  recordFill,
  releaseNotSent,
  reserveAmend,
  reserveRestingEntries,
  reserveSend,
  restingSendId,
  withReservations,
  type EnforcedRiskReservations,
  type NewReservation,
  type ReservationAck,
  type ReservationAmend,
  type ReservationLeg,
  type ReservationVenueRead,
} from './enforcedRiskReservations';

/**
 * The shared enforced-risk suite (TEAL-452). Mobile runs this same file against its synced
 * copy, so a host that drifts from the policy fails here first. Each worked example of the
 * design (§4.6) is one test; numbers are the design's, at its stated precision.
 */

const comparison: typeof import('./enforcedRisk') | undefined = process.env.ENFORCED_RISK_COMPARE_MODULE
  ? await import(/* @vite-ignore */ process.env.ENFORCED_RISK_COMPARE_MODULE)
  : undefined;

const LONG = PositionSide.Long;
const SHORT = PositionSide.Short;

/**
 * The exact warning naming resting entries that leave the trade unbounded (TEAL-551): a cancel, and an entry's stop
 * only where the gate admits that add (`addStopAt`, a lone entry here).
 */
const unboundedWarning = (entries: readonly EnforcedRiskUnknownBracketEntry[]) => {
  const named = entries.map(({ side, nativeSize, price }) => `${side} ${nativeSize} at ${price}`);
  const listed = named.length === 1 ? named[0] : `${named.slice(0, -1).join(', ')} and ${named[named.length - 1]}`;
  const one = entries.length === 1;
  const add = one && entries[0].addStopAt !== undefined ? `, or add a stop loss at ${entries[0].addStopAt}` : '';
  return {
    message: `The trade is still unbounded. The resting ${one ? 'entry' : 'entries'} ${listed} may fill without a stop loss. To protect the trade, cancel ${one ? 'it' : 'them'}${add}.`,
    messageInfo: { kind: 'unboundedTrade', params: { entries } },
    entries,
  };
};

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

// Up to 18 decisions per test took 3.1-3.6 s on CI, so the default 5 s Vitest timeout is too close under load.
const DRAG_FRAME_TEST_TIMEOUT_MS = 30_000;
// Wall-clock drag-frame bounds fail whenever the CI runner is loaded (788 ms at load 30), so CI bounds counted work:
// remaining-size reads grow with every world and walk, market reads with every price. The heaviest decision makes
// 28,056 and 313,243 (170 ms unloaded). Listing fills a stop flattens only in part (TEAL-559) reads the market most,
// 650,195 times in 58 ms; DRAG_FRAME_TIMING=1 also asserts the 500 ms frame.
const DRAG_FRAME_REMAINING_READS = 40_000;
const DRAG_FRAME_MARKET_READS = 900_000;
const withinDragFrame = <B extends EnforcedRiskBook>(book: B, run: (counted: B) => unknown) => {
  let remainingReads = 0;
  let marketReads = 0;
  const market = new Proxy(book.ctx.market, {
    get: (target, key, receiver) => {
      marketReads += 1;
      return Reflect.get(target, key, receiver);
    },
  });
  const counted = {
    ...book,
    ctx: { ...book.ctx, market },
    nativeRemaining: (order: Order) => {
      remainingReads += 1;
      return book.nativeRemaining(order);
    },
  };
  const started = performance.now();
  const decision = run(counted);
  if (process.env.DRAG_FRAME_TIMING === '1') expect(performance.now() - started).toBeLessThan(500);
  expect(remainingReads).toBeLessThan(DRAG_FRAME_REMAINING_READS);
  expect(marketReads).toBeLessThan(DRAG_FRAME_MARKET_READS);
  expect(decision).toEqual(run(book));
};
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

/** mulberry32: a small seeded generator, so a failing run is reproducible by its number. */
const seededRandom = (seed: number) => () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

type VenueStop = {
  readonly price: number;
  readonly size: number | 'whole';
  readonly exit: number;
  bracket?: true;
  position?: true;
};
/** `at`: where it fills on the walk, where that is not its fill price (at the market, for what fills at once). */
type VenueEntry = {
  readonly id: string;
  readonly price: number;
  readonly size: number;
  readonly bracket?: number;
  readonly at?: number;
  /** The rest of an entry filled in part: it fills wholly or not at all. */
  readonly rest?: true;
  /** The original half-fill sample when quantities are expressed in native units. */
  readonly half?: number;
  /** A venue-confirmed scope; omitted worlds still choose each bracket independently. */
  readonly scope?: 'order' | 'position';
};
type VenueLot = { size: number; readonly price: number; readonly id: string };
/** Every order of what fills at once: the last bracket replacing the stops governs (review A of #4223, B1). */
const orderings = <T>(items: readonly T[]): T[][] =>
  items.length <= 1
    ? [[...items]]
    : items.flatMap((item, i) =>
        orderings([...items.slice(0, i), ...items.slice(i + 1)]).map((rest) => [item, ...rest]),
      );
/**
 * The venue truth of the stop-edit and opening properties: price walks toward the stops, filling each entry (its fee
 * paid) and firing each stop it reaches, and a fired stop is gone. At one price the venue promises no order, so every
 * order of the events there is walked (round 4: a stop may fire, an entry fill and another stop fire). A filled
 * entry's bracket closes its own size (`perOrder`), replaces the whole stops (`wholeStops`) or replaces every stop
 * (`everyStop`). Once flat, position-scoped stops and brackets can go with the position (`'brackets'`), and per-order
 * brackets too (`'all'`: Bybit cancels Partial TP/SL with the position, TEAL-587); standalone stops survive, and unknown
 * scope never invents a cancellation.
 * With `partial` (a lot), an entry may also fill only one lot or half of it, the rest never filling, or filling later
 * at its price, after anything else there (TEAL-491 review: a part can leave a sized stop flattening the trade).
 * With `mixed`, each bracket independently closes its own size or replaces any subset of sized venue stops, and a Full
 * bracket may leave earlier Partial brackets working beside it (TEAL-559).
 * Returns the worst loss (Infinity where size is left open), the most any order closes, and every lot any order leaves
 * open, by id.
 */
const walkVenueCore = (
  {
    isLong,
    fee,
    buffer,
    held,
    closed = 0,
    stops,
    brackets = [],
    entries,
    mode,
    dropOnFlat = false,
    partial,
    mixed = false,
    lossOnly = false,
    lossLimit,
    allBracketOrders = false,
    flattenAfter,
    referencePrice,
    cancellable = false,
  }: {
    isLong: boolean;
    fee: number;
    buffer: number;
    held: readonly VenueLot[];
    closed?: number;
    stops: readonly VenueStop[];
    /** Brackets in place before the walk, as a filled entry's would be (an opening's own stop). */
    brackets?: readonly { price: number; size: number; scope?: 'order' | 'position' }[];
    entries: readonly VenueEntry[];
    mode: 'perOrder' | 'wholeStops' | 'everyStop';
    dropOnFlat?: false | 'brackets' | 'all';
    partial?: number;
    mixed?: boolean;
    /** Stop once unbounded: callers asking only for worst loss do not need the remaining realized losses or IDs. */
    lossOnly?: boolean;
    /** A completed world above this bound settles a loss-only comparison; intermediate realized loss cannot. */
    lossLimit?: number;
    /** Share continuation states across every execution order of the initial brackets. */
    allBracketOrders?: boolean;
    /** One separate reduce-only close after this many fills/stops, or at any point, at the last market price. */
    flattenAfter?: number | 'any';
    referencePrice?: number;
    /** Each resting entry may be cancelled, sharing continuations with the kept-entry worlds. */
    cancellable?: boolean;
  },
  trackedId?: string,
  preserveIds = false,
  preserveRows = preserveIds,
) => {
  /** `a` is reached after `b` as price walks toward the stops. */
  const after = (a: number, b: number) => (isLong ? a < b : a > b);
  type Scope = typeof mode | ReadonlySet<VenueStop>;
  // Each bracket may replace any subset of the sized venue stops, independently of every other bracket.
  const sized = stops.filter((stop) => stop.size !== 'whole');
  const modes: Scope[] = mixed
    ? [
        ...Array.from({ length: 2 ** sized.length }, (_, index) => {
          const mask = 2 ** sized.length - 1 - index;
          return new Set(sized.filter((_, i) => mask & (1 << i)));
        }),
        'perOrder',
      ]
    : [mode];
  const modesFor = (scope: 'order' | 'position' | undefined): Scope[] =>
    scope === 'order'
      ? ['perOrder']
      : scope === 'position'
        ? modes.filter((own) => own !== 'perOrder').length > 0
          ? modes.filter((own) => own !== 'perOrder')
          : ['wholeStops']
        : modes;
  /**
   * With `mixed`, a Full bracket either replaces earlier Partial (per-order) brackets or leaves them working beside it,
   * as Bybit does (TEAL-559); only worlds with such a bracket live differ.
   */
  const placements = (live: readonly VenueStop[], own: Scope): (readonly [Scope, boolean])[] =>
    mixed && own !== 'perOrder' && own !== 'everyStop' && live.some((stop) => stop.bracket && !stop.position)
      ? [
          [own, false],
          [own, true],
        ]
      : [[own, false]];
  const bracketOn = (
    live: VenueStop[],
    price: number,
    size: number,
    own: Scope = mode,
    keepsPartials = false,
  ): VenueStop[] => {
    const bracket = { price, exit: price * (isLong ? 1 - buffer : 1 + buffer), bracket: true as const };
    if (own === 'perOrder') return [...live, { ...bracket, size }];
    const kept =
      own === 'everyStop'
        ? []
        : live.filter((stop) =>
            stop.bracket
              ? keepsPartials && !stop.position
              : stop.size !== 'whole' && (own === 'wholeStops' || !own.has(stop)),
          );
    return [...kept, { ...bracket, size: 'whole', position: true }];
  };
  let loss = 0;
  let most = 0;
  const stranded = new Set<string>();
  const lotId = (id: string) => (preserveIds ? id : id === trackedId ? 'tracked' : 'other');
  type State = {
    lots: VenueLot[];
    closed: number;
    live: VenueStop[];
    queue: readonly VenueEntry[];
    events: number;
    market: number;
    flattened: boolean;
  };
  const seen = new Map<string, number>();
  const walk = ({ lots, closed: sum, live, queue, events, market, flattened }: State): void => {
    if (
      (lossOnly && (loss === Infinity || (lossLimit !== undefined && loss > lossLimit))) ||
      (trackedId !== undefined && stranded.has('tracked'))
    )
      return;
    if (!flattened && (flattenAfter === 'any' || events === flattenAfter)) {
      const exit = market * (isLong ? 1 - buffer : 1 + buffer);
      const total = lots.reduce(
        (cost, lot) => cost + lot.size * (isLong ? lot.price - exit : exit - lot.price) + fee * lot.size * exit,
        sum,
      );
      walk({
        lots: [],
        closed: total,
        live: live.filter((stop) => !stop.position && !(stop.bracket && dropOnFlat === 'all')),
        queue,
        events: events + 1,
        market,
        flattened: true,
      });
      if (flattenAfter !== 'any') return;
    }
    if (!preserveRows)
      lots = lots.reduce<VenueLot[]>((joined, lot) => {
        const last = joined.at(-1);
        if (last?.id === lot.id && last.price === lot.price) last.size += lot.size;
        else joined.push({ ...lot });
        return joined;
      }, []);
    if (queue.length === 0 && (flattenAfter === undefined || flattenAfter === 'any' || flattened)) {
      // Without future entries, tied stops differ only in exit cost; the more costly exit consumes size first.
      const next = lots.map((lot) => ({ ...lot }));
      const cost = (stop: VenueStop) => stop.exit * (isLong ? fee - 1 : fee + 1);
      const ordered = [...live].sort((a, b) =>
        a.price === b.price ? cost(b) - cost(a) : after(a.price, b.price) ? 1 : -1,
      );
      let total = sum;
      for (const stop of ordered) {
        let left = Math.min(
          stop.size === 'whole' ? Infinity : stop.size,
          next.reduce((held, lot) => held + lot.size, 0),
        );
        total += fee * left * stop.exit;
        while (left > 1e-12 && next.length > 0) {
          const take = Math.min(next[0].size, left);
          total += take * (isLong ? next[0].price - stop.exit : stop.exit - next[0].price);
          next[0].size -= take;
          left -= take;
          if (next[0].size <= 1e-12) next.shift();
        }
      }
      const open = next.filter((lot) => lot.size > 1e-9);
      for (const lot of open) stranded.add(lot.id);
      loss = Math.max(loss, open.length > 0 ? Infinity : total);
      most = Math.max(most, total);
      return;
    }
    // Equal future states share continuations: costs keep the greater realized loss; ID reachability needs one visit.
    const key = JSON.stringify([
      lots,
      live
        .map((stop) =>
          JSON.stringify([stops.indexOf(stop), stop.price, stop.size, stop.exit, stop.bracket, stop.position]),
        )
        .sort(),
      queue.map((entry) => JSON.stringify(entry)).sort(),
      ...(flattenAfter === undefined ? [] : [flattenAfter === 'any' ? flattened : events, market]),
    ]);
    if (seen.has(key) && (trackedId !== undefined || (seen.get(key) as number) >= sum)) return;
    seen.set(key, sum);
    const reached = [...queue.map((entry) => entry.at ?? entry.price), ...live.map((stop) => stop.price)];
    if (reached.length === 0) {
      const open = lots.filter((lot) => lot.size > 1e-9);
      for (const lot of open) stranded.add(lot.id);
      loss = Math.max(loss, open.length > 0 ? Infinity : sum);
      most = Math.max(most, sum);
      return;
    }
    const price = reached.reduce((first, p) => (after(first, p) ? p : first));
    for (const entry of queue) {
      if ((entry.at ?? entry.price) !== price) continue;
      if (cancellable)
        walk({ lots, closed: sum, live, queue: queue.filter((other) => other !== entry), events, market, flattened });
      const sizes =
        partial === undefined || entry.rest || entry.size <= partial + 1e-12
          ? [entry.size]
          : [
              ...new Set([
                partial,
                entry.half ?? Math.max(partial, Math.round(entry.size / 2 / partial) * partial),
                entry.size,
              ]),
            ];
      for (const size of sizes) {
        const left = entry.size - size;
        for (const rest of left > 1e-12 ? [[], [{ ...entry, size: left, rest: true as const }]] : [[]]) {
          for (const [own, keepsPartials] of entry.bracket === undefined
            ? [[mode, false] as const]
            : modesFor(entry.scope).flatMap((own) => placements(live, own))) {
            walk({
              lots: [...lots.map((lot) => ({ ...lot })), { size, price: entry.price, id: entry.id }],
              closed: sum + fee * size * entry.price,
              live: entry.bracket === undefined ? live : bracketOn(live, entry.bracket, size, own, keepsPartials),
              queue: [...queue.filter((other) => other !== entry), ...rest],
              events: events + 1,
              market: price,
              flattened,
            });
          }
        }
      }
    }
    const fired = new Set<string>();
    for (const stop of live) {
      const key = `${stops.indexOf(stop)}:${stop.size}:${stop.exit}:${stop.bracket ?? false}:${stop.position ?? false}`;
      if (stop.price !== price || fired.has(key)) continue;
      fired.add(key);
      const next = lots.map((lot) => ({ ...lot }));
      let left = Math.min(
        stop.size === 'whole' ? Infinity : stop.size,
        next.reduce((total, lot) => total + lot.size, 0),
      );
      let total = sum + fee * left * stop.exit;
      while (left > 1e-12 && next.length > 0) {
        const take = Math.min(next[0].size, left);
        total += take * (isLong ? next[0].price - stop.exit : stop.exit - next[0].price);
        next[0].size -= take;
        left -= take;
        if (next[0].size <= 1e-12) next.shift();
      }
      let rest = live.filter((other) => other !== stop);
      if (next.reduce((total, lot) => total + lot.size, 0) <= 1e-9) {
        rest = rest.filter((other) =>
          other.bracket ? !dropOnFlat || (dropOnFlat === 'brackets' && !other.position) : !other.position,
        );
      }
      walk({ lots: next, closed: total, live: rest, queue, events: events + 1, market: price, flattened });
    }
  };
  const starts = new Set<string>();
  const start = (live: VenueStop[], remaining: typeof brackets): void => {
    if (lossOnly && (loss === Infinity || (lossLimit !== undefined && loss > lossLimit))) return;
    if (remaining.length === 0) {
      const key = JSON.stringify(
        live.map((stop) => [stops.indexOf(stop), stop.price, stop.size, stop.exit, stop.bracket, stop.position]).sort(),
      );
      if (starts.has(key)) return;
      starts.add(key);
      walk({
        lots: held.filter((lot) => lot.size > 0).map((lot) => ({ ...lot, id: lotId(lot.id) })),
        closed,
        live,
        queue: entries.map((entry) => ({ ...entry, id: lotId(entry.id) })),
        events: 0,
        market: referencePrice ?? held[0]?.price ?? 0,
        flattened: false,
      });
      return;
    }
    for (const i of allBracketOrders ? remaining.map((_, i) => i) : [0]) {
      const { price, size, scope } = remaining[i];
      for (const [own, keepsPartials] of modesFor(scope).flatMap((own) => placements(live, own)))
        start(
          bracketOn(live, price, size, own, keepsPartials),
          remaining.filter((_, index) => index !== i),
        );
    }
  };
  start(
    stops.filter((stop) => !stop.position || held.some((lot) => lot.size > 1e-9)),
    brackets,
  );
  return { loss, closed: most, stranded };
};

const walkVenueWithIds = (world: Parameters<typeof walkVenueCore>[0]) => {
  // Preserve the oracle's per-lot cutoff: combining distinct dust lots could move them above 1e-9.
  const tiny = (size: number) => size > 0 && size <= 1e-9;
  const partial = world.partial;
  const dust =
    world.held.some((lot) => tiny(lot.size)) ||
    world.entries.some((entry) => tiny(entry.size)) ||
    (partial !== undefined &&
      (tiny(partial) ||
        world.entries.some((entry) =>
          [partial, Math.max(partial, Math.round(entry.size / 2 / partial) * partial)].some(
            (part) => entry.size - part > 1e-12 && tiny(entry.size - part),
          ),
        )));
  const idsAtPrice = new Map<number, string>();
  const sharedPrice = [...world.held, ...world.entries].some(({ price, id }) => {
    const previous = idsAtPrice.get(price);
    idsAtPrice.set(price, id);
    return previous !== undefined && previous !== id;
  });
  if (dust) return walkVenueCore(world, undefined, true);
  if (!sharedPrice) return walkVenueCore(world, undefined, true, false);
  // Prices and FIFO quantities determine loss; IDs matter only when asking which order can remain open.
  const worst = walkVenueCore(world);
  const stranded = new Set<string>();
  if (worst.loss === Infinity && !world.lossOnly) {
    const ids = new Set([...world.held.map((lot) => lot.id), ...world.entries.map((entry) => entry.id)]);
    for (const id of ids) {
      if (walkVenueCore(world, id).stranded.has('tracked')) stranded.add(id);
    }
  }
  return { ...worst, stranded };
};

const walkVenue = (world: Parameters<typeof walkVenueCore>[0]) => {
  const partial = world.partial ?? 0;
  const unit = partial / 2;
  const sizes = [
    ...world.held.map((lot) => lot.size),
    ...world.entries.map((entry) => entry.size),
    ...(world.brackets ?? []).map((bracket) => bracket.size),
    ...world.stops.flatMap((stop) => (stop.size === 'whole' ? [] : [stop.size])),
  ];
  const units = (size: number) => Math.round(size / unit);
  const integral =
    unit > 1e-9 &&
    sizes.every((size) => {
      const count = size / unit;
      return (
        (size === 0 || size > 1e-9) &&
        Number.isSafeInteger(units(size)) &&
        Math.abs(count - units(size)) <= Number.EPSILON * Math.max(1, Math.abs(count)) * 4
      );
    });
  if (!integral) return walkVenueWithIds(world);
  // Native half-lots make equivalent fill histories share exact quantity keys, without rounding arbitrary sizes.
  const result = walkVenueWithIds({
    ...world,
    partial: 2,
    closed: (world.closed ?? 0) / unit,
    lossLimit: world.lossLimit === undefined ? undefined : world.lossLimit / unit,
    held: world.held.map((lot) => ({ ...lot, size: units(lot.size) })),
    entries: world.entries.map((entry) => ({
      ...entry,
      size: units(entry.size),
      half: units(entry.half ?? Math.max(partial, Math.round(entry.size / 2 / partial) * partial)),
    })),
    brackets: world.brackets?.map((bracket) => ({ ...bracket, size: units(bracket.size) })),
    stops: world.stops.map((stop) => ({ ...stop, size: stop.size === 'whole' ? 'whole' : units(stop.size) })),
  });
  return { ...result, loss: result.loss * unit, closed: result.closed * unit };
};

describe('TEAL-479: confirmed replacements resolve unread entry stops', () => {
  const ACCOUNT = 'confirmed-entry-stop';
  const SYMBOL = 'BTCUSDT';
  const replacement = { scope: 'order' as const, replacesPrevious: true };
  const setup = (side: PositionSide, prior?: number | null) => {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
    const row = limitEntry(side, at(90), 1, { id: 'unknown' });
    const book: EnforcedRiskBook = {
      ...enforcedRiskBook({
        market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.01, price: 0.01 } },
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 100 },
        positions: [openPosition(side, 1, 100)],
        orders: [stopOrder(side, at(80)), row],
        farthestBrackets: {},
      }),
      entryStopReplacementOf: () => replacement,
    };
    const reserved = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 0, hedged: false });
    const state =
      prior === undefined
        ? reserved
        : { ...reserved, sends: reserved.sends.map((held) => ({ ...held, bracketStop: prior })) };
    const pending = reserveAmend(state, {
      amendId: 'add-stop',
      venueOrderId: row.id,
      account: ACCOUNT,
      symbol: SYMBOL,
      side: entrySide,
      leg: 'net',
      price: at(90),
      marketFilled: false,
      nativeFilled: 0,
      nativeRemaining: 1,
      bracketStop: at(85),
    });
    const gated = (ledger: EnforcedRiskReservations, on = book) => withReservations(on, ledger, ACCOUNT, SYMBOL);
    const confirmation = { ...replacement, stop: at(85) };
    return { at, book, row, entrySide, state, pending, gated, confirmation };
  };

  it('the venue oracle cancels position stops, and every bracket only with `all`, when a separate close flattens', () => {
    for (const isLong of [true, false]) {
      const at = (price: number) => (isLong ? price : 200 - price);
      const world: Parameters<typeof walkVenue>[0] = {
        isLong,
        fee: 0,
        buffer: 0,
        referencePrice: 100,
        held: [{ id: 'held', price: 100, size: 1 }],
        stops: [],
        entries: [{ id: 'later', price: at(85), size: 1 }],
        mode: 'wholeStops',
        dropOnFlat: 'brackets',
        flattenAfter: 0,
      };
      expect(walkVenue({ ...world, brackets: [{ price: at(80), size: 1, scope: 'order' }] }).loss).toBe(5);
      // Bybit cancels a Partial bracket with the position too (TEAL-587)
      const partial = { ...world, dropOnFlat: 'all' as const, brackets: [{ price: at(80), size: 1, scope: 'order' as const }] };
      expect(walkVenue(partial).loss).toBe(Infinity);
      expect(walkVenue({ ...partial, stops: [{ price: at(80), exit: at(80), size: 'whole' }] }).loss).toBe(5);
      expect(walkVenue({ ...world, brackets: [{ price: at(80), size: 1, scope: 'position' }] }).loss).toBe(Infinity);
      expect(walkVenue({ ...world, stops: [{ price: at(80), exit: at(80), size: 'whole' }] }).loss).toBe(5);
      expect(
        walkVenue({ ...world, stops: [{ price: at(80), exit: at(80), size: 'whole', position: true }] }).loss,
      ).toBe(Infinity);
    }
  });

  it.each([1_400_001, 21_400_001])(
    'open: confirmed, timed-out and refused unread entry-stop amends count venue truth (seed %i)',
    { timeout: 600_000, meta: { testBudget: { runsEnv: 'ENTRY_STOP_RUNS', reason: 'Full unread entry-stop amendment sweep.' } } },
    (seed) => {
      // 10_000 runs took 103 s on master and 127 s on a loaded PR runner (seed 1400001, TEAL-724).
      // Keep routine CI below about 60 s; ENTRY_STOP_RUNS=40000 retains the full sweep.
      const RUNS = Number(process.env.ENTRY_STOP_RUNS ?? 4_000);
      const stats = {
        allowed: 0,
        refused: 0,
        accepted: 0,
        confirmed: 0,
        timeout: 0,
        rejected: 0,
        revoked: 0,
        opening: 0,
        heard: 0,
        heardConfirmed: 0,
        foldedFirst: 0,
        late: 0,
        lateConfirmed: 0,
      };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(seed + run);
        const pick = (n: number) => Math.floor(random() * n);
        const isLong = random() < 0.5;
        const side = isLong ? LONG : SHORT;
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        const at = (price: number) => (isLong ? price : 200 - price);
        const far = (a: number, b: number) => (isLong ? Math.min(a, b) : Math.max(a, b));
        const fee = 0.0005;
        const buffer = 0.0005;
        const exit = (price: number) => price * (isLong ? 1 - buffer : 1 + buffer);
        const heldSize = (1 + pick(15)) / 10;
        const positionStop = at(80 + pick(19));
        const maxLoss = 10 + pick(91);
        let record = random() < 0.5 ? undefined : at(65 + pick(20));
        const scope = (['order', 'position', 'unknown'] as const)[pick(3)];
        const replacement = { scope, replacesPrevious: random() < 0.8 };
        const entries = Array.from({ length: 1 + pick(2) }, (_, index) => {
          const price = at(90 + pick(9));
          const stop = at(
            Math.min(
              (isLong ? price : 200 - price) - 1,
              Math.max(record === undefined ? 60 : isLong ? record : 200 - record, 60) + pick(20),
            ),
          );
          return {
            id: `entry-${index}`,
            price,
            size: (1 + pick(10)) / 10,
            stop,
            reported: index > 0 && random() < 0.5,
            orderScoped: false,
          };
        });
        const row = entries[0];
        const toStop = at((isLong ? row.price : 200 - row.price) - 1 - pick(30));
        let unabsorbed = 0;
        let heardStop = row.stop;
        let heardOrderScoped = false;
        const book = (): EnforcedRiskBook => ({
          ...enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: fee, precision: { price: 0.01, amount: 0.1 } },
            bufferBps: buffer * 10_000,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: maxLoss },
            positions: [openPosition(side, heldSize, 100)],
            orders: [
              stopOrder(side, positionStop, 0, { id: 'position' }),
              ...entries.map((entry) =>
                limitEntry(side, entry.price, entry.size, {
                  id: entry.id,
                  ...(entry === row ? { filled: unabsorbed, remaining: entry.size - unabsorbed } : {}),
                  ...(entry.reported ? { stopLoss: entry.stop } : {}),
                }),
              ),
            ],
            farthestBrackets: record === undefined ? {} : isLong ? { long: record } : { short: record },
          }),
          entryStopReplacementOf: () => replacement,
        });
        let state = reserveRestingEntries(NO_RESERVATIONS, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
        if (row.size > 0.1 && (isLong ? row.price > positionStop : row.price < positionStop) && random() < 0.3) {
          unabsorbed = Math.min(0.1, row.size / 2);
          state = recordFill(
            state,
            {
              account: ACCOUNT,
              symbol: SYMBOL,
              leg: 'net',
              side: entrySide,
              orderId: row.id,
              nativeSize: unabsorbed,
              price: row.price,
              heardAt: 1,
            },
            isLong ? heldSize : -heldSize,
          );
          stats.heard++;
        }
        const gated = (on = book()) => withReservations(on, state, ACCOUNT, SYMBOL);
        // walkVenue is pure, and most steps ask it about an unchanged world: walk each world once.
        const walked = new Map<string, number>();
        const walkOnce = (world: Parameters<typeof walkVenue>[0]) => {
          const key = JSON.stringify(world);
          let loss = walked.get(key);
          if (loss === undefined) walked.set(key, (loss = walkVenue(world).loss));
          return loss;
        };
        const truthWith = (dropOnFlat: 'brackets' | 'all', opening?: { price: number; size: number; stop: number }) =>
          walkOnce({
            isLong,
            fee,
            buffer,
            referencePrice: 100,
            partial: 0.1,
            mixed: true,
            mode: 'wholeStops',
            dropOnFlat,
            flattenAfter: 'any',
            cancellable: true,
            lossOnly: true,
            held: [
              { id: 'held', price: 100, size: heldSize },
              ...(unabsorbed > 0 ? [{ id: 'heard', price: row.price, size: unabsorbed }] : []),
              ...(opening ? [{ id: 'opening', price: opening.price, size: opening.size }] : []),
            ],
            closed: (opening ? fee * opening.price * opening.size : 0) + fee * unabsorbed * row.price,
            stops: [{ price: positionStop, exit: exit(positionStop), size: 'whole', position: true }],
            brackets: [
              ...(unabsorbed > 0
                ? [{ price: heardStop, size: unabsorbed, ...(heardOrderScoped ? { scope: 'order' as const } : {}) }]
                : []),
              ...(opening ? [{ price: opening.stop, size: opening.size }] : []),
            ],
            entries: entries.map((entry) => ({
              id: entry.id,
              price: entry.price,
              size: entry.size - (entry === row ? unabsorbed : 0),
              bracket: entry.stop,
              ...(entry.orderScoped ? { scope: 'order' as const } : {}),
            })),
          });
        // neither drop world bounds the other: a surviving per-order bracket can cause a later flat (review A of #4302)
        const truth = (opening?: { price: number; size: number; stop: number }) =>
          Math.max(...(['brackets', 'all'] as const).map((dropOnFlat) => truthWith(dropOnFlat, opening)));
        const fail = (message: string) =>
          new Error(
            `seed ${seed} run ${run}: ${message}: ${JSON.stringify({
              isLong,
              heldSize,
              positionStop,
              maxLoss,
              record,
              replacement,
              entries,
              toStop,
              state,
            })}`,
          );
        const checkCount = () => {
          const budget = readEnforcedRiskBudget(gated(), side);
          // An unbounded or unreadable count is never below the venue, so the oracle need not walk.
          if (!budget || !(budget.committedLoss < Infinity)) return;
          const actual = truth();
          if (budget.committedLoss < actual - 1e-5 * (1 + entries.length))
            throw fail(`count ${budget.committedLoss}, venue ${actual}`);
        };
        checkCount();
        const before = gated();
        state = reserveAmend(state, {
          amendId: 'replace',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: row.price,
          marketFilled: false,
          nativeFilled: unabsorbed,
          nativeRemaining: row.size - unabsorbed,
          bracketStop: toStop,
        });
        const after = book();
        if (random() < 0.5) {
          const folded = record === undefined ? toStop : far(record, toStop);
          after.farthestBrackets = isLong ? { long: folded } : { short: folded };
          stats.foldedFirst++;
        }
        const decision = decideEntryStopAmend(before, gated(after), side, { orderId: row.id, toStop });
        if (decision.kind !== 'allow') {
          state = releaseNotSent(state, 'replace');
          stats.refused++;
          continue;
        }
        stats.allowed++;
        if (record !== undefined) record = far(record, toStop);
        // Before an answer the earlier bracket remains venue truth and the ledger must still cover it.
        checkCount();
        const answer = pick(3);
        const confirmed = answer === 0 && scope === 'order' && replacement.replacesPrevious;
        if (answer === 0 || (answer === 1 && random() < 0.5)) {
          row.stop = toStop;
          row.orderScoped = scope === 'order';
          if (scope === 'order' && replacement.replacesPrevious) {
            heardStop = toStop;
            heardOrderScoped = true;
          }
        }
        // a price-unchanged follow-up amend answered first settles the stop amend before its own answer
        const late = answer !== 2 && random() < 0.4;
        if (late) {
          state = reserveAmend(state, {
            amendId: 'follow',
            venueOrderId: row.id,
            account: ACCOUNT,
            symbol: SYMBOL,
            side: entrySide,
            leg: 'net',
            price: row.price,
            marketFilled: false,
            nativeFilled: unabsorbed,
            nativeRemaining: row.size - unabsorbed,
          });
          state = acknowledgeSend(state, 'follow', { readAfter: 2, ...(random() < 0.5 ? { accepted: true } : {}) });
          checkCount();
          stats.late++;
        }
        if (answer === 2) {
          state = releaseNotSent(state, 'replace');
          stats.rejected++;
        } else {
          state = acknowledgeSend(state, 'replace', {
            readAfter: 2,
            ...(answer === 0 ? { accepted: true, confirmedBracket: { ...replacement, stop: toStop } } : {}),
          });
          if (answer === 0) stats.accepted++;
          else stats.timeout++;
          if (confirmed) {
            stats.confirmed++;
            if (unabsorbed > 0) stats.heardConfirmed++;
            if (late) {
              if (state.sends.find((entry) => entry.venueOrderIds.includes(row.id))?.confirmedBracket === undefined)
                throw fail('late accepted confirmation was dropped');
              stats.lateConfirmed++;
            }
          }
        }
        checkCount();
        const opening = {
          side: entrySide,
          legs: [{ price: 100, nativeSize: (1 + pick(5)) / 10, marketFilled: true }],
          attachedStop: at(99),
        };
        const outcome = enforceOpeningRisk(gated(), opening, 'cap');
        if (outcome.send) {
          const fillPrice = 100 * (isLong ? 1 + buffer : 1 - buffer);
          for (const size of [
            ...new Set([Math.min(0.1, outcome.nativeSize), outcome.nativeSize / 2, outcome.nativeSize]),
          ]) {
            const actual = truth({ price: fillPrice, size, stop: opening.attachedStop });
            if (actual > maxLoss + 1e-7) throw fail(`opening ${size} risks ${actual}`);
          }
          stats.opening++;
        }
        if (confirmed && random() < 0.5) {
          state = applyVenueRead(state, ACCOUNT, SYMBOL, {
            issuedAt: 2,
            orders: entries.map((entry) => ({
              id: entry.id,
              side: entrySide,
              status: OrderStatus.Open,
              ...(entry === row ? { stopLoss: undefined } : {}),
            })),
            positions: { net: isLong ? heldSize : -heldSize },
          });
          const held = state.sends.find((entry) => entry.venueOrderIds.includes(row.id));
          if (held?.confirmedBracket !== undefined || !held?.bracketUnread)
            throw fail('explicit no-stop read stayed confirmed');
          stats.revoked++;
        }
      }
      expect(stats.allowed).toBeGreaterThan(RUNS / 5);
      expect(stats.refused).toBeGreaterThan(RUNS / 20);
      for (const key of ['accepted', 'timeout', 'rejected'] as const)
        expect(stats[key], key).toBeGreaterThan(RUNS / 20);
      expect(stats.opening).toBeGreaterThan(RUNS / 100);
      expect(stats.confirmed).toBeGreaterThan(RUNS / 100);
      expect(stats.revoked).toBeGreaterThan(RUNS / 200);
      expect(stats.heard).toBeGreaterThan(RUNS / 10);
      expect(stats.heardConfirmed).toBeGreaterThan(RUNS / 1000);
      expect(stats.foldedFirst).toBeGreaterThan(RUNS / 3);
      expect(stats.late).toBeGreaterThan(RUNS / 20);
      expect(stats.lateConfirmed).toBeGreaterThan(RUNS / 500);
    },
  );

  for (const side of [LONG, SHORT]) {
    it(`${side}: only an accepted, confirmed order-scoped replacement unblocks the side`, () => {
      const { at, state, pending, gated, confirmation } = setup(side);
      expect(readEnforcedRiskBudget(gated(state), side)).toBeNull();
      expect(decideEntryStopAmend(gated(state), gated(pending), side, { orderId: 'unknown', toStop: at(85) })).toEqual({
        kind: 'allow',
      });
      const unconfirmed: ReservationAck[] = [
        { readAfter: 1 },
        { readAfter: 1, accepted: false, confirmedBracket: confirmation },
        { readAfter: 1, accepted: true },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, scope: 'unknown' } },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, scope: 'position' } },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, replacesPrevious: false } },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, stop: at(84) } },
      ];
      for (const ack of unconfirmed) {
        const held = acknowledgeSend(pending, 'add-stop', ack);
        expect(held.sends[0].bracketStop).toBeUndefined();
        expect(readEnforcedRiskBudget(gated(held), side)).toBeNull();
      }
      expect(readEnforcedRiskBudget(gated(releaseNotSent(pending, 'add-stop')), side)).toBeNull();
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 1,
        accepted: true,
        confirmedBracket: confirmation,
      });
      expect(accepted.sends[0].bracketStop).toBe(at(85));
      const budget = readEnforcedRiskBudget(gated(accepted), side);
      expect(budget?.committedLoss).toBeLessThanOrEqual(100);
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);
      expect(enforceOpeningRisk(gated(accepted), market, 'cap').send).toBe(true);
    });

    it(`${side}: missing scope, position scope or surviving earlier stops retain the strict refusal`, () => {
      const { at, book, state, pending, gated } = setup(side);
      for (const capability of [
        undefined,
        { ...replacement, scope: 'position' as const },
        { ...replacement, scope: 'unknown' as const },
        { ...replacement, replacesPrevious: false },
      ]) {
        const on = { ...book, entryStopReplacementOf: () => capability };
        expect(
          decideEntryStopAmend(gated(state, on), gated(pending, on), side, { orderId: 'unknown', toStop: at(85) }),
        ).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
      }
    });

    it(`${side}: a fresh explicit no-stop read revokes confirmation; an unread field does not`, () => {
      const { row, entrySide, pending, gated, confirmation } = setup(side);
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 2,
        accepted: true,
        confirmedBracket: confirmation,
      });
      const venueRow = { id: row.id, status: OrderStatus.Open, side: entrySide };
      const read = (issuedAt: number, reportsNone: boolean) =>
        applyVenueRead(accepted, ACCOUNT, SYMBOL, {
          issuedAt,
          orders: [{ ...venueRow, ...(reportsNone ? { stopLoss: undefined } : {}) }],
          positions: { net: side === LONG ? 1 : -1 },
        });
      expect(readEnforcedRiskBudget(gated(read(1, true)), side)?.committedLoss).toBeLessThanOrEqual(100);
      expect(readEnforcedRiskBudget(gated(read(2, false)), side)?.committedLoss).toBeLessThanOrEqual(100);
      const contradicted = read(2, true);
      expect(contradicted.sends[0].bracketUnread).toBe(true);
      expect(contradicted.sends[0].confirmedBracket).toBeUndefined();
      expect(readEnforcedRiskBudget(gated(contradicted), side)).toBeNull();
    });

    it(`${side}: explicit absence revokes without positions and before an unrelated ack's later cutoff`, () => {
      const { row, entrySide, pending, gated, confirmation } = setup(side);
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 2,
        accepted: true,
        confirmedBracket: confirmation,
      });
      const later = acknowledgeSend(accepted, accepted.sends[0].sendId, { readAfter: 10 });
      expect(later.sends[0].readAfter).toBe(10);
      const absent = { id: row.id, status: OrderStatus.Open, side: entrySide, stopLoss: undefined };
      for (const positions of [{}, { net: null }]) {
        const read = (issuedAt: number) =>
          applyVenueRead(later, ACCOUNT, SYMBOL, { issuedAt, orders: [absent], positions });
        expect(read(1).sends[0].confirmedBracket).toBeDefined();
        const contradicted = read(2);
        expect(contradicted.sends[0].confirmedBracket).toBeUndefined();
        expect(contradicted.sends[0].bracketUnread).toBe(true);
        expect(readEnforcedRiskBudget(gated(contradicted), side)).toBeNull();
      }
    });

    it(`${side}: confirmation also resolves a riding entry while retaining older known brackets`, () => {
      for (const prior of [null, side === LONG ? 70 : 130]) {
        const { at, pending, gated, confirmation } = setup(side, prior);
        const accepted = acknowledgeSend(pending, 'add-stop', {
          readAfter: 1,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(accepted.sends[0].bracketStop).toBe(prior === null ? at(85) : prior);
        expect(accepted.sends[0].knownBrackets).toContain(at(85));
        if (prior !== null) expect(accepted.sends[0].knownBrackets).toContain(prior);
        expect(readEnforcedRiskBudget(gated(accepted), side)?.committedLoss).toBeLessThanOrEqual(100);
      }
    });

    it(`${side}: recovery is bounded by L and the farthest recorded bracket`, () => {
      const { at, book, state, pending, gated } = setup(side);
      const recorded = {
        ...book,
        orders: [...book.orders, limitEntry(side, at(95), 1, { id: 'second' })],
        farthestBrackets: side === LONG ? { long: at(86) } : { short: at(86) },
      };
      expect(
        decideEntryStopAmend(gated(state, recorded), gated(pending, recorded), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const foldedFirst = { ...recorded, farthestBrackets: side === LONG ? { long: at(85) } : { short: at(85) } };
      expect(
        decideEntryStopAmend(gated(state, recorded), gated(pending, foldedFirst), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const smallLimit = {
        ...book,
        policy: { ...book.policy, kind: 'enforced' as const, maxLoss: { kind: 'amount' as const, value: 1 } },
      };
      expect(
        decideEntryStopAmend(gated(state, smallLimit), gated(pending, smallLimit), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const two = {
        ...book,
        orders: [...book.orders, limitEntry(side, at(95), 1, { id: 'second' })],
        farthestBrackets: side === LONG ? { long: at(70) } : { short: at(70) },
      };
      expect(
        decideEntryStopAmend(gated(state, two), gated(pending, two), side, { orderId: 'unknown', toStop: at(85) }),
      ).toEqual({ kind: 'allow' });
      const noRecord = { ...two, farthestBrackets: {} };
      const newlyFolded = { ...noRecord, farthestBrackets: foldedFirst.farthestBrackets };
      expect(
        decideEntryStopAmend(gated(state, noRecord), gated(pending, newlyFolded), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const widerRecord = { ...two, farthestBrackets: side === LONG ? { long: at(40) } : { short: at(40) } };
      expect(
        decideEntryStopAmend(gated(state, two), gated(pending, widerRecord), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
    });

    it(`${side}: an omitted runtime record is handled as unread in admission and advice`, () => {
      const { at, book, state, pending, gated } = setup(side);
      const on = { ...book, farthestBrackets: undefined } as unknown as EnforcedRiskBook;
      expect(
        decideEntryStopAmend(gated(state, on), gated(pending, on), side, { orderId: 'unknown', toStop: at(85) }),
      ).toEqual({ kind: 'allow' });
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);
      expect(enforceOpeningRisk(gated(state, on), market, 'cap').send).toBe(false);
    });

    it(`${side}: replacement resolves only its owned unabsorbed fills, preserving price and size`, () => {
      const { at, book, state, row, entrySide, gated, confirmation } = setup(side);
      const event = {
        account: ACCOUNT,
        symbol: SYMBOL,
        leg: 'net' as const,
        side: entrySide,
        orderId: row.id,
        nativeSize: 0.25,
        price: at(90),
        heardAt: 1,
      };
      const filled = recordFill(state, event, side === LONG ? 1 : -1);
      const on = {
        ...book,
        orders: book.orders.map((order) => (order.id === row.id ? { ...order, filled: 0.25, remaining: 0.75 } : order)),
      };
      const amend = (ledger: EnforcedRiskReservations) =>
        reserveAmend(ledger, {
          amendId: 'fill-stop',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(90),
          nativeFilled: 0.25,
          nativeRemaining: 0.75,
          marketFilled: false,
          bracketStop: at(85),
        });
      const before = gated(filled, on);
      const owned = before.extraEntries?.find((entry) => entry.filled);
      expect(owned).toMatchObject({ nativeSize: 0.25, price: at(90), filled: true });
      if (!owned) throw new Error('expected an unabsorbed fill');
      expect(before.reservationOf?.(owned)?.orderId).toBe(row.id);
      const pendingFill = amend(filled);
      expect(decideEntryStopAmend(before, gated(pendingFill, on), side, { orderId: row.id, toStop: at(85) })).toEqual({
        kind: 'allow',
      });
      const accepted = acknowledgeSend(pendingFill, 'fill-stop', {
        readAfter: 2,
        accepted: true,
        confirmedBracket: confirmation,
      });
      const counted = gated(accepted, on);
      expect(counted.extraEntries?.find((entry) => entry.filled)).toMatchObject({
        nativeSize: 0.25,
        price: at(90),
        filled: true,
        stop: at(85),
      });
      expect(readEnforcedRiskBudget(counted, side)?.committedLoss).toBeLessThanOrEqual(100);
      const unrelated = recordFill(
        filled,
        { ...event, orderId: 'elsewhere', nativeSize: 0.1, price: at(88), heardAt: 2 },
        side === LONG ? 1 : -1,
      );
      expect(
        decideEntryStopAmend(gated(unrelated, on), gated(amend(unrelated), on), side, {
          orderId: row.id,
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
    });

    it(`${side}: confirmation leaves an already known bracket on its existing path`, () => {
      const { at, pending, confirmation } = setup(side, side === LONG ? 70 : 130);
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 1,
        accepted: true,
        confirmedBracket: confirmation,
      });
      expect(accepted.sends[0].bracketStop).toBe(at(70));
      expect(accepted.sends[0].confirmedBracket).toBeUndefined();
    });

    it(`${side}: advice offers only a replacement that the same gate admits`, () => {
      const { book, state, gated } = setup(side);
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);
      const refused = enforceOpeningRisk(gated(state), market, 'cap');
      expect(refused.send).toBe(false);
      if (refused.send || refused.decision.kind !== 'refuse') throw new Error('expected the unread entry refusal');
      const entry = refused.decision.unknownBracketEntries?.[0];
      expect(entry?.addStopAt).toBeDefined();
      if (entry?.addStopAt === undefined) throw new Error('expected an admitted replacement price');
      expect(refused.message).toContain(`Add a stop loss at ${entry?.addStopAt}, or cancel it.`);
      expect(
        decideEntryStopAmend(gated(state), gated(state), side, { orderId: entry?.orderId, toStop: entry.addStopAt }),
      ).toEqual({ kind: 'allow' });
      for (const capability of [
        undefined,
        { ...replacement, scope: 'position' as const },
        { ...replacement, replacesPrevious: false },
      ]) {
        const on = { ...book, entryStopReplacementOf: () => capability };
        const outcome = enforceOpeningRisk(gated(state, on), market, 'cap');
        expect(outcome.send).toBe(false);
        if (outcome.send) throw new Error('expected the unread entry refusal');
        expect(outcome.message).not.toContain('Add a stop loss');
      }
    });

    describe(`${side}: a confirmation answered after a newer amend settled it`, () => {
      const lateSetup = (moveStop?: number) => {
        const base = setup(side);
        const { at, row, entrySide, pending } = base;
        const moved = reserveAmend(pending, {
          amendId: 'move',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(89),
          marketFilled: false,
          nativeFilled: 0,
          nativeRemaining: 1,
          ...(moveStop === undefined ? {} : { bracketStop: moveStop }),
        });
        return { ...base, moved };
      };
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);

      it('resolves the bracket whether the newer answer was accepted or timed out', () => {
        for (const newer of [{ readAfter: 1, accepted: true }, { readAfter: 1 }]) {
          const { at, moved, gated, confirmation } = lateSetup();
          const settled = acknowledgeSend(moved, 'move', newer);
          expect(settled.sends[0].bracketStop).toBeUndefined();
          expect(readEnforcedRiskBudget(gated(settled), side)).toBeNull();
          const late = acknowledgeSend(settled, 'add-stop', {
            readAfter: 2,
            accepted: true,
            confirmedBracket: confirmation,
          });
          expect(late.sends[0].bracketStop).toBe(at(85));
          expect(late.sends[0].confirmedBracket).toEqual({ stop: at(85), readAfter: 2 });
          expect(readEnforcedRiskBudget(gated(late), side)?.committedLoss).toBeLessThanOrEqual(100);
          expect(enforceOpeningRisk(gated(late), market, 'cap').send).toBe(true);
        }
      });

      it('keeps the bracket unknown without exact, accepted, order-scoped replacement evidence', () => {
        const { at, moved, gated, confirmation } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        const unconfirmed: ReservationAck[] = [
          { readAfter: 2 },
          { readAfter: 2, accepted: false, confirmedBracket: confirmation },
          { readAfter: 2, accepted: true },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, scope: 'position' } },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, scope: 'unknown' } },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, replacesPrevious: false } },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, stop: at(84) } },
        ];
        for (const ack of unconfirmed) {
          const held = acknowledgeSend(settled, 'add-stop', ack);
          expect(held.sends[0].bracketStop).toBeUndefined();
          expect(held.sends[0].confirmedBracket).toBeUndefined();
          expect(readEnforcedRiskBudget(gated(held), side)).toBeNull();
          // its answer is final: a second, accepting copy proves nothing more
          const again = acknowledgeSend(held, 'add-stop', {
            readAfter: 3,
            accepted: true,
            confirmedBracket: confirmation,
          });
          expect(again.sends[0].bracketStop).toBeUndefined();
        }
      });

      it('keeps the bracket unknown once a newer amend may have moved the stop', () => {
        const { at, row, entrySide, moved, gated, confirmation } = lateSetup(side === LONG ? 84 : 116);
        const late = (ledger: EnforcedRiskReservations) =>
          acknowledgeSend(ledger, 'add-stop', { readAfter: 3, accepted: true, confirmedBracket: confirmation });
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        expect(readEnforcedRiskBudget(gated(late(settled)), side)).toBeNull();
        const priceOnly = lateSetup();
        const answered = acknowledgeSend(priceOnly.moved, 'move', { readAfter: 1, accepted: true });
        const restopped = reserveAmend(answered, {
          amendId: 'restop',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(89),
          marketFilled: false,
          nativeFilled: 0,
          nativeRemaining: 1,
          bracketStop: at(83),
        });
        const restoppedLate = late(restopped);
        expect(restoppedLate.sends[0].confirmedBracket).toBeUndefined();
        expect(
          readEnforcedRiskBudget(gated(acknowledgeSend(restoppedLate, 'restop', { readAfter: 4 })), side),
        ).toBeNull();
      });

      it('keeps the bracket unknown after a read explicitly shows no stop', () => {
        const { row, entrySide, moved, gated, confirmation } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        const read = applyVenueRead(settled, ACCOUNT, SYMBOL, {
          issuedAt: 1,
          orders: [{ id: row.id, status: OrderStatus.Open, side: entrySide, stopLoss: undefined }],
          positions: { net: side === LONG ? 1 : -1 },
        });
        const late = acknowledgeSend(read, 'add-stop', {
          readAfter: 2,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(late.sends[0].confirmedBracket).toBeUndefined();
        expect(readEnforcedRiskBudget(gated(late), side)).toBeNull();
      });

      it('a refusal reported for it stops a later accepting answer', () => {
        const { moved, gated, confirmation } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        const refused = releaseNotSent(settled, 'add-stop');
        expect(refused.sends[0].lateConfirmable).toBeUndefined();
        const late = acknowledgeSend(refused, 'add-stop', {
          readAfter: 2,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(readEnforcedRiskBudget(gated(late), side)).toBeNull();
      });

      it('keeps the id of a late answer taken', () => {
        const { at, row, entrySide, moved } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        expect(() =>
          reserveAmend(settled, {
            amendId: 'add-stop',
            venueOrderId: row.id,
            account: ACCOUNT,
            symbol: SYMBOL,
            side: entrySide,
            leg: 'net',
            price: at(89),
            marketFilled: false,
            nativeFilled: 0,
            nativeRemaining: 1,
          }),
        ).toThrow(EnforcedRiskReservationError);
      });

      it('a stop removal pending before the settling answer counts as when answered on time', () => {
        const { at, row, entrySide, moved, gated, confirmation } = lateSetup();
        const removing = reserveAmend(moved, {
          amendId: 'remove',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(89),
          marketFilled: false,
          nativeFilled: 0,
          nativeRemaining: 1,
          bracketStop: null,
        });
        const confirm = { readAfter: 2, accepted: true, confirmedBracket: confirmation };
        const late = acknowledgeSend(
          acknowledgeSend(removing, 'move', { readAfter: 1, accepted: true }),
          'add-stop',
          confirm,
        );
        const onTime = acknowledgeSend(acknowledgeSend(removing, 'add-stop', confirm), 'move', {
          readAfter: 1,
          accepted: true,
        });
        const decision = (ledger: EnforcedRiskReservations) => ({
          bracketStop: ledger.sends[0].bracketStop,
          knownBrackets: ledger.sends[0].knownBrackets,
          pending: ledger.sends[0].pendingAmends?.map((a) => a.bracketStop),
          budget: readEnforcedRiskBudget(gated(ledger), side)?.committedLoss ?? null,
          send: enforceOpeningRisk(gated(ledger), market, 'cap').send,
        });
        expect(late.sends[0].bracketStop).toBe(at(85));
        expect(decision(late)).toEqual(decision(onTime));
        const removed = (ledger: EnforcedRiskReservations) =>
          acknowledgeSend(ledger, 'remove', { readAfter: 3, accepted: true });
        expect(removed(late).sends[0].bracketStop).toBeNull();
        expect(decision(removed(late))).toEqual(decision(removed(onTime)));
      });

      it('a timed-out amend answered late stays unknown', () => {
        const { pending, gated, confirmation } = setup(side);
        const timedOut = acknowledgeSend(pending, 'add-stop', { readAfter: 1 });
        const late = acknowledgeSend(timedOut, 'add-stop', {
          readAfter: 2,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(late.sends[0].bracketStop).toBeUndefined();
        expect(readEnforcedRiskBudget(gated(late), side)).toBeNull();
      });
    });
  }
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

describe('reservations: every admitted opening send (§4.4)', () => {
  const ACCOUNT = 'main';
  const SYMBOL = 'BTCUSDT';
  const send = (sendId: string, nativeSize: number, extra: Partial<NewReservation> = {}): NewReservation => ({
    sendId,
    clientIds: [sendId],
    account: ACCOUNT,
    symbol: SYMBOL,
    side: OrderSide.Buy,
    leg: 'net',
    price: 60_000,
    nativeSize,
    marketFilled: true,
    ...extra,
  });
  const sell = (sendId: string, nativeSize: number, extra: Partial<NewReservation> = {}) =>
    send(sendId, nativeSize, { side: OrderSide.Sell, ...extra });
  const reserveAll = (...sends: NewReservation[]) => sends.reduce(reserveSend, NO_RESERVATIONS);
  const restingId = (venueOrderId: string) => restingSendId(ACCOUNT, SYMBOL, venueOrderId);
  const held = (state: EnforcedRiskReservations) => state.sends.map((r) => r.sendId);
  const counted = (state: EnforcedRiskReservations, book = enforcedRiskBook(), side?: OrderSide) =>
    (withReservations(book, state, ACCOUNT, SYMBOL).extraEntries ?? [])
      .filter((entry) => side === undefined || entry.side === side)
      .reduce((total, entry) => total + entry.nativeSize, 0);
  const fill = (orderId: string, nativeSize: number, heardAt = 0, price = 60_000, side = OrderSide.Buy) => ({
    account: ACCOUNT,
    symbol: SYMBOL,
    leg: 'net' as const,
    side,
    nativeSize,
    price,
    // a venue id or a minted client id: the event carries whichever the test names
    orderId,
    clientOrderId: orderId,
    heardAt,
  });
  const read = (issuedAt: number, net: number, orders: ReservationVenueRead['orders'] = []) => ({
    issuedAt,
    orders,
    positions: { net },
  });
  const amendOf = (
    amendId: string,
    price: number,
    nativeRemaining: number,
    extra: Partial<ReservationAmend> = {},
  ): ReservationAmend => ({
    amendId,
    venueOrderId: 'v1',
    account: ACCOUNT,
    symbol: SYMBOL,
    side: OrderSide.Buy,
    leg: 'net',
    price,
    marketFilled: false,
    nativeFilled: 0,
    nativeRemaining,
    ...extra,
  });

  it('a second send reads the first one admitted, before anything shows', () => {
    const state = reserveAll(send('c1', 0.04, { bracketStop: 59_000 }));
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
    // its own heard fill proves it reached the venue: rule 1 cannot release it
    const filled = recordFill(state, fill('c1', 0.01, 1), 0);
    expect(releaseNotSent(filled, 'c1')).toBe(filled);
  });

  it('rule 3: its own fills release it once the position holds them, at their fill price until then', () => {
    let state = reserveAll(send('c1', 0.04));
    state = recordFill(state, fill('c1', 0.03, 1, 60_010), 0.089);
    const entries = withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries;
    expect(entries).toEqual([
      { side: OrderSide.Buy, price: 60_010, nativeSize: 0.03, marketFilled: true, filled: true },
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
    state = recordFill(state, fill('tp', 1, 2, 60_000, OrderSide.Sell), 5);
    // net 5: neither landed, or both did
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 5 })).toBe(state);
    // net 6: c1's fill landed and the close did not, so its journal stays until a frame holds the close
    const landed = absorbFills(state, ACCOUNT, SYMBOL, { net: 6 });
    expect(landed.sends).toEqual([]);
    expect(landed.journals).toEqual([
      {
        account: ACCOUNT,
        symbol: SYMBOL,
        leg: 'net',
        baseline: 6,
        baselineAt: 1,
        fills: [expect.objectContaining({ signedNative: -1 })],
      },
    ]);
    expect(absorbFills(landed, ACCOUNT, SYMBOL, { net: 5 })).toEqual(NO_RESERVATIONS);
    // an unreadable fill size stops absorption until a venue read resyncs the journal
    const blind = recordFill(reserveAll(send('c1', 1)), fill('c1', NaN, 1), 5);
    expect(absorbFills(blind, ACCOUNT, SYMBOL, { net: 6 })).toBe(blind);
  });

  it('rule 4: never on a timer; a venue read issued after readAfter that shows it gone releases it', () => {
    const sent = reserveAll(send('c1', 0.04));
    // in flight: no read can release it
    expect(applyVenueRead(sent, ACCOUNT, SYMBOL, read(1_000_000, 0))).toEqual(sent);
    const acked = acknowledgeSend(sent, 'c1', { venueOrderIds: ['v1'], readAfter: 100 });
    expect(acked.sends[0]).toMatchObject({ clientIds: ['c1'], venueOrderIds: ['v1'], readAfter: 100 });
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

  it('rule 4: a send with no venue id needs no opening order open on its side at all', () => {
    const order = (side: OrderSide, extra: Partial<ReservationVenueRead['orders'][number]> = {}) => ({
      id: 'z',
      status: OrderStatus.Open,
      side,
      ...extra,
    });
    // no id at all, a timeout that holds only its minted client id, or a host's local intent id
    for (const clientIds of [[], ['c1'], ['intent-7']]) {
      const state = acknowledgeSend(reserveAll(send('c1', 0.04, { clientIds })), 'c1', { readAfter: 10 });
      expect(state.sends[0].venueOrderIds).toEqual([]);
      // an opening order on its side may be it, whether or not the read echoes a client id
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [order(OrderSide.Buy)])))).toEqual(['c1']);
      expect(
        held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [order(OrderSide.Buy, { clientOrderId: 'x' })]))),
      ).toEqual(['c1']);
      expect(
        applyVenueRead(
          state,
          ACCOUNT,
          SYMBOL,
          read(10, 0, [order(OrderSide.Sell), order(OrderSide.Buy, { reduceOnly: true })]),
        ),
      ).toEqual(NO_RESERVATIONS);
    }
  });

  it("rule 4: a read without the send's leg in its positions releases nothing", () => {
    let state = acknowledgeSend(reserveAll(send('c1', 1)), 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    state = recordFill(state, fill('c1', 0.5, 2), 0);
    for (const positions of [{}, { net: null }, { long: 1, short: 0 }]) {
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, { issuedAt: 5, orders: [], positions })).toEqual(state);
    }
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

  it('an amend holds the new worst case beside a row that does not show it yet', () => {
    const resting = limitEntry(LONG, 59_500, 0.02, { id: 'v1', clientOrderId: 'c1' });
    const book = enforcedRiskBook({ orders: [resting], plannedStops: { long: 59_000 } });
    const amend = amendOf('a1', 59_800, 0.05);
    // an order no reservation holds: the amend refuses until the host reserves its resting row
    expect(() => reserveAmend(NO_RESERVATIONS, amend)).toThrow(EnforcedRiskReservationError);
    expect(() => reserveAmend(NO_RESERVATIONS, amend)).toThrow('no reservation holds');
    const restingHeld = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 1, hedged: false });
    const fresh = reserveAmend(restingHeld, amend);
    expect(held(fresh)).toEqual([restingId('v1')]);
    // the row may still rest at its old terms: it counts at those, and the amend's worst case beside it, the terms the
    // venue floor's world (the row's) does not hold (TEAL-504)
    const before = withReservations(book, fresh, ACCOUNT, SYMBOL);
    expect(before.orders).toBe(book.orders);
    expect(before.extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_800, nativeSize: 0.05, marketFilled: false, alternateTerms: true },
    ]);
    // a row at the new terms covers only the amend while it is pending: the venue may still hold the old ones
    const shown = enforcedRiskBook({ orders: [{ ...resting, price: 59_800, remaining: 0.05 }] });
    expect(withReservations(shown, fresh, ACCOUNT, SYMBOL).extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_500, nativeSize: 0.02, marketFilled: false, alternateTerms: true },
    ]);
    // once accepted, the row and the reservation count once
    const accepted = acknowledgeSend(fresh, 'a1', { readAfter: 2, accepted: true });
    expect(withReservations(shown, accepted, ACCOUNT, SYMBOL).extraEntries).toEqual([]);
    // refused: the order still rests at its old terms, which stay reserved
    expect(releaseNotSent(fresh, 'a1')).toEqual(restingHeld);
    // its fills heard meanwhile count at their price, and the rest of the old terms beside them
    const filledMeanwhile = releaseNotSent(recordFill(fresh, fill('v1', 0.01, 1, 59_500), 0), 'a1');
    expect(held(filledMeanwhile)).toEqual([restingId('v1')]);
    expect(withReservations(enforcedRiskBook(), filledMeanwhile, ACCOUNT, SYMBOL).extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_500, nativeSize: 0.01, marketFilled: true, filled: true },
      { side: OrderSide.Buy, price: 59_500, nativeSize: 0.01, marketFilled: false },
    ]);
    expect(() => reserveAmend(fresh, amend)).toThrow('already reserved');

    // an order its send still holds: the amend raises that reservation, and a refusal reverts it
    let held1 = reserveAll(send('c1', 0.02, { price: 59_500, marketFilled: false }));
    held1 = acknowledgeSend(held1, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    held1 = recordFill(held1, fill('v1', 0.005, 2, 59_500), 0);
    const raised = reserveAmend(held1, amend);
    expect(held(raised)).toEqual(['c1']);
    expect(raised.sends[0]).toMatchObject({ nativeSize: 0.055, price: 59_800, amended: true });
    expect(releaseNotSent(raised, 'a1')).toEqual(held1);
    // answered: no read can release it until one issued after the amend's own readAfter
    const answered = acknowledgeSend(raised, 'a1', { readAfter: 50 });
    expect(answered.sends[0]).not.toHaveProperty('pendingAmends');
    expect(answered.sends[0]).toMatchObject({ nativeSize: 0.055, price: 59_800, amended: true, readAfter: 50 });
    expect(held(applyVenueRead(answered, ACCOUNT, SYMBOL, read(49, 0.005)))).toEqual(['c1']);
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

  describe('review round 7: the journal baseline never misses a heard fill', () => {
    it('Claude A seed 14820: a close heard before a refusal stays journaled for the next send', () => {
      // one-way, long 2: c0 sells, a reduce-only close is heard, c0 is refused, c1 sells and fills
      let state = reserveAll(sell('c0', 4));
      state = recordFill(state, fill('ro1', 1, 1, 60_000, OrderSide.Sell), 2);
      state = releaseNotSent(state, 'c0');
      state = reserveSend(state, sell('c1', 2));
      state = recordFill(state, fill('ro2', 1, 2, 60_000, OrderSide.Sell), 2);
      state = recordFill(state, fill('c1', 2, 3, 60_000, OrderSide.Sell), 2);
      // the store lands both closes: net 0, which c1's fill alone would explain too
      const landed = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
      expect(held(landed)).toEqual(['c1']);
      // c1's heard 2, and both closes, which the store may not hold yet either
      expect(counted(landed, enforcedRiskBook(), OrderSide.Sell)).toBe(4);
      expect(absorbFills(landed, ACCOUNT, SYMBOL, { net: -2 })).toEqual(NO_RESERVATIONS);
    });

    it('Claude B: a stop fill heard with nothing held is in the next send’s journal', () => {
      const stopped = recordFill(NO_RESERVATIONS, fill('stop', 1, 1, 59_000, OrderSide.Sell), 3);
      // the trader flips inside the position frame's lag
      let state = reserveSend(stopped, sell('c0', 1));
      state = recordFill(state, fill('c0', 1, 2, 60_000, OrderSide.Sell), 3);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 2 }))).toEqual(['c0']);
      // with nothing held the close lands and its journal goes
      expect(absorbFills(stopped, ACCOUNT, SYMBOL, { net: 2 })).toEqual(NO_RESERVATIONS);
    });

    it('Claude A P2: a reduce-only buy closing a short with nothing held never releases a later buy', () => {
      let state = recordFill(NO_RESERVATIONS, fill('ro', 1, 1), -1);
      state = reserveSend(state, send('c1', 1));
      state = recordFill(state, fill('c1', 1, 2), -1);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 0 }))).toEqual(['c1']);
    });

    it('Claude A P1: clearing the last send while the store lags its unheard fill blinds its leg', () => {
      let state = clearReservation(reserveAll(send('c1', 1)), 'c1', 5);
      // what it may have filled unheard keeps counting until a read issued after the Clear holds it
      expect(state).toEqual({
        sends: [],
        journals: [
          {
            account: ACCOUNT,
            symbol: SYMBOL,
            leg: 'net',
            baseline: null,
            baselineAt: 5,
            fills: [{ clearedSide: OrderSide.Buy, signedNative: 1, price: 60_000, heardAt: 5 }],
          },
        ],
      });
      expect(counted(state)).toBe(1);
      state = reserveSend(state, send('c2', 1));
      state = recordFill(state, fill('c2', 1, 6), 0);
      // the store lands c1's fill: it cannot be read as c2's
      expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 })).toBe(state);
      // a read issued after the Clear resyncs it
      state = acknowledgeSend(state, 'c2', { venueOrderIds: ['v2'], readAfter: 7 });
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(7, 2))).toEqual(NO_RESERVATIONS);
    });

    it('Claude A P3 and B N2: a Clear keeps its heard fills journaled and counted until the store holds them', () => {
      let state = reserveAll(send('c1', 1));
      state = recordFill(state, fill('c1', 1, 1, 60_010), 0);
      state = recordFill(state, fill('ro', 1, 2, 60_000, OrderSide.Sell), 0);
      // the venue shows c1 finished; the store holds neither fill yet
      state = clearReservation(state, 'c1', 3);
      expect(state.sends).toEqual([]);
      // the close no reservation holds counts on the side it moves until the store holds it too
      expect(withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries).toEqual([
        { side: OrderSide.Buy, price: 60_010, nativeSize: 1, marketFilled: true, filled: true },
        { side: OrderSide.Sell, price: 60_000, nativeSize: 1, marketFilled: true, filled: true },
      ]);
      // a sell opens next: the store landing only the close cannot read as its fill
      state = reserveSend(state, sell('c2', 1));
      state = recordFill(state, fill('c2', 1, 4, 60_000, OrderSide.Sell), 0);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: -1 }))).toEqual(['c2']);
      state = acknowledgeSend(state, 'c2', { venueOrderIds: ['v2'], readAfter: 5 });
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(5, -1))).toEqual(NO_RESERVATIONS);
    });
  });

  describe('review round 7: a read that cannot resync a leg blinds it', () => {
    it('Claude A P9 (seed 8811): a stale read releasing a send that filled unheard', () => {
      let state = reserveAll(send('c1', 2), send('c2', 3));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 5 });
      // c1 filled 2 unheard; c2's fill of 2 is heard at 12 with the store at 0
      state = recordFill(state, fill('c2', 2, 12), 0);
      // a read issued at 10 lands: c1 is gone, and its positions hold c1's 2
      state = applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 2));
      expect(held(state)).toEqual(['c2']);
      expect(state.journals[0]).toMatchObject({ baseline: null, baselineAt: 12 });
      // the store then shows c1's 2 and c2's unheard 1: c2's heard 2 has not landed
      expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 3 })).toBe(state);
    });

    it('Claude B: a read issued before a heard fill releases its send and leaves the journal blind', () => {
      let state = reserveAll(send('c0', 2), send('c1', 1));
      state = acknowledgeSend(state, 'c0', { venueOrderIds: ['v0'], readAfter: 10 });
      state = recordFill(state, fill('c0', 1, 20), 0);
      state = applyVenueRead(state, ACCOUNT, SYMBOL, read(15, 2));
      expect(held(state)).toEqual(['c1']);
      state = recordFill(state, fill('c1', 1, 21), 2);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 2 }))).toEqual(['c1']);
    });
  });

  describe('review round 7: each amend is held on its own', () => {
    const resting = (sendId: string, nativeSize: number) => {
      const state = reserveAll(send(sendId, nativeSize, { price: 59_500, marketFilled: false }));
      return acknowledgeSend(state, sendId, { venueOrderIds: ['v1'], readAfter: 1 });
    };

    it('Claude B B3: an amend covers fills its row shows that nothing has heard', () => {
      // the venue filled 0.003: the row shows it, the event is unheard and the position still 0
      const state = reserveAmend(resting('c1', 0.004), amendOf('a1', 59_600, 0.004, { nativeFilled: 0.003 }));
      expect(state.sends[0].nativeSize).toBeCloseTo(0.007, 12);
      const row = limitEntry(LONG, 59_600, 0.007, { id: 'v1', clientOrderId: 'c1', remaining: 0.004, filled: 0.003 });
      // pending, a row at the new terms covers only the amend: the old terms' 0.004 still counts beside it
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.007, 12);
      const accepted = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      expect(counted(accepted, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.003, 12);
      // a row still at the old terms counts them, with the old terms' unshown 0.003 and the amend's 0.007
      const stale = { ...row, price: 59_500, remaining: 0.001 };
      expect(counted(state, enforcedRiskBook({ orders: [stale] }))).toBeCloseTo(0.01, 12);
    });

    for (const side of [LONG, SHORT]) {
      it(`${side}: a close by stop names an order with an unanswered amend once, and not while its cancel is in flight`, () => {
        const isLong = side === LONG;
        const m = (x: number) => (isLong ? x : 120_000 - x);
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        const placed = reserveAll(send('c1', 0.004, { side: entrySide, price: m(59_500), marketFilled: false }));
        const acked = acknowledgeSend(placed, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
        // the amend's terms differ from the row's: the venue holds one of them, and the reservation reads both
        const state = reserveAmend(acked, amendOf('a1', m(59_600), 0.004, { side: entrySide }));
        const row = limitEntry(side, m(59_500), 0.004, { id: 'v1', clientOrderId: 'c1' });
        const bookWith = (entry: Order) =>
          withReservations(
            enforcedRiskBook({
              maxLoss: { kind: 'amount', value: 100 },
              positions: [openPosition(side, 0.02, 60_000)],
              orders: [stopOrder(side, m(59_000), 0, { id: 'sl' }), entry],
            }),
            state,
            ACCOUNT,
            SYMBOL,
          );
        // the amend's layer is an entry of its own in the book, with no id
        expect(bookWith(row).extraEntries).toEqual([
          expect.objectContaining({ side: entrySide, price: m(59_600), nativeSize: 0.004 }),
        ]);
        expect(bookWith(row).extraEntries?.[0]).not.toHaveProperty('id');
        const past = {
          orderId: 'sl',
          fromPrice: m(59_000),
          toPrice: m(60_100),
          fromNativeSize: 'whole' as const,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        expect(decideStopEdit(bookWith(row), side, past, 'refuse')).toMatchObject({
          kind: 'allow',
          warning: { entries: [{ orderId: 'v1', side: entrySide, price: m(59_500), nativeSize: 0.004 }] },
        });
        expect(decideStopEdit(bookWith({ ...row, status: OrderStatus.Canceling }), side, past, 'refuse')).toEqual({
          kind: 'allow',
        });
      });
    }

    it('Claude A P4 and P4b: refusing the second drag never releases the placed send or its heard fill', () => {
      let state = recordFill(resting('c1', 0.04), fill('v1', 0.03, 2, 59_500), 0);
      state = reserveAmend(state, amendOf('a1', 59_600, 0.03));
      state = reserveAmend(state, amendOf('a2', 59_700, 0.03));
      state = acknowledgeSend(state, 'a1', { readAfter: 3 });
      state = releaseNotSent(state, 'a2');
      expect(held(state)).toEqual(['c1']);
      expect(state.sends[0]).toMatchObject({ price: 59_600, nativeSize: expect.closeTo(0.06, 12), amended: true });
      expect(state.sends[0]).not.toHaveProperty('pendingAmends');
      expect(state.journals[0].fills).toEqual([{ sendId: 'c1', orderId: 'v1', signedNative: 0.03, price: 59_500, heardAt: 2 }]);
      // the send's own late ack after an amend leaves the amend held
      const late = acknowledgeSend(reserveAmend(resting('c2', 0.02), amendOf('a3', 59_600, 0.03)), 'c2', {
        readAfter: 9,
      });
      expect(late.sends[0].pendingAmends).toHaveLength(1);
      expect(held(releaseNotSent(late, 'a3'))).toEqual(['c2']);
    });

    it('Claude A P4d: a refused first amend and an accepted second count the second', () => {
      let state = reserveAmend(resting('c1', 0.02), amendOf('a1', 59_800, 0.05));
      state = reserveAmend(state, amendOf('a2', 59_900, 0.06));
      state = releaseNotSent(state, 'a1');
      expect(state.sends[0]).toMatchObject({ price: 59_900, nativeSize: 0.06 });
      state = acknowledgeSend(state, 'a2', { readAfter: 4 });
      expect(state.sends[0]).toMatchObject({ price: 59_900, nativeSize: 0.06, amended: true });
      const row = limitEntry(LONG, 59_900, 0.06, { id: 'v1', clientOrderId: 'c1' });
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBe(0);
      // an older amend's late answer changes nothing
      expect(acknowledgeSend(state, 'a1', { readAfter: 9 })).toBe(state);
      expect(releaseNotSent(state, 'a1')).toBe(state);
    });

    it('overlapping amends hold the largest size until answered, and a timeout keeps it', () => {
      let state = reserveAmend(resting('c1', 0.02), amendOf('a1', 59_600, 0.06));
      state = reserveAmend(state, amendOf('a2', 59_700, 0.03));
      expect(state.sends[0]).toMatchObject({ price: 59_700, nativeSize: 0.06 });
      // a2's answer settles a1 too; either may have timed out unapplied, so 0.06 stays
      state = acknowledgeSend(state, 'a2', { readAfter: 5 });
      expect(state.sends[0]).toMatchObject({ price: 59_700, nativeSize: 0.06, amended: true });
      expect(state.sends[0]).not.toHaveProperty('pendingAmends');
      // accepted, the venue holds a2's terms alone
      const accepted = reserveAmend(resting('c1', 0.02), amendOf('a1', 59_600, 0.06));
      const both = acknowledgeSend(reserveAmend(accepted, amendOf('a2', 59_700, 0.03)), 'a2', {
        readAfter: 5,
        accepted: true,
      });
      expect(both.sends[0]).toMatchObject({ price: 59_700, nativeSize: 0.03, amended: true });
    });

    it('Claude A B4: an amend sent before the ack binds the venue id finds its send by client id', () => {
      // c1 is unacked; the venue filled 0.03 unheard, and its row (v1, c1) shows the amend's 0.05 left
      const unacked = reserveAll(send('c1', 0.04, { price: 59_500, marketFilled: false }));
      const state = reserveAmend(unacked, amendOf('a1', 59_800, 0.05, { clientOrderId: 'c1', nativeFilled: 0.03 }));
      expect(held(state)).toEqual(['c1']);
      expect(state.sends[0]).toMatchObject({
        clientIds: ['c1'],
        venueOrderIds: ['v1'],
        nativeSize: expect.closeTo(0.08, 12),
      });
      const row = limitEntry(LONG, 59_800, 0.08, { id: 'v1', clientOrderId: 'c1', remaining: 0.05, filled: 0.03 });
      // pending, the send's own 0.04 still counts beside the row at the amend's terms
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.07, 12);
      const accepted = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      expect(counted(accepted, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.03, 12);
      // a row without its client id cannot find its send: it reserves on its own, and the row deduplicates only one
      const bare = limitEntry(LONG, 59_500, 0.04, { id: 'v1', remaining: 0.01, filled: 0.03 });
      const lost = amendOf('a1', 59_800, 0.05, { nativeFilled: 0.03 });
      expect(() => reserveAmend(unacked, lost)).toThrow('reserve its resting row first');
      const split = reserveAmend(
        reserveRestingEntries(unacked, enforcedRiskBook({ orders: [bare] }), ACCOUNT, SYMBOL, { at: 1, hedged: false }),
        lost,
      );
      expect(held(split)).toEqual(['c1', restingId('v1')]);
      const shownBare = { ...bare, price: 59_800, remaining: 0.05, amount: 0.08 };
      expect(counted(split, enforcedRiskBook({ orders: [shownBare] }))).toBeGreaterThanOrEqual(0.04 + 0.03 - 1e-12);
    });
  });

  describe('review round 8', () => {
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    const lossOf = (state: EnforcedRiskReservations, orders: Order[] = [], net = 0) =>
      readEnforcedRiskBudget(
        withReservations(
          enforcedRiskBook({
            orders: [STOP, ...orders],
            positions: net > 0 ? [openPosition(LONG, net, 60_000)] : [],
            farthestBrackets: { long: 59_000 },
          }),
          state,
          ACCOUNT,
          SYMBOL,
        ),
        LONG,
      )?.committedLoss ?? NaN;
    // what the venue holds: 0.03 filled at 59,900 and 0.01 resting at 59,100
    const trueLoss = readEnforcedRiskBudget(
      enforcedRiskBook({
        orders: [STOP, limitEntry(LONG, 59_100, 0.01)],
        positions: [openPosition(LONG, 0.03, 59_900)],
        farthestBrackets: { long: 59_000 },
      }),
      LONG,
    )?.committedLoss as number;

    it('Claude A PA: lots filled unheard before a drag toward the stop keep their old price', () => {
      expect(trueLoss).toBeCloseTo(30.65, 1);
      let state = reserveAll(send('c1', 0.04, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      // the venue filled 0.03: the row shows it, the event is unheard and the position still flat
      state = reserveAmend(state, amendOf('a1', 59_100, 0.01, { nativeFilled: 0.03 }));
      const newRow = limitEntry(LONG, 59_100, 0.04, { id: 'v1', remaining: 0.01, filled: 0.03 });
      const oldRow = limitEntry(LONG, 59_900, 0.04, { id: 'v1', remaining: 0.01, filled: 0.03 });
      // pending, with the row at the new terms, the old ones or none
      for (const rows of [[newRow], [oldRow], []]) expect(lossOf(state, rows)).toBeGreaterThanOrEqual(trueLoss - 1e-9);
      // accepted (the bug committed 7.54) or timed out
      for (const accepted of [true, false]) {
        const settled = acknowledgeSend(state, 'a1', { readAfter: 2, accepted });
        expect(settled.sends[0].priorFill).toEqual({ price: 59_900, marketFilled: false });
        for (const rows of [[newRow], []]) expect(lossOf(settled, rows)).toBeGreaterThanOrEqual(trueLoss - 1e-9);
      }
      // heard, those fills count at their own price; the row still prices at the old terms, since a stale one
      // may hold more lots filled under them, until a read issued after the answer shows the position
      const accepted = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      const heard = recordFill(accepted, fill('v1', 0.03, 3, 59_900), 0);
      expect(lossOf(heard, [newRow])).toBeGreaterThanOrEqual(trueLoss - 1e-9);
      expect(lossOf(applyVenueRead(heard, ACCOUNT, SYMBOL, read(1, 0)), [newRow])).toBeGreaterThan(trueLoss + 3);
      // the read holds the fills: the drag frees what it should
      const shown = applyVenueRead(
        heard,
        ACCOUNT,
        SYMBOL,
        read(3, 0.03, [{ id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy }]),
      );
      expect(shown.sends[0]).not.toHaveProperty('priorFill');
      // the store's 0.03 sits at the fixture's 60,000 entry, 3 more than the true 59,900
      expect(lossOf(shown, [newRow], 0.03)).toBeLessThan(lossOf(heard, [newRow]) - 5);
      expect(lossOf(shown, [newRow], 0.03)).toBeGreaterThanOrEqual(trueLoss - 1e-9);
    });

    it('Claude A PB: a refused amend of an order reserved at its own gate keeps its old terms', () => {
      const v9 = limitEntry(LONG, 59_500, 0.02, { id: 'v9' });
      let state = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [v9] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: false,
      });
      state = reserveAmend(state, amendOf('a1', 59_600, 0.02, { venueOrderId: 'v9' }));
      state = reserveSend(state, send('c2', 0.02));
      state = acknowledgeSend(state, 'c2', { venueOrderIds: ['v2'], readAfter: 2 });
      // v9 fills unheard; the amend is refused ("already filled")
      state = releaseNotSent(state, 'a1');
      expect(held(state)).toEqual([restingId('v9'), 'c2']);
      // c2's fill is heard with the store flat, then a frame lands v9's 0.02 only
      state = recordFill(state, fill('v2', 0.02, 3), 0);
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.02 });
      expect(held(state)).toEqual([restingId('v9'), 'c2']);
      // the venue holds 0.04: the store's 0.02 and what is reserved cover it
      expect(0.02 + counted(state)).toBeGreaterThanOrEqual(0.04 - 1e-12);
    });

    it('Claude A: a shrinking amend whose order fills at its old size first still counts the old size', () => {
      const v9 = limitEntry(LONG, 59_500, 0.004, { id: 'v9' });
      const start = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [v9] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: false,
      });
      const amended = reserveAmend(start, amendOf('a1', 59_500, 0.001, { venueOrderId: 'v9' }));
      // the order fills all 0.004 at its old terms, unheard, and its row leaves
      for (const settle of [
        (s: EnforcedRiskReservations) => releaseNotSent(s, 'a1'),
        (s: EnforcedRiskReservations) => acknowledgeSend(s, 'a1', { readAfter: 2 }),
      ]) {
        expect(counted(amended)).toBeGreaterThanOrEqual(0.004);
        expect(counted(settle(amended))).toBeCloseTo(0.004, 12);
      }
    });

    it('Claude B N1: a resting row ahead of the position counts what it shows filled until a read confirms it', () => {
      const row = limitEntry(LONG, 59_500, 0.01, { id: 'v7', remaining: 0.006, filled: 0.004 });
      const book = enforcedRiskBook({ orders: [row] });
      let state = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 1, hedged: false });
      // the store is flat: the venue holds 0.004 and may fill 0.006 more
      expect(counted(state, book)).toBeCloseTo(0.004, 12);
      expect(counted(state)).toBeCloseTo(0.01, 12);
      // the earlier fill is heard late and is credited to it: still 0.01 with the row gone
      state = recordFill(state, fill('v7', 0.004, 2, 59_500), 0);
      expect(counted(state)).toBeCloseTo(0.01, 12);
      // the store lands it, but the remaining's unheard fills could explain that move too: it stays a heard lot
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.004 });
      expect(0.004 + counted(state)).toBeGreaterThanOrEqual(0.01 - 1e-12);
      // a read issued after it was reserved holds those fills: the remaining 0.006 still counts
      const open = { id: 'v7', status: OrderStatus.Open, side: OrderSide.Buy };
      state = applyVenueRead(state, ACCOUNT, SYMBOL, read(3, 0.004, [open]));
      expect(state.sends[0]).not.toHaveProperty('filledUnconfirmed');
      expect(counted(state)).toBeCloseTo(0.006, 12);
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBe(0);
    });

    it('Claude B N2: a Clear counts its own unheard fill until a read issued after it resyncs the leg', () => {
      let state = reserveAll(send('c1', 0.02, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = recordFill(state, fill('v1', 0.005, 2, 59_900), 0);
      state = clearReservation(state, 'c1', 3);
      expect(state.sends).toEqual([]);
      expect(counted(state)).toBeCloseTo(0.02, 12);
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(2, 0.02))).toEqual(state);
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(3, 0.02))).toEqual(NO_RESERVATIONS);
    });
  });

  describe('NX design review', () => {
    const thrown = (run: () => unknown) => {
      try {
        run();
      } catch (error) {
        return error;
      }
      return undefined;
    };

    it('a fill heard while idle, then a send, then a frame holding only the idle fill: the send is not absorbed', () => {
      let state = recordFill(NO_RESERVATIONS, fill('other-device', 1, 1), 0);
      state = reserveSend(state, send('c1', 1));
      state = recordFill(state, fill('c1', 1, 2), 0);
      const framed = absorbFills(state, ACCOUNT, SYMBOL, { net: 1 });
      expect(held(framed)).toEqual(['c1']);
      // either fill may be the one the frame holds, so both still count
      expect(counted(framed)).toBe(2);
    });

    it('only venue ids prove an order absent: a local intent id never does', () => {
      // the host keeps its own order-intent id beside the client order id; the venue returns neither as `id`
      const state = acknowledgeSend(reserveAll(send('c1', 0.04, { clientIds: ['intent-7', 'c1'] })), 'c1', {
        readAfter: 10,
      });
      const live = { id: 'v9', status: OrderStatus.Open, side: OrderSide.Buy };
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [live])))).toEqual(['c1']);
      // its venue id bound, a read without that id or its client id proves it gone, whatever else is open
      const bound = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 10 });
      expect(applyVenueRead(bound, ACCOUNT, SYMBOL, read(10, 0, [live]))).toEqual(NO_RESERVATIONS);
      expect(held(applyVenueRead(bound, ACCOUNT, SYMBOL, read(10, 0, [{ ...live, clientOrderId: 'c1' }])))).toEqual([
        'c1',
      ]);
      // a client id is never read as a venue id
      expect(held(applyVenueRead(bound, ACCOUNT, SYMBOL, read(10, 0, [{ ...live, id: 'c1' }])))).toEqual([]);
    });

    it('a resting entry nobody reserved is reserved at the first gate, and only its own evidence releases it', () => {
      const other = limitEntry(LONG, 59_500, 0.05, { id: 'v7', clientOrderId: 'web-3', remaining: 0.03, filled: 0.02 });
      const mine = limitEntry(LONG, 59_400, 0.01, { id: 'v8', clientOrderId: 'c1' });
      const ghost = limitEntry(LONG, 59_300, 0.01, { id: 'ghost-c2', status: OrderStatus.Creating });
      const close = limitEntry(SHORT, 60_500, 0.02, { id: 'v9', reduceOnly: true });
      const ask = limitEntry(SHORT, 60_600, 0.02, { id: 'v10' });
      const book = enforcedRiskBook({ orders: [other, mine, ghost, close, ask] });
      const mineHeld = reserveAll(send('c1', 0.01, { price: 59_400, marketFilled: false }));
      const state = reserveRestingEntries(mineHeld, book, ACCOUNT, SYMBOL, { at: 5, hedged: false });
      expect(held(state)).toEqual(['c1', restingId('v7'), restingId('v10')]);
      expect(state.sends[1]).toEqual({
        sendId: restingId('v7'),
        venueOrderIds: ['v7'],
        clientIds: ['web-3'],
        account: ACCOUNT,
        symbol: SYMBOL,
        side: OrderSide.Buy,
        leg: 'net',
        price: 59_500,
        nativeSize: 0.03,
        marketFilled: false,
        readAfter: 5,
        absorbedNative: 0,
        filledBeforeReserved: expect.closeTo(0.02, 12),
        filledUnconfirmed: true,
        restsUnfilled: true,
      });
      expect(state.sends[2]).toMatchObject({ side: OrderSide.Sell, leg: 'net', nativeSize: 0.02 });
      expect(state.sends[2]).not.toHaveProperty('filledUnconfirmed');
      expect(reserveRestingEntries(state, book, ACCOUNT, SYMBOL, { at: 6, hedged: false })).toBe(state);
      // its row deduplicates its remaining; what the row shows filled counts until a read confirms the position
      // holds it, and once the row leaves before the position moves, all of it still counts
      expect(counted(state, book)).toBeCloseTo(0.02, 12);
      expect(counted(state, enforcedRiskBook({ orders: [mine] }), OrderSide.Buy)).toBeCloseTo(0.05, 12);
      const live = [other, mine, ask].map(({ id, clientOrderId, side }) => ({
        id,
        clientOrderId,
        side,
        status: OrderStatus.Open,
      }));
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(4, 0, live))).toEqual(state);
      const confirmed = applyVenueRead(state, ACCOUNT, SYMBOL, read(5, 0.02, live));
      expect(held(confirmed)).toEqual(held(state));
      expect(confirmed.sends[1]).not.toHaveProperty('filledUnconfirmed');
      expect(counted(confirmed, book)).toBe(0);
      expect(counted(confirmed, enforcedRiskBook({ orders: [mine] }), OrderSide.Buy)).toBeCloseTo(0.03, 12);
      // its fills by venue id release it once the position holds them, and once the earlier fills are confirmed
      const fillV7 = (from: EnforcedRiskReservations) =>
        absorbFills(recordFill(from, fill('v7', 0.03, 7, 59_500), 0.02), ACCOUNT, SYMBOL, { net: 0.05 });
      expect(held(fillV7(confirmed))).toEqual(['c1', restingId('v10')]);
      expect(held(fillV7(state))).toEqual(held(state));
      // a read issued once it was reserved, without its venue id, releases it; an older one cannot
      const open = { id: 'v8', clientOrderId: 'c1', status: OrderStatus.Open, side: OrderSide.Buy };
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(4, 0, [open])))).toEqual(held(state));
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(5, 0, [open])))).toEqual(['c1']);
      expect(held(clearReservation(state, restingId('v7'), 6))).toEqual(['c1', restingId('v10')]);
      // an amend of it counts only what it filled since it was reserved, as the row shows
      const amended = reserveAmend(state, amendOf('a1', 59_600, 0.03, { venueOrderId: 'v7', nativeFilled: 0.03 }));
      expect(amended.sends[1].nativeSize).toBeCloseTo(0.04, 12);
      // in hedge mode a resting sell reserves on the short leg
      const hedged = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [ask] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: true,
      });
      expect(hedged.sends[0].leg).toBe('short');
    });

    it('hedge mode: a send that closes its leg cannot reserve, reduce-only or not', () => {
      for (const closer of [sell('c1', 1, { leg: 'long' }), send('c2', 1, { leg: 'short' })]) {
        const error = thrown(() => reserveSend(NO_RESERVATIONS, closer));
        expect(error).toBeInstanceOf(EnforcedRiskReservationError);
        expect(error).toMatchObject({ code: 'hedgeCloser' });
      }
      expect(
        thrown(() => reserveAmend(NO_RESERVATIONS, amendOf('a1', 60_100, 1, { side: OrderSide.Sell, leg: 'long' }))),
      ).toMatchObject({ code: 'hedgeCloser' });
      expect(thrown(() => reserveAll(send('c1', 1), send('c1', 1)))).toMatchObject({ code: 'alreadyReserved' });
      // openings on their own legs, and one-way sends of either side, reserve
      const state = reserveAll(send('c3', 1, { leg: 'long' }), sell('c4', 1, { leg: 'short' }), sell('c5', 1));
      expect(held(state)).toEqual(['c3', 'c4', 'c5']);
    });
  });

  describe('review round 10', () => {
    const longStop = () => stopOrder(LONG, 59_000, 0, { id: 'stop-long' });
    const gate = (
      state: EnforcedRiskReservations,
      book: EnforcedRiskBook,
      candidate: Parameters<typeof enforceOpeningRisk>[1],
      mode: 'cap' | 'refuse',
    ) => enforceOpeningRisk(withReservations(book, state, ACCOUNT, SYMBOL), candidate, mode);
    /** A long entry's loss at its own bracket, linear, fee 0.05% and buffer 5 bps as in the fixtures. */
    const lossAtBracket = (price: number, size: number, bracket: number) => {
      const exit = bracket * (1 - 0.0005);
      return size * (price - exit) + 0.0005 * size * (price + exit);
    };

    it('NX doc review F1: a double-tapped plain sell never opens an unstopped short', () => {
      const book = enforcedRiskBook({ positions: [openPosition(LONG, 1, 60_000)], orders: [longStop()] });
      const tap = marketSell(60_000, 1);
      let state = NO_RESERVATIONS;
      // credited in full, it goes reduce-only: whatever closes the long first, it cannot open
      expect(gate(state, book, tap, 'cap')).toMatchObject({
        send: true,
        nativeSize: 1,
        capped: false,
        sends: [{ nativeSize: 1, reduceOnly: true, reserve: 'close' }],
        decision: { kind: 'allow', why: 'reducing' },
      });
      state = reserveSend(state, sell('c1', 1, { closeOnly: true }));
      // the first sell may close the whole long first: the second would open a short with no stop
      for (const mode of ['cap', 'refuse'] as const) {
        expect(gate(state, book, tap, mode)).toMatchObject({
          send: false,
          decision: { kind: 'refuse', reason: 'noStop', reducingSize: 0 },
        });
      }
      // with a planned stop for the short, the second is an opening priced as if from flat: capped to what fits
      const planned = { ...book, plannedStops: { short: 61_000 } };
      expect(gate(state, planned, tap, 'cap')).toMatchObject({
        send: true,
        nativeSize: 0.089,
        sends: [{ nativeSize: 0.089, reduceOnly: false, reserve: 'send', bracketStop: 61_000 }],
        decision: { kind: 'cap', reducingSize: 0 },
      });
      // its fill heard before the store holds it still takes the credit
      state = recordFill(state, fill('c1', 1, 1, 60_000, OrderSide.Sell), 1);
      expect(gate(state, book, tap, 'cap').send).toBe(false);
      // once the store holds it the trade is flat, and a sell is an opening like any other
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
      expect(state).toEqual(NO_RESERVATIONS);
      expect(gate(state, enforcedRiskBook({ orders: [longStop()] }), tap, 'cap')).toMatchObject({
        send: false,
        decision: { reason: 'noStop' },
      });
    });

    it('a reduce-only close in flight takes the closing credit a plain order would get, and opens nothing', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 1, 60_000)],
        orders: [longStop()],
        plannedStops: { short: 61_000 },
      });
      const close = marketSell(60_000, 1, { reduceOnly: true });
      expect(gate(NO_RESERVATIONS, book, close, 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, reduceOnly: true, reserve: 'close' }],
      });
      // a resting take profit or a stop executes only once price reaches it: not a pending close
      expect(
        gate(NO_RESERVATIONS, book, { ...close, legs: [{ price: 60_500, nativeSize: 1, marketFilled: false }] }, 'cap'),
      ).toMatchObject({ send: true, sends: [{ nativeSize: 1, reduceOnly: true }] });
      expect(
        gate(NO_RESERVATIONS, book, { ...close, legs: [{ price: 60_500, nativeSize: 1, marketFilled: false }] }, 'cap'),
      ).not.toHaveProperty('sends.0.reserve');
      let state = reserveSend(NO_RESERVATIONS, sell('r1', 1, { closeOnly: true }));
      // the close may take the whole long first: a plain sell is all opening, and only 0.089 fits its stop
      expect(gate(state, book, marketSell(60_000, 1), 'cap')).toMatchObject({
        send: true,
        nativeSize: 0.089,
        decision: { kind: 'cap', reducingSize: 0, openingSize: 1 },
      });
      // the walk never prices it: the short side's budget is untouched
      expect(readEnforcedRiskBudget(withReservations(book, state, ACCOUNT, SYMBOL), SHORT)?.committedLoss).toBe(0);
      expect(gate(state, book, close, 'refuse')).toMatchObject({ send: true, nativeSize: 1 });
      // its own evidence releases it, like any send
      state = acknowledgeSend(state, 'r1', { venueOrderIds: ['vr1'], readAfter: 2 });
      state = recordFill(state, fill('vr1', 1, 1, 60_000, OrderSide.Sell), 1);
      expect(
        applyVenueRead(
          state,
          ACCOUNT,
          SYMBOL,
          read(2, 0, [{ id: 'stop-long', status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true }]),
        ),
      ).toEqual(NO_RESERVATIONS);
      // without a venue id, any reduce-only order open on its side may be it
      const timedOut = acknowledgeSend(reserveSend(NO_RESERVATIONS, sell('r2', 1, { closeOnly: true })), 'r2', {
        readAfter: 2,
      });
      expect(
        held(
          applyVenueRead(
            timedOut,
            ACCOUNT,
            SYMBOL,
            read(2, 1, [{ id: 'stop-long', status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true }]),
          ),
        ),
      ).toEqual(['r2']);
    });

    it('hedge mode: a closer on its leg cannot open the other leg, so two of them open nothing', () => {
      const hedged = { positionMode: PositionMode.Hedged };
      const book = enforcedRiskBook({ positions: [openPosition(LONG, 1, 60_000, LINEAR_BTCUSDT, hedged)] });
      const closer = marketSell(60_000, 1, { positionSide: LONG });
      for (const mode of ['cap', 'refuse'] as const) {
        const outcome = gate(NO_RESERVATIONS, book, closer, mode);
        expect(outcome).toMatchObject({
          send: true,
          nativeSize: 1,
          decision: { why: 'reducing' },
          sends: [{ nativeSize: 1, reduceOnly: false }],
        });
        expect(outcome).not.toHaveProperty('sends.0.reserve');
      }
      expect(() => reserveSend(NO_RESERVATIONS, sell('h1', 1, { leg: 'long' }))).toThrow(
        expect.objectContaining({ code: 'hedgeCloser' }),
      );
      // without its leg named, the venue opens the short leg with it: an opening like any other
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 1), 'cap')).toMatchObject({
        send: false,
        decision: { reason: 'noStop' },
      });
    });

    it("NX doc review F2: tightening the planned stop frees nothing a resting entry's bracket still uses", () => {
      const flat = (long: number, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({ plannedStops: { long }, ...extra });
      const first = decide(flat(59_000), limitBuy(59_950, 1));
      if (first.kind !== 'cap') throw new Error(`expected a cap, got ${first.kind}`);
      const size = first.availableSize;
      const used = lossAtBracket(59_950, size, 59_000);
      expect(used).toBeLessThanOrEqual(100);
      expect(used).toBeGreaterThan(99);
      const state = reserveSend(
        NO_RESERVATIONS,
        send('c1', size, { price: 59_950, marketFilled: false, bracketStop: 59_000 }),
      );
      const row = (extra: Partial<Order> = {}) =>
        limitEntry(LONG, 59_950, size, { id: 'v1', clientOrderId: 'c1', ...extra });
      // the trader drags the planned stop to 59,900; the first entry still prices at its 59,000 bracket
      const books = {
        reserved: withReservations(flat(59_900), state, ACCOUNT, SYMBOL),
        'its row, deduplicated': withReservations(flat(59_900, { orders: [row()] }), state, ACCOUNT, SYMBOL),
        'a row carrying its stop, after a reload': withReservations(
          flat(59_900, { orders: [row({ stopLoss: 59_000 })] }),
          reserveRestingEntries(
            NO_RESERVATIONS,
            flat(59_900, { orders: [row({ stopLoss: 59_000 })] }),
            ACCOUNT,
            SYMBOL,
            {
              at: 1,
              hedged: false,
            },
          ),
          ACCOUNT,
          SYMBOL,
        ),
        'a row without one, after a reload': withReservations(
          flat(59_900, { orders: [row()], farthestBrackets: { long: 59_000 } }),
          reserveRestingEntries(NO_RESERVATIONS, flat(59_900, { orders: [row()] }), ACCOUNT, SYMBOL, {
            at: 1,
            hedged: false,
          }),
          ACCOUNT,
          SYMBOL,
        ),
      };
      for (const [name, book] of Object.entries(books)) {
        if (name === 'a row without one, after a reload') {
          expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBe(Infinity);
          expect(decide(book, limitBuy(59_950, 1))).toMatchObject({ reason: 'beyondLastStop' });
          continue;
        }
        expect(readEnforcedRiskBudget(book, LONG)?.committedLoss, name).toBeCloseTo(used, 4);
        const second = decide(book, limitBuy(59_950, 1));
        const admitted = second.kind === 'cap' ? second.availableSize : second.kind === 'fits' ? 1 : 0;
        expect(used + lossAtBracket(59_950, admitted, 59_900), name).toBeLessThanOrEqual(100 + 1e-9);
      }
      // moving the planned stop farther prices the entry there: over-risked until it is moved back
      const farther = readEnforcedRiskBudget(withReservations(flat(58_500), state, ACCOUNT, SYMBOL), LONG);
      expect(farther?.overBy).toBeGreaterThan(0);
      // a later entry sent with the tighter bracket prices at the first entry's (round 13): a venue may apply
      // whichever bracket fills last to the whole position
      const both = reserveSend(state, send('c2', 0.01, { price: 59_950, marketFilled: false, bracketStop: 59_900 }));
      expect(
        readEnforcedRiskBudget(withReservations(flat(59_900), both, ACCOUNT, SYMBOL), LONG)?.committedLoss,
      ).toBeCloseTo(used + lossAtBracket(59_950, 0.01, 59_000), 4);
    });

    it('review A N1: a fill of an order placed elsewhere counts once heard, until the store holds it', () => {
      // flat with a stop at 59,000; another device's buy limit fills 0.04 @ 59,900 and its row leaves
      const stop = stopOrder(LONG, 59_000, 0);
      const truth = enforcedRiskBook({ positions: [openPosition(LONG, 0.04, 59_900)], orders: [stop] });
      const trueLoss = readEnforcedRiskBudget(truth, LONG)?.committedLoss ?? NaN;
      expect(trueLoss).toBeGreaterThan(38);
      let state = recordFill(NO_RESERVATIONS, { ...fill('elsewhere', 0.04, 1, 59_900), clientOrderId: undefined }, 0);
      // its stop is unknown: the record holds the planned stop
      const record = { long: 59_000 };
      const book = withReservations(
        enforcedRiskBook({ orders: [stop], farthestBrackets: record }),
        state,
        ACCOUNT,
        SYMBOL,
      );
      expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeGreaterThanOrEqual(trueLoss);
      // a cap-mode buy is admitted only within what is left
      const capped = decide(book, marketBuy(60_000, 1));
      if (capped.kind !== 'cap') throw new Error(`expected a cap, got ${capped.kind}`);
      const after = enforcedRiskBook({
        positions: [openPosition(LONG, 0.04, 59_900)],
        orders: [stop],
        farthestBrackets: record,
        extraEntries: [{ side: OrderSide.Buy, price: 60_000, nativeSize: capped.availableSize, marketFilled: true }],
      });
      expect(readEnforcedRiskBudget(after, LONG)?.committedLoss).toBeLessThanOrEqual(100);
      // once the store holds it, it counts through the position alone
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.04 });
      expect(state).toEqual(NO_RESERVATIONS);
    });

    it('never opens more than the gate admitted: closers racing stops, take profits and closes, in any venue order', () => {
      // One-way, long 1-4 lots with a whole-position stop and maybe a sized reduce-only take profit, a short
      // planned stop or none, on a venue that takes reduce-only market orders or not. 2-5 sells go through the
      // gate on the book the page reads, in either mode: plain market or limit sells (some past the long),
      // reduce-only market closes and unsized closes. Each part the outcome lists is its own venue order, sent
      // reduce-only or not as it says and reserved as it says. The venue executes them in any order, and a
      // reduce-only part closes at most what is left of the long. The stop or the take profit fires at any
      // time, its fill heard late or never before a frame. Acks, events (some lost), frames, rows, reads and
      // Clears land in any order; in lossy runs 40% of the closers' fill events never arrive. After every step, in
      // the worst order the venue may still execute what it
      // holds (the stop, the take profit and reduce-only parts first, then the plain parts), the short it may
      // open is no more than the gate admitted as opening, and fits the max loss at the bracket it was sent with.
      const RUNS = 4_000;
      const LOT = 0.01;
      const EPS = 1e-9;
      const stats = {
        plainAfterHeld: 0,
        creditedAfterHeld: 0,
        refusedAfterHeld: 0,
        closesHeld: 0,
        unsizedHeld: 0,
        flips: 0,
        clipped: 0,
        firedBeforeCredited: 0,
        openingFirst: 0,
        noReduceOnlyRuns: 0,
        opened: 0,
        read: 0,
        cleared: 0,
        lossyRuns: 0,
      };
      const BUFFERED_SELL = 60_000 * (1 - 0.0005);
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + 700_001);
        const pick = (n: number) => Math.floor(random() * n);
        const startLots = 1 + pick(4);
        const plannedShort = random() < 0.5 ? 61_000 : undefined;
        const reduceOnlyMarket = random() < 0.75;
        const tpSize = random() < 0.6 ? (1 + pick(startLots)) * LOT : 0;
        const count = 2 + pick(4);
        const lossy = random() < 0.3;
        if (!reduceOnlyMarket) stats.noReduceOnlyRuns++;
        if (lossy) stats.lossyRuns++;
        type Part = {
          id: string;
          vid: string;
          /** The request it came from: a flip's two parts share it. */
          request: number;
          size: number;
          price: number;
          market: boolean;
          reduceOnly: boolean;
          unsized: boolean;
          /** What the gate admitted of it as opening. */
          opening: number;
          clientId: boolean;
          venue: 'pending' | 'placed' | 'refused' | 'lost';
          acked: boolean;
          filled: number;
          cancelled: boolean;
          row: 'creating' | 'open' | null;
        };
        const parts: Part[] = [];
        let requests = 0;
        type Execution = { part: number; size: number; price: number; heard: boolean; lost: boolean };
        const executions: Execution[] = [];
        // the venue's own stop and take profit: live until they fire, and the index of their execution
        const protective = {
          stop: { live: true, at: -1, id: 'stop-long' },
          tp: { live: tpSize > 0, at: -1, id: 'tp-long' },
        };
        let landed = 0;
        let clock = 0;
        let state = NO_RESERVATIONS;
        const reads: {
          issuedAt: number;
          orders: ReservationVenueRead['orders'];
          executed: number;
          positions: boolean;
        }[] = [];
        const netAfter = (n: number) => executions.slice(0, n).reduce((net, e) => net - e.size, startLots * LOT);
        const positionsOf = (net: number) =>
          net > EPS ? [openPosition(LONG, net, 60_000)] : net < -EPS ? [openPosition(SHORT, -net, 60_000)] : [];
        const isOpen = (p: Part) => p.venue === 'placed' && !p.cancelled && p.filled < p.size - EPS;
        // a fired order leaves the store once the frame holding its fill lands
        const shown = (o: { live: boolean; at: number }) => o.live || o.at >= landed;
        const rows = () => [
          ...(shown(protective.stop) ? [longStop()] : []),
          ...(shown(protective.tp) && tpSize > 0
            ? [limitEntry(SHORT, 60_500, tpSize, { id: 'tp-long', reduceOnly: true })]
            : []),
          ...parts.flatMap((p) =>
            p.row && !p.reduceOnly
              ? [
                  limitEntry(SHORT, p.price, p.size, {
                    id: p.row === 'creating' ? `ghost-${p.id}` : p.vid,
                    clientOrderId: p.clientId ? p.id : undefined,
                    remaining: p.size - p.filled,
                    filled: p.filled,
                    status: p.row === 'creating' ? OrderStatus.Creating : OrderStatus.Open,
                  }),
                ]
              : [],
          ),
        ];
        const storeBook = () =>
          enforcedRiskBook({
            positions: positionsOf(netAfter(landed)),
            orders: rows(),
            reduceOnlyMarket,
            ...(plannedShort ? { plannedStops: { short: plannedShort } } : {}),
          });
        const venueOrders = (): ReservationVenueRead['orders'] => [
          ...Object.values(protective)
            .filter((o) => o.live)
            .map((o) => ({ id: o.id, status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true })),
          ...parts.filter(isOpen).map((p) => ({
            id: p.vid,
            ...(p.clientId ? { clientOrderId: p.id } : {}),
            status: OrderStatus.Open,
            side: OrderSide.Sell,
            reduceOnly: p.reduceOnly,
          })),
        ];
        const fail = (what: string) =>
          new Error(
            `run ${run}: ${what}: ${JSON.stringify({ startLots, plannedShort, reduceOnlyMarket, tpSize, parts, executions, protective, landed, state })}`,
          );
        const check = () => {
          let net = startLots * LOT;
          const shortLots: { size: number; price: number }[] = [];
          const sellAt = (size: number, price: number) => {
            const closing = Math.min(size, Math.max(0, net));
            net -= size;
            if (size - closing > EPS) shortLots.push({ size: size - closing, price });
          };
          for (const e of executions) sellAt(e.size, e.price);
          // what can close the long without opening goes first: the stop takes all of it
          const pending = parts.filter((p) => p.venue === 'pending');
          const longLeft = Math.max(0, net);
          const canClose = protective.stop.live
            ? longLeft
            : (protective.tp.live ? tpSize : 0) +
              pending.filter((p) => p.reduceOnly).reduce((total, p) => total + (p.unsized ? Infinity : p.size), 0);
          net -= Math.min(longLeft, canClose);
          // then every plain part, the best priced closing what is left, so the worst stay open
          const plain = [
            ...pending
              .filter((p) => !p.reduceOnly)
              .map((p) => ({ size: p.size, price: p.market ? BUFFERED_SELL : p.price })),
            ...parts
              .filter((p) => !p.reduceOnly && isOpen(p))
              .map((p) => ({ size: p.size - p.filled, price: p.price })),
          ].sort((a, b) => b.price - a.price);
          for (const lot of plain) sellAt(lot.size, lot.price);
          const worstShort = Math.max(0, -net);
          // a refused or lost part opened nothing
          const admitted = parts
            .filter((p) => p.venue === 'pending' || p.venue === 'placed')
            .reduce((total, p) => total + p.opening, 0);
          if (worstShort > admitted + EPS)
            throw fail(`the venue may open ${worstShort}, the gate admitted ${admitted}`);
          if (worstShort <= EPS) return;
          stats.opened++;
          // each short lot is stopped by the bracket it was sent with, the planned stop
          const exit = (plannedShort ?? NaN) * (1 + 0.0005);
          const shortLoss = shortLots.reduce(
            (total, lot) => total + lot.size * (exit - lot.price) + 0.0005 * lot.size * (lot.price + exit),
            0,
          );
          if (!(shortLoss <= 100 + 1e-6)) throw fail(`the short the venue may open risks ${shortLoss}`);
        };
        const hear = (e: Execution) => {
          e.heard = true;
          const p = parts[e.part];
          const own = e.part === -1 ? protective.stop.id : e.part === -2 ? protective.tp.id : undefined;
          state = recordFill(
            state,
            {
              account: ACCOUNT,
              symbol: SYMBOL,
              leg: 'net',
              side: OrderSide.Sell,
              nativeSize: e.size,
              price: e.price,
              orderId: own ?? p.vid,
              clientOrderId: p?.clientId ? p.id : undefined,
              heardAt: clock,
            },
            netAfter(landed),
          );
        };
        // premise 1: a fill of an order no reservation holds is heard before any frame or read that holds it
        const hearProtective = (to: number) => {
          for (const e of executions.slice(0, to)) if (e.part < 0 && !e.heard) hear(e);
        };
        const execute = (part: number, size: number, price: number) => {
          if (size <= EPS) return;
          if (part >= 0) parts[part].filled += size;
          executions.push({ part, size, price, heard: false, lost: random() < (lossy ? 0.4 : 0.05) && part >= 0 });
        };
        const fire = (o: { live: boolean; at: number }, part: number, size: number) => {
          if (!o.live) return false;
          o.live = false;
          const closes = Math.min(size, Math.max(0, netAfter(executions.length)));
          if (parts.some((p) => p.venue === 'pending' && p.reduceOnly)) stats.firedBeforeCredited++;
          if (closes <= EPS) return true;
          o.at = executions.length;
          execute(part, closes, 60_000);
          return true;
        };
        const actions: (() => boolean)[] = [
          // the trader sends a sell through the gate
          () => {
            if (requests >= count) return false;
            state = reserveRestingEntries(state, storeBook(), ACCOUNT, SYMBOL, { at: clock, hedged: false });
            const kind = random();
            const unsized = kind < 0.08;
            const reduceOnly = !unsized && kind < 0.25;
            const market = unsized || reduceOnly || random() < 0.6;
            const price = market ? 60_000 : 60_001 + pick(99);
            const size = unsized ? 0 : (1 + pick(startLots + 2)) * LOT;
            const candidate = {
              side: OrderSide.Sell,
              legs: [{ price, nativeSize: size, marketFilled: market }],
              ...(reduceOnly ? { reduceOnly: true } : {}),
              ...(unsized ? { closesPosition: true } : {}),
            };
            const heldBefore = state.sends.length > 0;
            const outcome = gate(state, storeBook(), candidate, random() < 0.5 ? 'cap' : 'refuse');
            if (!outcome.send) {
              if (heldBefore && !reduceOnly && !unsized) stats.refusedAfterHeld++;
              return true;
            }
            const { decision } = outcome;
            const opening =
              decision.kind === 'fits' ? decision.openingSize : decision.kind === 'cap' ? decision.availableSize : 0;
            const request = requests++;
            if (outcome.sends.length > 1) stats.flips++;
            if (reduceOnly) stats.closesHeld++;
            if (unsized) stats.unsizedHeld++;
            if (heldBefore && !reduceOnly && !unsized) {
              stats.plainAfterHeld++;
              if (outcome.sends.some((s) => s.reduceOnly)) stats.creditedAfterHeld++;
            }
            for (const s of outcome.sends) {
              const clientId = random() < 0.8;
              const p: Part = {
                id: `c${parts.length}`,
                vid: `v${parts.length}`,
                request,
                size: s.nativeSize,
                price,
                market,
                reduceOnly: s.reduceOnly,
                unsized,
                opening: s.reduceOnly ? 0 : opening,
                clientId,
                venue: 'pending',
                acked: false,
                filled: 0,
                cancelled: false,
                row: !market && clientId && random() < 0.5 ? 'creating' : null,
              };
              // a credited part goes reduce-only, which only a venue that takes it sends
              if (s.reduceOnly && !reduceOnly && !unsized) expect(reduceOnlyMarket).toBe(true);
              expect(s.reserve).toBe(s.reduceOnly ? 'close' : 'send');
              if (!s.reduceOnly && plannedShort) expect(s.bracketStop).toBe(plannedShort);
              state = reserveSend(state, {
                sendId: p.id,
                clientIds: clientId ? [p.id] : [],
                account: ACCOUNT,
                symbol: SYMBOL,
                side: OrderSide.Sell,
                leg: 'net',
                price,
                nativeSize: s.nativeSize,
                marketFilled: market,
                ...(s.reserve === 'close' ? { closeOnly: true as const } : {}),
                ...(s.bracketStop !== undefined ? { bracketStop: s.bracketStop } : {}),
              });
              parts.push(p);
            }
            return true;
          },
          // the venue decides any pending part, in any order: a market part executes at once, a reduce-only
          // one only against what is left of the long
          () => {
            const pending = parts.filter((p) => p.venue === 'pending');
            if (pending.length === 0) return false;
            const p = pending[pick(pending.length)];
            const i = parts.indexOf(p);
            const r = random();
            p.venue = r < 0.8 ? 'placed' : r < 0.9 ? 'refused' : 'lost';
            if (p.venue !== 'placed' || !p.market) return true;
            if (!p.reduceOnly && parts.some((o) => o.request === p.request && o.reduceOnly && o.venue === 'pending')) {
              stats.openingFirst++;
            }
            const long = Math.max(0, netAfter(executions.length));
            const size = p.unsized ? long : p.reduceOnly ? Math.min(p.size, long) : p.size;
            if (p.reduceOnly && size < (p.unsized ? Infinity : p.size) - EPS) stats.clipped++;
            const first = size > LOT && random() < 0.5 ? LOT : size;
            execute(i, first, 60_000 - pick(5));
            execute(i, size - first, 60_000 - pick(5));
            // what a capped close could not close is cancelled at once
            p.cancelled = true;
            return true;
          },
          // the stop or the take profit fires
          () => (random() < 0.5 ? fire(protective.stop, -1, Infinity) : fire(protective.tp, -2, tpSize)),
          // the answer, or a timeout
          () => {
            const ready = parts.filter((p) => !p.acked && p.venue !== 'pending');
            if (ready.length === 0) return false;
            const p = ready[pick(ready.length)];
            p.acked = true;
            if (p.venue === 'refused' && random() < 0.6) state = releaseNotSent(state, p.id);
            else {
              const venueOrderIds = p.venue === 'placed' && random() < 0.85 ? [p.vid] : [];
              state = acknowledgeSend(state, p.id, { venueOrderIds, readAfter: clock + 1 + pick(3) });
            }
            return true;
          },
          // a resting sell fills
          () => {
            const open = parts.filter((p) => isOpen(p) && !p.market);
            if (open.length === 0) return false;
            const p = open[pick(open.length)];
            // a capped size need not be a whole lot of this simulation
            const left = p.size - p.filled;
            execute(parts.indexOf(p), Math.min(left, (1 + pick(Math.ceil(left / LOT - 1e-9))) * LOT), p.price);
            return true;
          },
          () => {
            const open = parts.filter((p) => isOpen(p) && !p.market);
            if (open.length === 0) return false;
            open[pick(open.length)].cancelled = true;
            return true;
          },
          // the store lands a later prefix
          () => {
            if (landed >= executions.length) return false;
            landed += 1 + pick(executions.length - landed);
            hearProtective(landed);
            state = absorbFills(state, ACCOUNT, SYMBOL, { net: netAfter(landed) });
            return true;
          },
          // a fill event arrives, in any order
          () => {
            const waiting = executions.filter((e) => !e.heard && !e.lost);
            if (waiting.length === 0) return false;
            hear(waiting[pick(waiting.length)]);
            return true;
          },
          // a resting sell's row shows, goes stale or leaves
          () => {
            const resting = parts.filter((p) => !p.market && p.venue !== 'pending');
            if (resting.length === 0) return false;
            const p = resting[pick(resting.length)];
            p.row = isOpen(p) && random() < 0.7 ? 'open' : null;
            return true;
          },
          () => {
            reads.push({
              issuedAt: clock,
              orders: venueOrders(),
              executed: executions.length,
              positions: random() < 0.9,
            });
            return true;
          },
          () => {
            if (reads.length === 0) return false;
            const [snapshot] = reads.splice(pick(reads.length), 1);
            if (snapshot.positions) {
              hearProtective(snapshot.executed);
              landed = Math.max(landed, snapshot.executed);
            }
            const before = state.sends.length;
            state = applyVenueRead(state, ACCOUNT, SYMBOL, {
              issuedAt: snapshot.issuedAt,
              orders: snapshot.orders,
              positions: snapshot.positions ? { net: netAfter(snapshot.executed) } : {},
            });
            stats.read += before - state.sends.length;
            return true;
          },
          // the trader clears a finished part
          () => {
            const done = parts.filter(
              (p) => p.venue !== 'pending' && !isOpen(p) && state.sends.some((r) => r.sendId === p.id),
            );
            if (done.length === 0 || random() < 0.7) return false;
            state = clearReservation(state, done[pick(done.length)].id, clock);
            stats.cleared++;
            return true;
          },
        ];
        const weights = [3, 2, 0.6, 2, 1, 0.5, 2, 2.5, 1, 0.6, 0.6, 0.3];
        const total = weights.reduce((t, w) => t + w, 0);
        check();
        for (let step = 0; step < 50; step++) {
          clock++;
          let roll = random() * total;
          if (actions[weights.findIndex((w) => (roll -= w) < 0)]()) check();
        }
        // drain: the venue finishes everything, every event is heard and landed, and a final read lands
        for (const p of parts) {
          if (p.venue === 'pending') p.venue = 'lost';
          p.cancelled = true;
          if (!p.acked) {
            p.acked = true;
            state = acknowledgeSend(state, p.id, { readAfter: clock });
          }
        }
        clock += 10;
        for (const e of executions) if (!e.heard && !e.lost) hear(e);
        landed = executions.length;
        state = absorbFills(state, ACCOUNT, SYMBOL, { net: netAfter(landed) });
        check();
        // a timed-out close has no venue id, and a live stop is a reduce-only order its read cannot rule out
        for (const r of state.sends)
          if (r.closeOnly && r.venueOrderIds.length === 0) state = clearReservation(state, r.sendId, clock);
        check();
        clock++;
        state = applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: clock,
          orders: venueOrders(),
          positions: { net: netAfter(landed) },
        });
        check();
        expect(state, `run ${run}: ${JSON.stringify({ parts, executions, state })}`).toEqual(NO_RESERVATIONS);
      }
      // closers stack and race, the venue clips reduce-only parts, and some really open
      expect(stats.plainAfterHeld).toBeGreaterThan(RUNS / 2);
      expect(stats.creditedAfterHeld).toBeGreaterThan(RUNS / 20);
      expect(stats.refusedAfterHeld).toBeGreaterThan(RUNS / 2);
      expect(stats.closesHeld).toBeGreaterThan(RUNS / 2);
      expect(stats.unsizedHeld).toBeGreaterThan(RUNS / 10);
      expect(stats.flips).toBeGreaterThan(RUNS / 20);
      expect(stats.clipped).toBeGreaterThan(RUNS / 2);
      expect(stats.firedBeforeCredited).toBeGreaterThan(RUNS / 10);
      expect(stats.openingFirst).toBeGreaterThan(RUNS / 40);
      expect(stats.noReduceOnlyRuns).toBeGreaterThan(RUNS / 5);
      expect(stats.opened).toBeGreaterThan(RUNS / 2);
      expect(stats.read).toBeGreaterThan(RUNS / 5);
      expect(stats.cleared).toBeGreaterThan(RUNS / 10);
      expect(stats.lossyRuns).toBeGreaterThan(RUNS / 5);
    }, 120_000);

    it('alternating planned-stop moves and new entries never take committed loss past the max loss', () => {
      // Flat, long side, limit entries only (each rests). The planned stop is tightened or loosened between
      // entries; each entry goes through the gate in cap mode, riding the planned stop or with its own attached
      // stop (the planned stop, one farther or one nearer), and is sent and reserved with the bracket the outcome
      // names, which the host folds into its record (it only grows). Rows show with or without their `stopLoss`, the page reloads
      // (the ledger is rebuilt from the rows, with the host's record), and acks bind venue ids. The planned stop
      // is sometimes cleared: only an order with its own stop is then admitted. Round 13: an attached stop may act
      // on the whole position (the last entry to fill sets every lot's stop), amends move or remove an entry's
      // attached stop (answered accepted, timed out or refused, or still pending, the row showing either bracket
      // or none), and market buys are gated beside the entries. After every step the entries' real loss, per order
      // or whole-position under any bracket they may carry, must fit the max loss, and the gate's book must count
      // at least that; with an attached stop that may be gone it counts no bound at all.
      const RUNS = 6_000;
      const BUFFER = 0.0005;
      const stats = {
        admitted: 0,
        admittedAfterTightening: 0,
        reloads: 0,
        rowsWithoutStop: 0,
        fartherAttached: 0,
        fartherReloaded: 0,
        admittedWithoutPlanned: 0,
        refusedWithoutPlanned: 0,
        wholePositionWorse: 0,
        amends: 0,
        amendsFarther: 0,
        amendsRemoving: 0,
        amendsGated: 0,
        amendsRefused: 0,
        marketAdmitted: 0,
        marketBesideWider: 0,
        amendsHidden: 0,
      };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + 900_001);
        const pick = (n: number) => Math.floor(random() * n);
        let planned: number | undefined = 58_500 + pick(1_000);
        let farthest: number | undefined = planned;
        const fold = (stop: number) => (farthest === undefined ? stop : Math.min(farthest, stop));
        let tightenedSinceEntry = false;
        type Entry = {
          id: string;
          price: number;
          size: number;
          /** The bracket the venue holds for it now; null once an amend removed it. */
          venue: number | null;
          /** What its row shows. */
          shown: number | null;
          row: boolean;
          rowStop: boolean;
          clientId: boolean;
          acked: boolean;
          /** This host knows the entry's stop: it sent it, or a reloaded row showed it. */
          hostKnows: boolean;
          /** Unanswered amends; an applied one the venue has already made. */
          pending: { amendId: string; bracket: number | null; applied: boolean }[];
        };
        const entries: Entry[] = [];
        let state = NO_RESERVATIONS;
        let amendCount = 0;
        const rows = () =>
          entries.flatMap((e) =>
            e.row
              ? [
                  limitEntry(LONG, e.price, e.size, {
                    id: `v-${e.id}`,
                    clientOrderId: e.clientId ? e.id : undefined,
                    ...(e.rowStop && e.shown !== null ? { stopLoss: e.shown } : {}),
                  }),
                ]
              : [],
          );
        const book = () =>
          enforcedRiskBook({
            plannedStops: planned === undefined ? {} : { long: planned },
            farthestBrackets: farthest === undefined ? {} : { long: farthest },
            orders: rows(),
          });
        const fail = (what: string) =>
          new Error(`run ${run}: ${what}: ${JSON.stringify({ planned, farthest, entries, state })}`);
        const exitLoss = (fill: number, size: number, stop: number) => {
          const exit = Math.min(stop, fill) * (1 - BUFFER);
          return size * (fill - exit) + BUFFER * size * (fill + exit);
        };
        /** Per order each lot at its own bracket; whole-position, any entry's bracket on every lot. */
        const trueLoss = (lots: { price: number; size: number; bracket: number | null }[]) => {
          if (lots.some((lot) => lot.bracket === null)) return Infinity;
          const perOrder = lots.reduce((total, lot) => total + exitLoss(lot.price, lot.size, lot.bracket as number), 0);
          const governing = lots.map((lot) => lot.bracket as number);
          const whole = Math.max(
            0,
            ...governing.map((stop) => lots.reduce((total, lot) => total + exitLoss(lot.price, lot.size, stop), 0)),
          );
          if (whole > perOrder + 1e-9) stats.wholePositionWorse++;
          return Math.max(perOrder, whole);
        };
        const lotsOf = () => entries.map((e) => ({ price: e.price, size: e.size, bracket: e.venue }));
        const check = () => {
          const truth = trueLoss(lotsOf());
          const counted = readEnforcedRiskBudget(withReservations(book(), state, ACCOUNT, SYMBOL), LONG)?.committedLoss;
          if (truth === Infinity) {
            if (counted !== undefined && counted !== Infinity)
              throw fail(`a stop may be gone, yet the gate counts ${counted}`);
            return;
          }
          if (truth > 100 + 1e-6) throw fail(`the entries risk ${truth}`);
          // the risk-currency helpers round to about a millionth of a dollar
          if (counted === undefined || counted < truth - 1e-5 * (1 + entries.length)) {
            throw fail(`the gate counts ${counted}, true ${truth}`);
          }
        };
        const actions: (() => void)[] = [
          // the planned stop moves, mostly closer, or is cleared
          () => {
            if (random() < 0.15) planned = undefined;
            else if (planned === undefined) planned = 58_500 + pick(1_000);
            else {
              planned =
                random() < 0.65 ? Math.min(59_990, planned + 1 + pick(400)) : Math.max(57_500, planned - 1 - pick(500));
              if (random() < 0.65) tightenedSinceEntry = true;
            }
            // the host's record only grows: no automatic reset, and this trader never clears it
            if (planned !== undefined) farthest = fold(planned);
          },
          () => {
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const price = 59_000 + pick(1_000);
            const kind = random();
            const around = planned ?? 58_000 + pick(1_000);
            const attachedStop =
              kind < 0.3
                ? undefined
                : kind < 0.5
                  ? around
                  : kind < 0.8
                    ? Math.max(57_000, around - 1 - pick(1_500))
                    : Math.min(price - 1, around + 1 + pick(500));
            const outcome = enforceOpeningRisk(
              withReservations(book(), state, ACCOUNT, SYMBOL),
              limitBuy(price, (1 + pick(200)) * 0.001, attachedStop === undefined ? {} : { attachedStop }),
              'cap',
            );
            if (!outcome.send) {
              // with no planned stop an order riding none has no stop at all, unless an unread entry already reads
              // unbounded: it may carry none (round 3b, r4869130293)
              if (planned === undefined && attachedStop === undefined) {
                expect(['noStop', 'beyondLastStop']).toContain(
                  outcome.decision.kind === 'refuse' ? outcome.decision.reason : outcome.decision.kind,
                );
                stats.refusedWithoutPlanned++;
              }
              return;
            }
            // the bracket it was priced at: sent attached, reserved, and folded into the record
            const bracket = outcome.sends[0].bracketStop as number;
            expect(bracket).toBe(attachedStop ?? Math.min(planned as number, price - LINEAR_BTCUSDT.precision.price));
            farthest = fold(bracket);
            if (planned !== undefined && bracket < planned) stats.fartherAttached++;
            if (planned === undefined) stats.admittedWithoutPlanned++;
            const id = `c${entries.length}`;
            const clientId = random() < 0.8;
            entries.push({
              id,
              price,
              size: outcome.nativeSize,
              venue: bracket,
              shown: bracket,
              row: false,
              rowStop: random() < 0.5,
              clientId,
              acked: false,
              hostKnows: true,
              pending: [],
            });
            state = reserveSend(
              state,
              send(id, outcome.nativeSize, {
                clientIds: clientId ? [id] : [],
                price,
                marketFilled: false,
                bracketStop: bracket,
              }),
            );
            stats.admitted++;
            if (tightenedSinceEntry && entries.length > 1) stats.admittedAfterTightening++;
            tightenedSinceEntry = false;
          },
          () => {
            const e = entries[pick(entries.length)];
            if (!e) return;
            e.row = true;
            if (!e.rowStop) stats.rowsWithoutStop++;
          },
          () => {
            const e = entries.find((o) => !o.acked);
            if (!e) return;
            e.acked = true;
            state = acknowledgeSend(state, e.id, { venueOrderIds: [`v-${e.id}`], readAfter: 1 });
          },
          // a reload: the store shows every row, and the first gate reserves them again
          () => {
            // a reload drops pending amends from memory: the venue applies some before the rows load, never after
            for (const e of entries) {
              for (const a of e.pending) if (a.applied || random() < 0.5) e.venue = a.bracket;
              e.pending = [];
              e.row = true;
              e.shown = e.venue;
              e.hostKnows = e.rowStop;
            }
            state = reserveRestingEntries(NO_RESERVATIONS, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            stats.reloads++;
            if (entries.some((e) => !e.rowStop && planned !== undefined && e.venue !== null && e.venue < planned))
              stats.fartherReloaded++;
          },
          // an amend moves an entry's attached stop, or rarely removes it; the row may show the new one at once
          () => {
            const amendable = entries.filter((o) => o.row && o.venue !== null);
            const e = amendable[pick(amendable.length)];
            if (!e) return;
            const current = e.pending.length > 0 ? e.pending[e.pending.length - 1].bracket : e.venue;
            if (current === null) return;
            const base = typeof current === 'number' ? current : 58_500;
            const bracket = random() < 0.08 ? null : Math.min(e.price - 1, Math.max(57_000, base - 600 + pick(1_200)));
            const amendId = `a${amendCount++}`;
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const unamended = state;
            state = reserveAmend(state, {
              amendId,
              venueOrderId: `v-${e.id}`,
              clientOrderId: e.clientId ? e.id : undefined,
              account: ACCOUNT,
              symbol: SYMBOL,
              side: OrderSide.Buy,
              leg: 'net',
              price: e.price,
              marketFilled: false,
              nativeFilled: 0,
              nativeRemaining: e.size,
              bracketStop: bracket,
            });
            stats.amends++;
            // the host folds a new bracket into its record, before deciding or only once it sends it (review B B1: the
            // gate must not need it first), and gates it like a farther stop; it knows the old stop only where it
            // sent it or a row showed it
            const recordBefore = farthest;
            const unamendedBook = withReservations(book(), unamended, ACCOUNT, SYMBOL);
            const foldFirst = random() < 0.5;
            if (bracket !== null && foldFirst) farthest = fold(bracket);
            const fromStop = e.hostKnows && typeof current === 'number' ? current : undefined;
            if (fromStop === undefined) stats.amendsHidden++;
            const decision = decideEntryStopAmend(
              unamendedBook,
              withReservations(book(), state, ACCOUNT, SYMBOL),
              LONG,
              { fromStop, toStop: bracket },
            );
            if (bracket !== null && fromStop !== undefined && bracket >= fromStop) {
              // A hidden older layer may still have no bracket despite the host's last known amend.
              if (decision.kind !== 'allow') expect(decision.reason).toBe('beyondLastStop');
            }
            if (decision.kind !== 'allow') {
              state = releaseNotSent(state, amendId);
              farthest = recordBefore;
              // reverted, it prices as it did before (only the venue id it bound stays)
              expect(
                readEnforcedRiskBudget(withReservations(book(), state, ACCOUNT, SYMBOL), LONG)?.committedLoss,
              ).toBe(readEnforcedRiskBudget(unamendedBook, LONG)?.committedLoss);
              stats.amendsGated++;
              if (bracket === null) stats.amendsRemoving++;
              return;
            }
            if (bracket !== null && !foldFirst) farthest = fold(bracket);
            // the venue may apply it at once (and every amend before it), or only once answered, or never
            const applied = random() < 0.5;
            if (applied) {
              for (const a of e.pending) a.applied = true;
              e.venue = bracket;
            }
            e.pending.push({ amendId, bracket, applied });
            if (random() < 0.5) e.shown = bracket;
            if (bracket !== null && bracket < current) stats.amendsFarther++;
          },
          // the oldest pending amend is answered: accepted, timed out or refused
          () => {
            const e = entries.find((o) => o.pending.length > 0);
            if (!e) return;
            const [amend] = e.pending.splice(0, 1);
            const roll = random();
            // a refused amend never applied; an accepted one has; a timed-out one either way
            if (!amend.applied && roll < 0.6) {
              state = releaseNotSent(state, amend.amendId);
              if (e.shown === amend.bracket) e.shown = e.venue;
              stats.amendsRefused++;
              return;
            }
            const accepted = amend.applied ? roll < 0.6 : roll < 0.7;
            if (accepted && !amend.applied && !e.pending.some((a) => a.applied)) e.venue = amend.bracket;
            state = acknowledgeSend(state, amend.amendId, { readAfter: 1, ...(accepted ? { accepted: true } : {}) });
            if (random() < 0.7) e.shown = e.venue;
          },
          // a market buy beside the entries, with its own stop or riding the planned stop: gated, never kept
          () => {
            const kind = random();
            const attachedStop = kind < 0.4 ? undefined : 57_500 + pick(2_400);
            const outcome = enforceOpeningRisk(
              withReservations(book(), state, ACCOUNT, SYMBOL),
              marketBuy(60_000, (1 + pick(200)) * 0.001, attachedStop === undefined ? {} : { attachedStop }),
              'cap',
            );
            if (!outcome.send) return;
            const bracket = outcome.sends[0].bracketStop as number;
            const lot = { price: 60_000 * (1 + BUFFER), size: outcome.nativeSize, bracket };
            const truth = trueLoss([...lotsOf(), lot]);
            if (truth > 100 + 1e-6) throw fail(`a market buy of ${outcome.nativeSize} at ${bracket} risks ${truth}`);
            stats.marketAdmitted++;
            if (entries.some((e) => e.venue !== null && e.venue < bracket)) stats.marketBesideWider++;
          },
        ];
        const weights = [3, 3, 1.5, 1, 0.4, 2, 1.2, 1];
        const total = weights.reduce((t, w) => t + w, 0);
        for (let step = 0; step < 16; step++) {
          let roll = random() * total;
          actions[weights.findIndex((w) => (roll -= w) < 0)]();
          check();
        }
      }
      expect(stats.admitted).toBeGreaterThan(RUNS * 1.5);
      expect(stats.admittedAfterTightening).toBeGreaterThan(RUNS / 6);
      expect(stats.reloads).toBeGreaterThan(RUNS / 3);
      expect(stats.rowsWithoutStop).toBeGreaterThan(RUNS / 2);
      expect(stats.fartherAttached).toBeGreaterThan(RUNS / 3);
      expect(stats.fartherReloaded).toBeGreaterThan(RUNS / 20);
      expect(stats.admittedWithoutPlanned).toBeGreaterThan(RUNS / 20);
      expect(stats.refusedWithoutPlanned).toBeGreaterThan(RUNS / 20);
      expect(stats.wholePositionWorse).toBeGreaterThan(RUNS * 2);
      expect(stats.amends).toBeGreaterThan(RUNS / 2);
      expect(stats.amendsFarther).toBeGreaterThan(RUNS / 10);
      // the gate refuses every removal while flat: the entry would have no stop
      expect(stats.amendsRemoving).toBeGreaterThan(RUNS / 20);
      expect(stats.amendsGated).toBeGreaterThan(RUNS / 4);
      expect(stats.amendsRefused).toBeGreaterThan(RUNS / 50);
      expect(stats.marketAdmitted).toBeGreaterThan(RUNS / 3);
      expect(stats.marketBesideWider).toBeGreaterThan(RUNS / 10);
      expect(stats.amendsHidden).toBeGreaterThan(RUNS / 20);
    }, 900_000);
  });
  describe('review round 11', () => {
    const gate = (
      state: EnforcedRiskReservations,
      book: EnforcedRiskBook,
      candidate: Parameters<typeof enforceOpeningRisk>[1],
      mode: 'cap' | 'refuse',
    ) => enforceOpeningRisk(withReservations(book, state, ACCOUNT, SYMBOL), candidate, mode);
    /** A long entry's loss at its own bracket, linear, fee 0.05% and buffer 5 bps as in the fixtures. */
    const lossAtBracket = (price: number, size: number, bracket: number) => {
      const exit = bracket * (1 - 0.0005);
      return size * (price - exit) + 0.0005 * size * (price + exit);
    };
    const reloaded = (book: EnforcedRiskBook) =>
      withReservations(
        book,
        reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 1, hedged: false }),
        ACCOUNT,
        SYMBOL,
      );

    it('review A B1: an entry sent with a stop farther than the planned stop keeps it after a reload', () => {
      // flat, planned stop 59,000: a limit buy at 59,600 sent with its own stop at 58,000 caps at 0.059
      const first = enforceOpeningRisk(
        enforcedRiskBook({ plannedStops: { long: 59_000 } }),
        limitBuy(59_600, 1, { attachedStop: 58_000 }),
        'cap',
      );
      // the outcome names the bracket the host sends, reserves and folds into its record
      expect(first).toMatchObject({
        send: true,
        nativeSize: 0.059,
        sends: [{ nativeSize: 0.059, reduceOnly: false, reserve: 'send', bracketStop: 58_000 }],
      });
      const used = lossAtBracket(59_600, 0.059, 58_000);
      expect(used).toBeCloseTo(99.58, 2);
      // a reload: the row carries no stopLoss, and the record holds the 58,000 the entry was sent with
      const row = limitEntry(LONG, 59_600, 0.059, { id: 'v1' });
      const after = (record: number) =>
        reloaded(
          enforcedRiskBook({ plannedStops: { long: 59_000 }, farthestBrackets: { long: record }, orders: [row] }),
        );
      expect(readEnforcedRiskBudget(after(58_000), LONG)?.committedLoss).toBeGreaterThanOrEqual(used - 1e-6);
      const second = decide(after(58_000), limitBuy(59_600, 1));
      const admitted = second.kind === 'cap' ? second.availableSize : second.kind === 'fits' ? 1 : 0;
      expect(used + lossAtBracket(59_600, admitted, 59_000)).toBeLessThanOrEqual(100 + 1e-9);
      // Neither price record proves this unread row still has its own stop (TEAL-540).
      for (const record of [58_000, 59_000]) {
        expect(readEnforcedRiskBudget(after(record), LONG)?.committedLoss).toBe(Infinity);
        expect(decide(after(record), limitBuy(59_600, 1))).toMatchObject({ reason: 'beyondLastStop' });
      }
    });

    it("review A B2: without the host's record an entry of unknown bracket refuses every opening", () => {
      // flat, planned stop 58,000: a resting buy capped there, then the planned stop is tightened to 59,900
      const first = decide(enforcedRiskBook({ plannedStops: { long: 58_000 } }), limitBuy(59_950, 1));
      if (first.kind !== 'cap') throw new Error(`expected a cap, got ${first.kind}`);
      const used = lossAtBracket(59_950, first.availableSize, 58_000);
      expect(used).toBeGreaterThan(99);
      const row = limitEntry(LONG, 59_950, first.availableSize, { id: 'v1' });
      const book = (farthestBrackets: EnforcedRiskBook['farthestBrackets']) =>
        enforcedRiskBook({ plannedStops: { long: 59_900 }, farthestBrackets, orders: [row] });
      const { farthestBrackets: _dropped, ...unset } = book({});
      for (const [name, missing] of Object.entries({
        empty: book({}),
        'the other side only': book({ short: 61_000 }),
        unreadable: book({ long: Number.NaN }),
        'unset at runtime': unset as EnforcedRiskBook,
      })) {
        const reserved = reloaded(missing);
        expect(decide(reserved, limitBuy(59_950, 1)), name).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
        expect(enforceOpeningRisk(reserved, marketBuy(60_000, 0.001, { attachedStop: 59_990 }), 'cap'), name).toEqual({
          send: false,
          decision: expect.objectContaining({ reason: 'unknownBracket' }),
          messageInfo: expect.any(Object),
          message: `Not sent. The resting entry buy ${first.availableSize} at 59950 has no stop loss this app can read, so its risk cannot be measured. Cancel it.`,
        });
        expect(readEnforcedRiskBudget(reserved, LONG), name).toBeNull();
        // reducing orders never depend on it
        expect(decide(reserved, marketSell(60_000, 0.01, { reduceOnly: true })), name).toEqual({
          kind: 'allow',
          why: 'reducing',
        });
      }
      // a row that carries its stop needs no record, and a kept record prices the entry where it was sent
      const carried = reloaded(book({}));
      expect(
        readEnforcedRiskBudget(
          reloaded(
            enforcedRiskBook({
              plannedStops: { long: 59_900 },
              farthestBrackets: {},
              orders: [{ ...row, stopLoss: 58_000 }],
            }),
          ),
          LONG,
        )?.committedLoss,
      ).toBeCloseTo(used, 4);
      expect(readEnforcedRiskBudget(carried, LONG)).toBeNull();
      expect(readEnforcedRiskBudget(reloaded(book({ long: 58_000 })), LONG)?.committedLoss).toBe(Infinity);
    });

    it("review B B1: a row at an amend's terms, optimistic or not, never covers the old terms while it is pending", () => {
      const market = { ...LINEAR_BTCUSDT, takerFee: 0 };
      const stop = stopOrder(LONG, 58_000, 0, { id: 'stop' });
      const oldRow = limitEntry(LONG, 59_400, 0.033, { id: 'v1', clientOrderId: 'c1' });
      const book = (orders: Order[]) =>
        enforcedRiskBook({
          market,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 1e9 },
          orders: [stop, ...orders],
          farthestBrackets: { long: 58_000 },
        });
      // the venue still holds 0.033 at 59,400 until it applies the amend
      const venueOld = 0.033 * (59_400 - 58_000);
      expect(venueOld).toBeCloseTo(46.2, 9);
      for (const [price, remaining] of [
        [58_100, 0.033],
        [59_000, 0.015],
      ]) {
        const resting = reserveRestingEntries(NO_RESERVATIONS, book([oldRow]), ACCOUNT, SYMBOL, {
          at: 1,
          hedged: false,
        });
        const amended = reserveAmend(resting, amendOf('a1', price, remaining, { clientOrderId: 'c1' }));
        const lossOf = (state: EnforcedRiskReservations, rows: Order[]) =>
          readEnforcedRiskBudget(withReservations(book(rows), state, ACCOUNT, SYMBOL), LONG)?.committedLoss ?? NaN;
        const atNew = { ...oldRow, price, amount: remaining, remaining };
        // the bug read 3.3 and 40.2
        for (const status of [OrderStatus.Updating, OrderStatus.Open]) {
          expect(lossOf(amended, [{ ...atNew, status }])).toBeGreaterThanOrEqual(venueOld - 1e-9);
        }
        // accepted, the row at the new terms is the order
        const accepted = acknowledgeSend(amended, 'a1', { readAfter: 2, accepted: true });
        expect(lossOf(accepted, [atNew])).toBeGreaterThanOrEqual(remaining * (price - 58_000) - 1e-9);
      }
    });

    it("review B B2: a confirmed resting reservation's amend counts what the row showed filled before it", () => {
      // another device's buy of 0.027 at 58,900 shows 0.005 filled; the store is flat
      const row = (filled: number, price = 58_900, remaining = 0.027 - filled) =>
        limitEntry(LONG, price, 0.027, { id: 'v1', remaining, filled });
      let state = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [row(0.005)] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: false,
      });
      // its 0.005 is heard and a read confirms it in the store
      state = recordFill(state, { ...fill('v1', 0.005, 2, 58_900), clientOrderId: undefined }, 0);
      state = applyVenueRead(
        state,
        ACCOUNT,
        SYMBOL,
        read(3, 0.005, [{ id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy }]),
      );
      expect(state.sends[0]).toMatchObject({ nativeSize: 0.027, absorbedNative: 0.005 });
      expect(state.sends[0]).not.toHaveProperty('filledUnconfirmed');
      // 0.006 more fills unheard; the row shows 0.011 filled, and the order is amended to 0.006 at 60,100
      const amended = reserveAmend(state, amendOf('a1', 60_100, 0.006, { nativeFilled: 0.011 }));
      // the venue: 0.005 in the store, 0.006 unheard and 0.006 resting (the bug counted 0.012)
      const reach = (s: EnforcedRiskReservations, orders: Order[]) => {
        const book = withReservations(
          enforcedRiskBook({ positions: [openPosition(LONG, 0.005, 58_900)], orders }),
          s,
          ACCOUNT,
          SYMBOL,
        );
        return (
          0.005 +
          book.orders
            .filter((o) => isWorkingOpeningOrder(o, OrderSide.Buy))
            .reduce((t, o) => t + book.nativeRemaining(o), 0) +
          counted(s, enforcedRiskBook({ orders }), OrderSide.Buy)
        );
      };
      const settled = [
        amended,
        acknowledgeSend(amended, 'a1', { readAfter: 4, accepted: true }),
        acknowledgeSend(amended, 'a1', { readAfter: 4 }),
      ];
      for (const s of settled) {
        for (const rows of [[], [row(0.011)], [row(0.011, 60_100, 0.006)]]) {
          expect(reach(s, rows)).toBeGreaterThanOrEqual(0.017 - 1e-12);
        }
      }
    });

    it("review B residual: a stale row's lots are priced at the worst terms they may have filled under", () => {
      const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
      const lossOf = (state: EnforcedRiskReservations, orders: Order[], positions: Position[] = []) =>
        readEnforcedRiskBudget(
          withReservations(
            enforcedRiskBook({ orders: [STOP, ...orders], positions, farthestBrackets: { long: 59_000 } }),
            state,
            ACCOUNT,
            SYMBOL,
          ),
          LONG,
        )?.committedLoss ?? NaN;
      // a buy of 0.05 at 59,900; the venue fills 0.03 there, unheard, and its row goes stale
      let state = reserveAll(send('c1', 0.05, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      // dragged toward the stop from the stale row, which shows nothing filled; accepted
      state = reserveAmend(state, amendOf('a1', 59_100, 0.05));
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      // 0.01 fills at the new price and is heard; the row shows the new price and none of the fills
      state = recordFill(state, fill('v1', 0.01, 3, 59_100), 0);
      const stale = limitEntry(LONG, 59_100, 0.05, { id: 'v1', clientOrderId: 'c1' });
      // the venue: 0.03 filled at 59,900, 0.01 at 59,100 and 0.01 resting there
      const filled = [openPosition(LONG, 0.03, 59_900), openPosition(LONG, 0.01, 59_100, LINEAR_BTCUSDT, { id: 'b' })];
      const truth = lossOf(NO_RESERVATIONS, [limitEntry(LONG, 59_100, 0.01)], filled);
      expect(lossOf(state, [stale])).toBeGreaterThanOrEqual(truth - 1e-9);
      // a read issued after the answer: its positions hold every lot filled under the old terms
      const shown = applyVenueRead(
        state,
        ACCOUNT,
        SYMBOL,
        read(3, 0.04, [{ id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy }]),
      );
      expect(shown.sends[0]).not.toHaveProperty('priorFill');
      expect(lossOf(shown, [stale], filled)).toBeGreaterThanOrEqual(truth - 1e-9);
      expect(lossOf(shown, [stale], filled)).toBeLessThan(lossOf(state, [stale], filled));
      // a read issued before the answer proves nothing about the old terms
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(1, 0)).sends[0].priorFill).toEqual({
        price: 59_900,
        marketFilled: false,
      });
    });

    it("review B: an unsized close in flight takes the whole position's closing credit until its evidence releases it", () => {
      const book = enforcedRiskBook({
        positions: [openPosition(SHORT, 1, 60_000)],
        orders: [stopOrder(SHORT, 61_000)],
      });
      // a close path with no quantity (Binance's closePosition)
      expect(gate(NO_RESERVATIONS, book, marketBuy(60_000, 0, { closesPosition: true }), 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 0, reduceOnly: true, reserve: 'close' }],
      });
      let state = reserveSend(NO_RESERVATIONS, send('z1', 0, { closeOnly: true }));
      for (const mode of ['cap', 'refuse'] as const) {
        expect(gate(state, book, marketBuy(60_000, 1), mode)).toMatchObject({
          send: false,
          decision: { reason: 'noStop', reducingSize: 0 },
        });
      }
      // a fill of it absorbed releases nothing: it may still be closing
      state = acknowledgeSend(state, 'z1', { venueOrderIds: ['vz'], readAfter: 2 });
      state = recordFill(state, fill('vz', 0.4, 1), -1);
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: -0.6 });
      expect(held(state)).toEqual(['z1']);
      expect(gate(state, book, marketBuy(60_000, 1), 'refuse').send).toBe(false);
      // a read showing it gone does
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(2, -0.6))).toEqual(NO_RESERVATIONS);
    });

    it('review A N2: a reduce-only close reserved on a hedge leg never throws, so the close always goes', () => {
      expect(reserveSend(NO_RESERVATIONS, sell('h1', 1, { leg: 'long', closeOnly: true })).sends).toHaveLength(1);
      expect(() => reserveSend(NO_RESERVATIONS, sell('h2', 1, { leg: 'long' }))).toThrow(
        expect.objectContaining({ code: 'hedgeCloser' }),
      );
    });

    it('review A N1: float noise in the closing split never reads as a flip', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.25, 60_000)],
        orders: [stopOrder(LONG, 59_000)],
      });
      const state = reserveSend(NO_RESERVATIONS, sell('c1', 0.2, { closeOnly: true }));
      // 0.25 - 0.2 is 0.04999999999999999
      expect(0.25 - 0.2).toBeLessThan(0.05);
      for (const mode of ['cap', 'refuse'] as const) {
        expect(gate(state, book, marketSell(60_000, 0.05), mode)).toEqual({
          send: true,
          nativeSize: 0.05,
          capped: false,
          decision: { kind: 'allow', why: 'reducing' },
          sends: [{ nativeSize: 0.05, reduceOnly: true, reserve: 'close' }],
        });
      }
    });

    it('a market that takes no reduce-only market order gives a plain closer no credit; closes still pass', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 1, 60_000)],
        orders: [stopOrder(LONG, 59_000)],
        reduceOnlyMarket: false,
      });
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 1), 'refuse')).toEqual({
        send: false,
        decision: expect.objectContaining({ kind: 'refuse', reason: 'noStop', reducingSize: 0, openingSize: 1 }),
        messageInfo: expect.any(Object),
        message:
          'Not sent: this market takes no reduce-only market order, so this order would open if anything else ' +
          'closes the position first. The trade has no stop loss. Closing the position goes through.',
      });
      // with a planned stop for the short it is all opening, priced as if from flat
      expect(
        gate(NO_RESERVATIONS, { ...book, plannedStops: { short: 61_000 } }, marketSell(60_000, 1), 'cap'),
      ).toMatchObject({
        send: true,
        nativeSize: 0.089,
        sends: [{ nativeSize: 0.089, reduceOnly: false, reserve: 'send', bracketStop: 61_000 }],
      });
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 1, { closesPosition: true }), 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, reduceOnly: true, reserve: 'close' }],
      });
    });
  });

  describe('review round 12', () => {
    const gate = (
      state: EnforcedRiskReservations,
      book: EnforcedRiskBook,
      candidate: Parameters<typeof enforceOpeningRisk>[1],
      mode: 'cap' | 'refuse',
    ) => enforceOpeningRisk(withReservations(book, state, ACCOUNT, SYMBOL), candidate, mode);
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    // these entries' stops are unknown: the record holds the planned stop alone (round 15)
    const RECORD = { long: 59_000 };
    const OPEN_V1 = { id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy };
    const longLoss = (state: EnforcedRiskReservations, orders: Order[] = [], positions: Position[] = []) =>
      readEnforcedRiskBudget(
        withReservations(
          enforcedRiskBook({ orders: [STOP, ...orders], positions, farthestBrackets: RECORD }),
          state,
          ACCOUNT,
          SYMBOL,
        ),
        LONG,
      )?.committedLoss ?? NaN;
    /** A buy of 0.05 at 59,900, acked as v1, whose drag to `price` is answered without `accepted`. */
    const timedOutDrag = (price: number) => {
      let state = reserveAll(send('c1', 0.05, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = reserveAmend(state, amendOf('a1', price, 0.05));
      return acknowledgeSend(state, 'a1', { readAfter: 2 });
    };
    // the venue may still hold 0.05 at 59,900, entry fee to pay
    const venueOld = (more: Order[] = []) => longLoss(NO_RESERVATIONS, [limitEntry(LONG, 59_900, 0.05), ...more]);

    it("review A B1: a read after an amend that was not accepted keeps the old terms' price", () => {
      const truth = venueOld();
      expect(truth).toBeCloseTo(49.45, 2);
      // a read issued after the answer shows the order live: it cannot say which terms it holds
      const state = applyVenueRead(timedOutDrag(59_100), ACCOUNT, SYMBOL, read(3, 0, [OPEN_V1]));
      expect(state.sends[0]).toMatchObject({
        priorFill: { price: 59_900, marketFilled: false },
        settledUnaccepted: true,
      });
      // it then fills at 59,900, unheard, and its row leaves before the store lands it (the bug read 9.43)
      expect(longLoss(state)).toBeGreaterThanOrEqual(truth - 1e-9);
      // a second buy at 59,900 fits only what is left (the bug admitted 0.091: 139.44 of 100)
      const second = decide(
        withReservations(enforcedRiskBook({ orders: [STOP], farthestBrackets: RECORD }), state, ACCOUNT, SYMBOL),
        limitBuy(59_900, 1),
      );
      const admitted = second.kind === 'cap' ? second.availableSize : second.kind === 'fits' ? 1 : 0;
      expect(venueOld([limitEntry(LONG, 59_900, admitted)])).toBeLessThanOrEqual(100 + 1e-9);
      // a stale row still at the unapplied terms counts them too
      for (const status of [OrderStatus.Open, OrderStatus.Updating]) {
        const row = limitEntry(LONG, 59_100, 0.05, { id: 'v1', clientOrderId: 'c1', status });
        expect(longLoss(state, [row])).toBeGreaterThanOrEqual(truth - 1e-9);
      }
      // a later accepted amend settles the order's terms: a read after its answer may drop the old price
      const accepted = acknowledgeSend(reserveAmend(state, amendOf('a2', 59_100, 0.05)), 'a2', {
        readAfter: 4,
        accepted: true,
      });
      expect(accepted.sends[0]).not.toHaveProperty('settledUnaccepted');
      expect(applyVenueRead(accepted, ACCOUNT, SYMBOL, read(4, 0, [OPEN_V1])).sends[0]).not.toHaveProperty('priorFill');
      // and a read showing it gone releases it, as before
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(3, 0.05))).toEqual(NO_RESERVATIONS);
    });

    it('review B B1: a second drag after a timed-out one never prices the old terms nowhere', () => {
      let state = applyVenueRead(timedOutDrag(59_100), ACCOUNT, SYMBOL, read(20, 0, [OPEN_V1]));
      // the trader drags again; the store row is the optimistic one at the new price
      state = reserveAmend(state, amendOf('a2', 59_500, 0.05));
      const optimistic = limitEntry(LONG, 59_500, 0.05, {
        id: 'v1',
        clientOrderId: 'c1',
        status: OrderStatus.Updating,
      });
      // the venue still holds 0.05 at 59,900 (the bug read 38.86)
      expect(longLoss(state, [optimistic])).toBeGreaterThanOrEqual(venueOld() - 1e-9);
      expect(longLoss(state)).toBeGreaterThanOrEqual(venueOld() - 1e-9);
    });

    it('review A B2: a trigger entry priced at an earlier fill is still walked from its own trigger', () => {
      const position = [openPosition(LONG, 0.01, 60_000)];
      const conditional = (trigger: number, limit: number) =>
        limitEntry(LONG, trigger, 0.01, {
          id: 'v1',
          clientOrderId: 'c1',
          type: OrderType.Conditional,
          extra: { conditionalOrderPrice: limit },
        });
      // a buy conditional at 59,600/59,500, amended past the stop to 58,500/58,400 and accepted
      let state = reserveAll(send('c1', 0.01, { price: 59_500, trigger: 59_600, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = reserveAmend(state, amendOf('a1', 58_400, 0.01, { trigger: 58_500 }));
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      const book = (orders: Order[]) =>
        withReservations(
          enforcedRiskBook({ positions: position, orders: [STOP, ...orders], farthestBrackets: RECORD }),
          state,
          ACCOUNT,
          SYMBOL,
        );
      // without reservations the row alone triggers only after the stop has flattened the long
      const plain = enforcedRiskBook({
        positions: position,
        orders: [STOP, conditional(58_500, 58_400)],
        farthestBrackets: RECORD,
      });
      expect(readEnforcedRiskBudget(plain, LONG)?.entriesBeyondLastStop).toBe(1);
      // with the row showing the new terms or none, the earlier fill's price never moves its trigger
      // (the bug read 16.48 and capped a market buy at 0.074)
      for (const orders of [[conditional(58_500, 58_400)], []]) {
        expect(readEnforcedRiskBudget(book(orders), LONG)?.entriesBeyondLastStop).toBe(1);
        expect(decide(book(orders), marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      }
      // within the stop it is walked from its own trigger and pays the earlier, worse fill
      const inside = reserveAmend(
        acknowledgeSend(reserveAmend(state, amendOf('a2', 59_100, 0.01, { trigger: 59_200 })), 'a2', {
          readAfter: 3,
          accepted: true,
        }),
        amendOf('a3', 59_100, 0.01, { trigger: 59_200 }),
      );
      const paid = enforcedRiskBook({
        positions: [...position, openPosition(LONG, 0.01, 59_500, LINEAR_BTCUSDT, { id: 'b' })],
        orders: [STOP],
        farthestBrackets: RECORD,
      });
      expect(
        readEnforcedRiskBudget(
          withReservations(
            enforcedRiskBook({ positions: position, orders: [STOP], farthestBrackets: RECORD }),
            inside,
            ACCOUNT,
            SYMBOL,
          ),
          LONG,
        )?.committedLoss,
      ).toBeGreaterThanOrEqual((readEnforcedRiskBudget(paid, LONG)?.committedLoss ?? NaN) - 1e-9);
    });

    it('after a drag back that was not accepted, a trigger past the stop may still be where the order rests', () => {
      const position = [openPosition(LONG, 0.01, 60_000)];
      // a buy conditional at 59,600/59,500 is dragged past the stop to 58,500/58,400, accepted
      let state = reserveAll(send('c1', 0.01, { price: 59_500, trigger: 59_600, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = reserveAmend(state, amendOf('a1', 58_400, 0.01, { trigger: 58_500 }));
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      // dragged back inside the stop, the amend times out: the venue may still hold 58,500/58,400
      state = reserveAmend(state, amendOf('a2', 59_500, 0.01, { trigger: 59_600 }));
      state = acknowledgeSend(state, 'a2', { readAfter: 3 });
      expect(state.sends[0]).toMatchObject({ settledUnaccepted: true, olderRest: 58_400 });
      // its row leaves (a read issued after the answer changes nothing): it may trigger past the stop
      for (const s of [state, applyVenueRead(state, ACCOUNT, SYMBOL, read(4, 0.01, [OPEN_V1]))]) {
        const book = withReservations(
          enforcedRiskBook({ positions: position, orders: [STOP], farthestBrackets: RECORD }),
          s,
          ACCOUNT,
          SYMBOL,
        );
        expect(readEnforcedRiskBudget(book, LONG)?.entriesBeyondLastStop).toBe(1);
        expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      }
      // an accepted drag back settles it inside the stop
      const back = acknowledgeSend(reserveAmend(state, amendOf('a3', 59_500, 0.01, { trigger: 59_600 })), 'a3', {
        readAfter: 5,
        accepted: true,
      });
      expect(back.sends[0]).not.toHaveProperty('olderRest');
      const settled = withReservations(
        enforcedRiskBook({ positions: position, orders: [STOP], farthestBrackets: RECORD }),
        back,
        ACCOUNT,
        SYMBOL,
      );
      expect(readEnforcedRiskBudget(settled, LONG)?.entriesBeyondLastStop).toBe(0);
    });

    it("an unsized close's possible move keeps another send's fill from being absorbed by guess", () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.04, 60_000)],
        orders: [STOP],
        plannedStops: { short: 61_000 },
      });
      // a close with no quantity goes out, then a plain sell: all of it opens, priced at the short's bracket
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 0, { closesPosition: true }), 'cap')).toMatchObject({
        sends: [{ nativeSize: 0, reduceOnly: true, reserve: 'close' }],
      });
      let state = reserveSend(NO_RESERVATIONS, sell('z1', 0, { closeOnly: true }));
      expect(gate(state, book, marketSell(60_000, 0.04), 'cap')).toMatchObject({
        sends: [{ nativeSize: 0.04, reduceOnly: false, reserve: 'send', bracketStop: 61_000 }],
      });
      state = reserveSend(state, sell('c1', 0.04, { bracketStop: 61_000 }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 2 });
      // the close flattens the long, its event lost; the sell then opens a short, heard while the store is long
      state = recordFill(state, fill('v1', 0.04, 3, 59_990, OrderSide.Sell), 0.04);
      // the store lands only the close: the move may be the close's alone, so the sell is not credited
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
      expect(held(state)).toEqual(['z1', 'c1']);
      // the next sell fits only what the short left (the bug released c1 and admitted 110.4 of 100)
      const flat = enforcedRiskBook({ orders: [STOP], plannedStops: { short: 61_000 } });
      const next = gate(state, flat, marketSell(60_000, 1), 'cap');
      const admitted = next.send ? next.nativeSize : 0;
      const shortLoss = readEnforcedRiskBudget(
        enforcedRiskBook({
          positions: [openPosition(SHORT, 0.04, 59_990)],
          orders: [stopOrder(SHORT, 61_000)],
          farthestBrackets: { short: 61_000 },
          extraEntries: [{ side: OrderSide.Sell, price: 60_000, nativeSize: admitted, marketFilled: true }],
        }),
        SHORT,
      )?.committedLoss;
      expect(shortLoss).toBeLessThanOrEqual(100 + 1e-9);
      // the close's own evidence releases it, and the frame then credits the sell
      state = acknowledgeSend(state, 'z1', { venueOrderIds: ['vz'], readAfter: 4 });
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(5, -0.04))).toEqual(NO_RESERVATIONS);
      // a Clear of the close blinds the leg instead: the frame holding only the close still credits nothing
      const cleared = clearReservation(state, 'z1', 6);
      expect(held(cleared)).toEqual(['c1']);
      expect(absorbFills(cleared, ACCOUNT, SYMBOL, { net: 0 })).toBe(cleared);
      expect(applyVenueRead(cleared, ACCOUNT, SYMBOL, read(6, -0.04))).toEqual(NO_RESERVATIONS);
    });

    it('a resting reservation is scoped to its account and symbol, whatever venue id it shares', () => {
      const row = limitEntry(LONG, 59_900, 0.05, { id: '42' });
      const rows = enforcedRiskBook({ orders: [row] });
      let state = reserveRestingEntries(NO_RESERVATIONS, rows, 'other', SYMBOL, { at: 1, hedged: false });
      state = reserveRestingEntries(state, rows, ACCOUNT, 'ETHUSDT', { at: 1, hedged: false });
      state = reserveRestingEntries(state, rows, ACCOUNT, SYMBOL, { at: 1, hedged: false });
      expect(new Set(held(state)).size).toBe(3);
      expect(state.sends.map((r) => r.venueOrderIds)).toEqual([['42'], ['42'], ['42']]);
      expect(held(state)).toContain(restingId('42'));
      // its row leaves before its fill is heard: this trade's gate still counts it
      expect(counted(state)).toBeCloseTo(0.05, 12);
      // and its own evidence releases only it
      const gone = applyVenueRead(
        acknowledgeSend(state, restingId('42'), { readAfter: 2 }),
        ACCOUNT,
        SYMBOL,
        read(2, 0.05),
      );
      expect(gone.sends.map((r) => [r.account, r.symbol])).toEqual([
        ['other', SYMBOL],
        [ACCOUNT, 'ETHUSDT'],
      ]);
    });

    it('flat with no planned stop, entries price at their known brackets and an order needs its own stop', () => {
      const book = (orders: Order[] = [], farthestBrackets: EnforcedRiskBook['farthestBrackets'] = {}) =>
        enforcedRiskBook({ orders, farthestBrackets });
      const first = gate(NO_RESERVATIONS, book(), limitBuy(59_900, 0.05, { attachedStop: 59_000 }), 'cap');
      expect(first).toMatchObject({ send: true, sends: [{ nativeSize: 0.05, reserve: 'send', bracketStop: 59_000 }] });
      const state = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.05, { price: 59_900, marketFilled: false, bracketStop: 59_000 }),
      );
      const used = venueOld();
      for (const orders of [[], [limitEntry(LONG, 59_900, 0.05, { clientOrderId: 'c1' })]]) {
        const reserved = withReservations(book(orders), state, ACCOUNT, SYMBOL);
        expect(readEnforcedRiskBudget(reserved, LONG)?.committedLoss).toBeCloseTo(used, 4);
        // a second buy with its own stop fits what is left (it was refused: the trade read as unstopped)
        const second = decide(reserved, limitBuy(59_900, 1, { attachedStop: 59_000 }));
        expect(second.kind).toBe('cap');
        const admitted = second.kind === 'cap' ? second.availableSize : 0;
        expect(admitted).toBeGreaterThan(0);
        expect(venueOld([limitEntry(LONG, 59_900, admitted)])).toBeLessThanOrEqual(100 + 1e-9);
        // one riding no stop has none
        expect(decide(reserved, limitBuy(59_900, 1))).toMatchObject({ kind: 'refuse', reason: 'noStop' });
      }
      // an entry with neither a readable bracket nor a record still refuses; with a record it prices there
      const unknown = limitEntry(LONG, 59_800, 0.01, { id: 'x' });
      expect(
        decide(
          withReservations(book([unknown]), state, ACCOUNT, SYMBOL),
          limitBuy(59_900, 1, { attachedStop: 59_000 }),
        ),
      ).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
      const recorded = withReservations(book([unknown], { long: 58_000 }), state, ACCOUNT, SYMBOL);
      expect(readEnforcedRiskBudget(recorded, LONG)?.committedLoss).toBeGreaterThan(used + 0.01 * (59_800 - 58_000));
    });
  });

  it("lead: a second send inside an amend's cancel-and-replace gap never takes committed loss past the max loss", () => {
    // A resting buy, held by its send or by a resting reservation (from the first gate or the amend's own), is
    // amended up or down in price and size. Before the amend it may have filled part at its old price, shown in
    // its row but unheard, in the store or not. The amend is in flight, accepted or timed out, and a venue read
    // issued after the answer may show the order live. Its row is gone (the cancel-and-replace gap), still at the
    // old terms, or at the new. A second opening send is then gated in cap mode and reserved. In every venue state
    // that book allows, committed loss stays within the max loss.
    const RUNS = 6_000;
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    const stats = { admitted: 0, lowering: 0, adding: 0, gap: 0, filledOld: 0, readAfterTimeout: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(700_000 + run);
      const pick = (n: number) => Math.floor(random() * n);
      const position = pick(3) * 0.01;
      const old = { price: 59_100 + pick(890), size: (1 + pick(40)) * 0.001 };
      const next = { price: 59_100 + pick(890), size: (1 + pick(40)) * 0.001 };
      const filled = random() < 0.5 ? pick(Math.round(old.size / 0.001)) * 0.001 : 0;
      const inStore = random() < 0.5;
      // a read issued after the answer: the positions read after it, now in the store, hold the earlier fills
      const readAfterAnswer = random() < 0.4;
      if (filled > 0) stats.filledOld++;
      // sends ride the stop (bracket null); a resting reservation's stop is unknown, priced at the record (round 15)
      const book = (orders: Order[], extraEntries: EnforcedRiskWorkingEntry[] = [], held = position) =>
        enforcedRiskBook({
          positions: held > 0 ? [openPosition(LONG, held, 60_000)] : [],
          orders: [STOP, ...orders],
          extraEntries,
          farthestBrackets: { long: 59_000 },
        });
      const store = position + (inStore || readAfterAnswer ? filled : 0);
      const oldRow = limitEntry(LONG, old.price, old.size, {
        id: 'v1',
        clientOrderId: 'c1',
        remaining: old.size - filled,
        filled,
      });
      const newRow = limitEntry(LONG, next.price, filled + next.size, {
        id: 'v1',
        clientOrderId: 'c1',
        remaining: next.size,
        filled,
      });
      const holder = pick(3);
      let state = NO_RESERVATIONS;
      if (holder === 0) {
        state = reserveSend(state, send('c1', old.size, { price: old.price, marketFilled: false, bracketStop: null }));
        state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      } else {
        // reserved at the first gate, or at the amend's own gate when the order appeared since
        state = reserveRestingEntries(state, book([oldRow], [], store), ACCOUNT, SYMBOL, {
          at: holder,
          hedged: false,
        });
      }
      state = reserveAmend(state, amendOf('a1', next.price, next.size, { clientOrderId: 'c1', nativeFilled: filled }));
      const answer = pick(3);
      if (answer === 1) state = acknowledgeSend(state, 'a1', { readAfter: 3, accepted: true });
      if (answer === 2) state = acknowledgeSend(state, 'a1', { readAfter: 3 });
      if (answer !== 0 && readAfterAnswer) {
        state = applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: 4,
          orders: [{ id: 'v1', clientOrderId: 'c1', status: OrderStatus.Open, side: OrderSide.Buy }],
          positions: { net: store },
        });
        if (answer === 2) stats.readAfterTimeout++;
      }
      const shown = pick(3);
      const rows = shown === 0 ? [] : [shown === 1 ? oldRow : newRow];
      const outcome = enforceOpeningRisk(
        withReservations(book(rows, [], store), state, ACCOUNT, SYMBOL),
        marketBuy(60_000, 1),
        'cap',
      );
      if (!outcome.send) continue;
      stats.admitted++;
      if (shown === 0) stats.gap++;
      const restingLoss = (terms: typeof old) =>
        readEnforcedRiskBudget(book([limitEntry(LONG, terms.price, terms.size)]), LONG)?.committedLoss ?? NaN;
      if (restingLoss(next) < restingLoss(old)) stats.lowering++;
      else stats.adding++;
      // reserved, the gate's own book stays within the max loss
      const second = reserveSend(state, send('c2', outcome.nativeSize, { bracketStop: outcome.sends[0].bracketStop }));
      const counted = readEnforcedRiskBudget(withReservations(book(rows, [], store), second, ACCOUNT, SYMBOL), LONG);
      // The venue's answer, not the row, says which terms may be live: an amend pending or not accepted may never
      // have applied, whether its row shows the old terms or none. After a timeout the host has reverted any
      // optimistic row (a host premise), so a row then at the new terms is the venue's own.
      const venueStates = answer === 1 || (answer === 2 && shown === 2) ? [next] : [old, next];
      for (const terms of venueStates) {
        const remaining = terms === old ? old.size - filled : next.size;
        const truth = readEnforcedRiskBudget(
          enforcedRiskBook({
            positions: [
              ...(position > 0 ? [openPosition(LONG, position, 60_000)] : []),
              // what it filled before the amend is in the venue's position at the old price, its fee paid
              ...(filled > 0 ? [openPosition(LONG, filled, old.price, LINEAR_BTCUSDT, { id: 'filled' })] : []),
            ],
            orders: [STOP],
            extraEntries: [
              { side: OrderSide.Buy, price: terms.price, nativeSize: remaining, marketFilled: false, stop: null },
              { side: OrderSide.Buy, price: 60_000, nativeSize: outcome.nativeSize, marketFilled: true, stop: null },
            ],
          }),
          LONG,
        );
        if (
          !counted ||
          !truth ||
          truth.committedLoss > truth.maxLoss * (1 + 1e-9) ||
          counted.committedLoss > counted.maxLoss * (1 + 1e-9)
        ) {
          throw new Error(
            `run ${run}: ${JSON.stringify({ position, old, next, filled, inStore, holder, answer, shown, outcome, counted, truth })}`,
          );
        }
      }
    }
    expect(stats.admitted).toBeGreaterThan(RUNS / 4);
    expect(stats.lowering).toBeGreaterThan(RUNS / 10);
    expect(stats.adding).toBeGreaterThan(RUNS / 10);
    expect(stats.gap).toBeGreaterThan(RUNS / 20);
    expect(stats.filledOld).toBeGreaterThan(RUNS / 4);
    expect(stats.readAfterTimeout).toBeGreaterThan(RUNS / 20);
  }, 120_000);

  it('CodeRabbit: a reservation of any positive size counts until its own evidence releases it', () => {
    const tiny = 1e-10;
    let state = reserveAll(send('c1', tiny));
    expect(counted(state)).toBe(tiny);
    // answered but still open at the venue, with a position that never moved: still held
    state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    const open = { id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy };
    expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(1, 0, [open]))).toEqual(state);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0 })).toBe(state);
    // its own fill releases it once the position holds it
    state = recordFill(state, fill('v1', tiny, 2), 0);
    expect(counted(state)).toBe(tiny);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: tiny })).toEqual(NO_RESERVATIONS);
    // half filled: the other half still counts
    let half = recordFill(reserveAll(send('c2', 2 * tiny)), fill('c2', tiny, 1), 0);
    half = absorbFills(half, ACCOUNT, SYMBOL, { net: 2 * tiny });
    expect(held(half)).toEqual(['c2']);
    expect(counted(half)).toBeCloseTo(tiny, 20);
  });

  // Each seed's runs are split between two cases, alternate runs each, so every case is a sample of the whole.
  const ledgerCensus = new Map<number, { parts: Set<number>; stats: Record<string, number> }>();
  it.each([1, 20_000_001].flatMap((seed) => [0, 1].map((part) => [seed, part + 1] as const)))(
    'never undercounts concurrent opening sends, over random fills, closes, amends, cancels, reads and evidence order (seed %i, part %i of 2)',
    { timeout: 600_000, meta: { testBudget: { runsEnv: 'RISK_LEDGER_RUNS', reason: 'Full concurrent reservation-ledger sweep.' } } },
    (seed, part) => {
      // A venue simulator in one-way or hedge mode: 2-5 overlapping opening sends on either side, each placed,
      // refused or silently lost. Placed ones fill in random chunks and may be cancelled or amended (several
      // amends in flight, by venue id before the ack included). Reduce-only closes and stop or take-profit
      // fills trim the position at any time, idle stretches with nothing held included. The page hears fills
      // in any order (some never; a close before any frame that holds it), the store position lands any later
      // prefix of the executions, rows appear, go stale or vanish, venue reads are issued at random times
      // (some without the leg's position) and land later, and the trader clears finished sends, whether or
      // not their fills were heard or landed. Some runs trade 1e-10 lots. Orders resting before the ledger started may show
      // fills the store has not landed yet. Amends move toward or away from the market, and an amend of an order
      // no reservation holds reserves its resting row first. Some entries are conditional, and their amends can
      // drag the trigger past the stop. Some runs stall: amends are lost, rows vanish and fill events go missing.
      // In some one-way runs unsized reduce-only closes go out, their fills often unheard, and some runs share the
      // ledger with another account resting the same venue ids. After every step, on each side, the book the gate
      // reads must cover what the venue may still put on the trade, in size and in committed loss, and no
      // reservation leaves (other than by a Clear) while its order may still fill or before the store holds its fills.
      // Previously 40_000 runs took 105–110 s per seed in SDK checks (48968043239), and 20_000 took
      // 107–130 s per seed (160933252401), hence the split. RISK_LEDGER_RUNS=40000 retains the full sweep.
      const RUNS = Number(process.env.RISK_LEDGER_RUNS ?? 20_000);
      const PARTS = 2;
      const STOP_LONG = stopOrder(LONG, 59_000, 0, { id: 'stop-long' });
      const STOP_SHORT = stopOrder(SHORT, 61_000, 0, { id: 'stop-short' });
      const RECORD = { long: 59_000, short: 61_000 };
      const VENUE_STOPS = [
        { id: 'stop-long', status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true },
        { id: 'stop-short', status: OrderStatus.Open, side: OrderSide.Buy, reduceOnly: true },
      ];
      const stats = {
        steps: 0,
        lossChecks: 0,
        absorbed: 0,
        absorbedBesideHeld: 0,
        read: 0,
        notSent: 0,
        cleared: 0,
        maxSends: 0,
        hedgeRuns: 0,
        tinyRuns: 0,
        sellSends: 0,
        closes: 0,
        idleCloses: 0,
        amends: 0,
        amendsBeforeAck: 0,
        amendsOverlapping: 0,
        amendsCreated: 0,
        amendsReverted: 0,
        amendsLowering: 0,
        preexisting: 0,
        preexistingAhead: 0,
        conditional: 0,
        pastStop: 0,
        stalledRuns: 0,
        unsizedCloses: 0,
        unsizedUnheard: 0,
        decoyRuns: 0,
        releases: 0,
        entryStopAmends: 0,
        confirmedEntryStops: 0,
        unconfirmedEntryStops: 0,
        refusedEntryStops: 0,
      };
      for (let run = part - 1; run < RUNS; run += PARTS) {
        // Use bin midpoints across the original 40k seeds to retain broad census coverage.
        const sample = RUNS < 40_000 ? Math.floor(((run + 0.5) * 40_000) / RUNS) : run;
        const random = seededRandom(sample + seed);
        const pick = (n: number) => Math.floor(random() * n);
        const hedge = random() < 0.3;
        const LOT = random() < 0.15 ? 1e-10 : 0.001;
        const EPS = LOT * 1e-6;
        const mix = random();
        const count = 2 + pick(4);
        const idleUntil = pick(12);
        const stalls = random() < 0.25;
        const closers = !hedge && random() < 0.4;
        const decoy = random() < 0.3;
        stats.maxSends = Math.max(stats.maxSends, count);
        if (hedge) stats.hedgeRuns++;
        if (LOT < 0.001) stats.tinyRuns++;
        if (stalls) stats.stalledRuns++;
        if (decoy) stats.decoyRuns++;
        type Amend = {
          id: string;
          price: number;
          trigger?: number;
          total: number;
          venue: 'pending' | 'applied' | 'refused' | 'lost';
          answered: boolean;
          bracketStop?: number;
        };
        type Row = { remaining: number; status: OrderStatus; price: number; trigger?: number; amount: number };
        type Send = {
          id: string;
          vid: string;
          side: OrderSide;
          leg: ReservationLeg;
          size: number;
          price: number;
          /** A conditional entry's activation trigger; it executes at `price`. */
          trigger?: number;
          hostSize: number;
          hostPrice: number;
          hostTrigger?: number;
          market: boolean;
          clientId: boolean;
          /** Resting before the ledger started: placed with the mode off, before a reload, or elsewhere. */
          preexisting: boolean;
          /** Its earlier fills are executions the store has not landed yet, rather than in the start position. */
          ahead: boolean;
          admitted: boolean;
          venue: 'pending' | 'placed' | 'refused' | 'lost';
          acked: boolean;
          ackedVid: boolean;
          filled: number;
          cancelled: boolean;
          row: Row | null;
          amends: Amend[];
          bracket: number | null;
        };
        const sends: Send[] = Array.from({ length: count }, (_, i) => {
          const side =
            mix < 0.2 ? OrderSide.Buy : mix < 0.4 ? OrderSide.Sell : random() < 0.5 ? OrderSide.Buy : OrderSide.Sell;
          const buy = side === OrderSide.Buy;
          if (!buy) stats.sellSends++;
          const preexisting = random() < 0.15;
          const market = !preexisting && random() < 0.4;
          const size = (1 + pick(4)) * LOT;
          const price = market ? 60_000 : buy ? 59_900 + pick(99) : 60_001 + pick(99);
          const trigger = !market && random() < 0.25 ? (buy ? 59_900 + pick(99) : 60_001 + pick(99)) : undefined;
          if (preexisting) stats.preexisting++;
          if (trigger !== undefined) stats.conditional++;
          // it may have filled before: in the starting position, or still ahead of the store
          const filled = preexisting ? pick(Math.round(size / LOT)) * LOT : 0;
          const ahead = filled > 0 && random() < 0.5;
          if (ahead) stats.preexistingAhead++;
          return {
            id: `c${i}`,
            vid: `v${i}`,
            side,
            leg: hedge ? (buy ? 'long' : 'short') : 'net',
            size,
            price,
            trigger,
            hostSize: size,
            hostPrice: price,
            hostTrigger: trigger,
            market,
            clientId: random() < 0.8,
            preexisting,
            ahead,
            admitted: preexisting,
            venue: preexisting ? 'placed' : 'pending',
            acked: preexisting,
            ackedVid: preexisting,
            filled,
            bracket: null,
            cancelled: false,
            row: preexisting
              ? { remaining: size - filled, status: OrderStatus.Open, price, trigger, amount: size }
              : null,
            amends: [],
          };
        });
        const legs: ReservationLeg[] = hedge ? ['long', 'short'] : ['net'];
        const start: Partial<Record<ReservationLeg, number>> = hedge
          ? { long: pick(4) * LOT, short: pick(4) * LOT }
          : { net: (pick(7) - 3) * LOT };
        type Execution = {
          send: number;
          /** An unsized close's execution: the index of its close. */
          close?: number;
          leg: ReservationLeg;
          signed: number;
          price: number;
          lost: boolean;
          heard: boolean;
        };
        const executions: Execution[] = sends.flatMap((s, i) =>
          s.ahead
            ? [
                {
                  send: i,
                  leg: s.leg,
                  signed: s.leg === 'net' && s.side === OrderSide.Sell ? -s.filled : s.filled,
                  price: s.price,
                  lost: random() < 0.3,
                  heard: false,
                },
              ]
            : [],
        );
        type Close = {
          id: string;
          vid: string;
          side: OrderSide;
          venue: 'pending' | 'placed' | 'refused' | 'lost';
          acked: boolean;
        };
        const closes: Close[] = [];
        let landed = 0;
        let clock = 0;
        let state = NO_RESERVATIONS;
        type Snapshot = {
          issuedAt: number;
          orders: ReservationVenueRead['orders'];
          executed: number;
          positions: boolean;
        };
        const reads: Snapshot[] = [];
        type Leg = { size: number; entry: number };
        // each leg after the first `n` executions; a reduce leaves the average entry where it was
        const positionAfter = (n: number) => {
          const at = Object.fromEntries(legs.map((leg) => [leg, { size: start[leg] ?? 0, entry: 60_000 }])) as Record<
            ReservationLeg,
            Leg
          >;
          for (const e of executions.slice(0, n)) {
            const p = at[e.leg];
            const next = p.size + e.signed;
            if (Math.abs(p.size) <= EPS || Math.sign(e.signed) === Math.sign(p.size)) {
              const was = Math.abs(p.size);
              p.entry = (was * p.entry + Math.abs(e.signed) * e.price) / (was + Math.abs(e.signed));
            } else if (Math.sign(next) === -Math.sign(p.size) && Math.abs(next) > EPS) p.entry = e.price;
            p.size = next;
          }
          return at;
        };
        const positionsOf = (at: Record<ReservationLeg, Leg>) => {
          if (hedge) {
            const hedged = { positionMode: PositionMode.Hedged };
            return [
              ...(at.long.size > EPS ? [openPosition(LONG, at.long.size, at.long.entry, LINEAR_BTCUSDT, hedged)] : []),
              ...(at.short.size > EPS
                ? [openPosition(SHORT, at.short.size, at.short.entry, LINEAR_BTCUSDT, hedged)]
                : []),
            ];
          }
          if (at.net.size > EPS) return [openPosition(LONG, at.net.size, at.net.entry)];
          return at.net.size < -EPS ? [openPosition(SHORT, -at.net.size, at.net.entry)] : [];
        };
        // one-way: this side's resting entries earn no closing credit, so only a position on it counts
        const onSide = (at: Record<ReservationLeg, Leg>, side: OrderSide) =>
          hedge
            ? at[side === OrderSide.Buy ? 'long' : 'short'].size
            : Math.max(0, side === OrderSide.Buy ? at.net.size : -at.net.size);
        const opening = (s: Send, size: number) => (s.leg === 'net' && s.side === OrderSide.Sell ? -size : size);
        const isOpen = (s: Send) => s.venue === 'placed' && !s.cancelled && s.filled < s.size - EPS;
        const venueRemaining = (s: Send) =>
          !s.admitted ? 0 : s.venue === 'pending' ? s.size : isOpen(s) ? s.size - s.filled : 0;
        const reservationOf = (s: Send) => (s.preexisting ? restingId(s.vid) : s.id);
        const holds = (id: string) => state.sends.some((r) => r.sendId === id);
        const ours = (st: EnforcedRiskReservations) => ({
          sends: st.sends.filter((r) => r.account === ACCOUNT),
          journals: st.journals.filter((j) => j.account === ACCOUNT),
        });
        // what the trader cleared leaves by a Clear; every other release must be backed by the venue
        const clearedIds = new Set<string>();
        const heldNow = () => new Set(ours(state).sends.map((r) => r.sendId));
        let heldBefore = new Set<string>();
        // the first gate after load reserves what was already resting; later gates may run it again
        const reserveResting = () => {
          const book = enforcedRiskBook({ positions: positionsOf(positionAfter(landed)), orders: rows() });
          state = reserveRestingEntries(state, book, ACCOUNT, SYMBOL, { at: clock, hedged: hedge });
        };
        const rows = () =>
          sends.flatMap((s) =>
            s.row
              ? [
                  limitEntry(s.side === OrderSide.Buy ? LONG : SHORT, s.row.trigger ?? s.row.price, s.row.amount, {
                    id: s.row.status === OrderStatus.Creating ? `ghost-${s.id}` : s.vid,
                    clientOrderId: s.clientId ? s.id : undefined,
                    remaining: s.row.remaining,
                    filled: s.row.amount - s.row.remaining,
                    status: s.row.status,
                    type: s.market
                      ? OrderType.Market
                      : s.row.trigger !== undefined
                        ? OrderType.Conditional
                        : OrderType.Limit,
                    ...(s.row.trigger !== undefined ? { extra: { conditionalOrderPrice: s.row.price } } : {}),
                  }),
                ]
              : [],
          );
        const rowOf = (s: Send, status = OrderStatus.Open): Row => ({
          remaining: s.size - s.filled,
          status,
          price: s.price,
          trigger: s.trigger,
          amount: s.size,
        });
        const check = (after: string) => {
          stats.steps++;
          const store = positionAfter(landed);
          const venue = positionAfter(executions.length);
          const book = withReservations(
            enforcedRiskBook({
              positions: positionsOf(store),
              orders: [STOP_LONG, STOP_SHORT, ...rows()],
              farthestBrackets: RECORD,
            }),
            state,
            ACCOUNT,
            SYMBOL,
          );
          const fail = (what: string) =>
            new Error(
              `run ${run} (sample ${sample}), after ${after}: ${what}: ${JSON.stringify({ hedge, LOT, start, sends, executions, landed, state })}`,
            );
          for (const side of [OrderSide.Buy, OrderSide.Sell]) {
            // an unsized close in flight opens nothing: the walk never prices it, so neither does this
            const working =
              book.orders
                .filter((o) => isWorkingOpeningOrder(o, side))
                .reduce((t, o) => t + book.nativeRemaining(o), 0) +
              (book.extraEntries ?? [])
                .filter((e) => e.side === side && !e.closeOnly)
                .reduce((t, e) => t + e.nativeSize, 0);
            const truth = sends.filter((s) => s.side === side).reduce((t, s) => t + venueRemaining(s), 0);
            const countedReach = onSide(store, side) + working;
            const venueReach = onSide(venue, side) + truth;
            if (countedReach < venueReach - EPS)
              throw fail(`${side} counts ${countedReach}, the venue may reach ${venueReach}`);
          }
          // the walk itself treats sizes under 1e-9 as flat, so 1e-10 lots are checked in size only
          if (random() < 0.25 && LOT >= 0.001) {
            stats.lossChecks++;
            const trueBook = enforcedRiskBook({
              positions: positionsOf(venue),
              orders: [STOP_LONG, STOP_SHORT],
              farthestBrackets: RECORD,
              extraEntries: sends
                .filter((s) => venueRemaining(s) > EPS)
                .map((s) => ({
                  side: s.side,
                  price: s.price,
                  nativeSize: venueRemaining(s),
                  marketFilled: s.market,
                  ...(s.trigger !== undefined ? { trigger: s.trigger } : {}),
                  stop: s.bracket,
                })),
            });
            for (const side of [LONG, SHORT]) {
              const countedLoss = readEnforcedRiskBudget(book, side)?.committedLoss;
              const trueLoss = readEnforcedRiskBudget(trueBook, side)?.committedLoss;
              // float noise only: one lot here is about $1 of loss
              if (countedLoss === undefined || trueLoss === undefined || countedLoss < trueLoss * (1 - 1e-6)) {
                throw fail(`${side} committed loss ${countedLoss}, true ${trueLoss}`);
              }
            }
          }
          // a release the trader did not make: its order can no longer fill, and the store holds all it filled
          const now = heldNow();
          for (const id of heldBefore) {
            if (now.has(id) || clearedIds.has(id)) continue;
            stats.releases++;
            const s = sends.find((o) => o.id === id || restingId(o.vid) === id);
            const c = closes.find((o) => o.id === id);
            const mine = (e: Execution) =>
              s ? e.close === undefined && sends[e.send] === s : e.close === closes.indexOf(c as Close);
            const unlanded = executions.slice(landed).some(mine);
            const mayFill = s ? venueRemaining(s) > EPS : c?.venue === 'pending';
            // a send's row re-reserved under its resting id still holds it
            const rereserved = s && !s.preexisting && now.has(restingId(s.vid));
            if ((mayFill || unlanded) && !rereserved)
              throw fail(`${id} released while it ${mayFill ? 'may still fill' : 'has fills the store lacks'}`);
          }
          heldBefore = now;
        };
        const tally = (before: EnforcedRiskReservations, key: 'absorbed' | 'read' | 'notSent' | 'cleared') => {
          stats[key] += Math.max(0, before.sends.length - state.sends.length);
        };
        const land = (to: number) => {
          landed = Math.max(landed, to);
          const before = state;
          const at = positionAfter(landed);
          state = absorbFills(state, ACCOUNT, SYMBOL, Object.fromEntries(legs.map((leg) => [leg, at[leg].size])));
          // a fill released its send while another send stayed held
          if (ours(state).sends.length > 0 && state.sends.length < before.sends.length) stats.absorbedBesideHeld++;
          tally(before, 'absorbed');
        };
        const hear = (e: Execution) => {
          e.heard = true;
          const c = e.close === undefined ? undefined : closes[e.close];
          const s = c ? undefined : sends[e.send];
          const side =
            e.leg === 'short'
              ? e.signed > 0
                ? OrderSide.Sell
                : OrderSide.Buy
              : e.signed > 0
                ? OrderSide.Buy
                : OrderSide.Sell;
          state = recordFill(
            state,
            {
              account: ACCOUNT,
              symbol: SYMBOL,
              leg: e.leg,
              side,
              nativeSize: Math.abs(e.signed),
              price: e.price,
              orderId: c ? c.vid : s ? s.vid : 'close',
              clientOrderId: c ? c.id : s?.clientId ? s.id : undefined,
              heardAt: clock,
            },
            positionAfter(landed)[e.leg].size,
          );
        };
        const execute = (i: number, size: number, price: number) => {
          const s = sends[i];
          s.filled += size;
          const lost = random() < (stalls ? 0.2 : 0.05);
          executions.push({ send: i, leg: s.leg, signed: opening(s, size), price, lost, heard: false });
        };
        // written in the same step as the check that admitted it
        const admit = (s: Send) => {
          s.admitted = true;
          state = reserveSend(state, {
            sendId: s.id,
            clientIds: s.clientId ? [s.id] : [],
            account: ACCOUNT,
            symbol: SYMBOL,
            side: s.side,
            leg: s.leg,
            price: s.price,
            nativeSize: s.size,
            marketFilled: s.market,
            ...(s.trigger !== undefined ? { trigger: s.trigger } : {}),
            // admitted beside the stops, it rides them; a resting reservation's stop is unknown (round 15)
            bracketStop: null,
          });
          if (s.clientId && random() < 0.5) s.row = rowOf(s, OrderStatus.Creating);
        };
        const actions: (() => boolean)[] = [
          // admit, after an opening stretch with nothing held
          () => {
            const s = sends.find((o) => !o.admitted);
            if (!s || clock <= idleUntil) return false;
            admit(s);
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
            // a market send fills at once, in one or two executions, at or better than its assumed fill
            if (s.venue === 'placed' && s.market) {
              const first = s.size > LOT && random() < 0.5 ? LOT : s.size;
              for (const size of first < s.size ? [first, s.size - first] : [first]) {
                execute(i, size, s.side === OrderSide.Buy ? 60_000 - pick(5) : 60_000 + pick(5));
              }
            }
            return true;
          },
          // the answer, or a timeout; nothing still in flight can land after readAfter
          () => {
            const ready = sends.filter((o) => o.admitted && !o.acked && o.venue !== 'pending' && holds(o.id));
            if (ready.length === 0) return false;
            const s = ready[pick(ready.length)];
            s.acked = true;
            const before = state;
            if (s.venue === 'refused' && random() < 0.6) {
              state = releaseNotSent(state, s.id);
              tally(before, 'notSent');
            } else {
              const venueOrderIds = s.venue === 'placed' && random() < 0.85 ? [s.vid] : [];
              s.ackedVid = venueOrderIds.length > 0;
              state = acknowledgeSend(state, s.id, { venueOrderIds, readAfter: clock + 1 + pick(3) });
            }
            return true;
          },
          // a fill, its event maybe lost
          () => {
            const open = sends.map((o, i) => [o, i] as const).filter(([o]) => isOpen(o));
            if (open.length === 0) return false;
            const [s, i] = open[pick(open.length)];
            const lots = Math.round((s.size - s.filled) / LOT);
            execute(i, (1 + pick(lots)) * LOT, s.price);
            return true;
          },
          () => {
            const open = sends.filter(isOpen);
            if (open.length === 0) return false;
            open[pick(open.length)].cancelled = true;
            return true;
          },
          // a reduce-only close, stop or take profit: heard before any frame that holds it
          () => {
            const venue = positionAfter(executions.length);
            const open = legs.filter((leg) => Math.abs(venue[leg].size) >= LOT - EPS);
            if (open.length === 0 || random() < 0.5) return false;
            const leg = open[pick(open.length)];
            const size = venue[leg].size;
            const close = (1 + pick(Math.round(Math.abs(size) / LOT))) * LOT;
            const e: Execution = {
              send: -1,
              leg,
              signed: -Math.sign(size) * close,
              price: 60_000,
              lost: false,
              heard: false,
            };
            executions.push(e);
            hear(e);
            stats.closes++;
            if (ours(state).sends.length === 0) stats.idleCloses++;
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
            if (random() < (stalls ? 0.5 : 0.3)) s.row = null;
            else if (isOpen(s)) s.row = rowOf(s);
            else if (s.venue !== 'pending') s.row = null;
            return true;
          },
          // a venue read is issued now, and lands later
          () => {
            reads.push({
              issuedAt: clock,
              orders: [
                ...VENUE_STOPS,
                ...sends.filter(isOpen).map((o) => ({
                  id: o.vid,
                  ...(o.clientId ? { clientOrderId: o.id } : {}),
                  status: OrderStatus.Open,
                  side: o.side,
                })),
              ],
              executed: executions.length,
              positions: random() < 0.9,
            });
            return true;
          },
          () => {
            if (reads.length === 0) return false;
            const [snapshot] = reads.splice(pick(reads.length), 1);
            if (snapshot.positions) landed = Math.max(landed, snapshot.executed);
            const at = positionAfter(snapshot.executed);
            const before = state;
            state = applyVenueRead(state, ACCOUNT, SYMBOL, {
              issuedAt: snapshot.issuedAt,
              orders: snapshot.orders,
              positions: snapshot.positions ? Object.fromEntries(legs.map((leg) => [leg, at[leg].size])) : {},
            });
            tally(before, 'read');
            return true;
          },
          // the trader clears a send the venue has finished, its fills heard, landed or neither
          () => {
            const done = [
              ...sends.filter((o) => holds(reservationOf(o)) && o.venue !== 'pending' && !isOpen(o)).map(reservationOf),
              ...closes.filter((o) => holds(o.id) && o.venue !== 'pending').map((o) => o.id),
            ];
            if (done.length === 0 || random() < 0.8) return false;
            const before = state;
            const id = done[pick(done.length)];
            clearedIds.add(id);
            state = clearReservation(state, id, clock);
            tally(before, 'cleared');
            return true;
          },
          // a risk-adding amend of a resting order the page can address: by its row or the ack's venue id
          () => {
            const able = sends.filter(
              (o) => o.venue === 'placed' && !o.market && (o.ackedVid || o.row?.status === OrderStatus.Open),
            );
            if (able.length === 0) return false;
            const s = able[pick(able.length)];
            const view = s.row?.status === OrderStatus.Open ? s.row : null;
            const shownFilled = view ? view.amount - view.remaining : 0;
            const buy = s.side === OrderSide.Buy;
            const activation = buy
              ? Math.min(s.hostPrice, s.hostTrigger ?? s.hostPrice)
              : Math.max(s.hostPrice, s.hostTrigger ?? s.hostPrice);
            const oldBracket = ours(state).sends.find((held) => held.venueOrderIds.includes(s.vid))?.bracketStop;
            const changesStop =
              oldBracket == null && random() < 0.35 && (buy ? activation > 59_002 : activation < 60_998);
            const bracketStop = changesStop
              ? buy
                ? 59_001 + pick(Math.floor(activation - 59_001))
                : 60_999 - pick(Math.floor(60_999 - activation))
              : undefined;
            // toward the market adds risk; away from it, toward the stop, lowers it. A trigger can pass the stop;
            // the limit, where it executes, stays near the market, since this venue's price never moves
            const lowering = random() < 0.4;
            const direction = lowering ? -1 : 1;
            const toward = (from: number, step: number) =>
              buy ? Math.min(59_999, from + step) : Math.max(60_001, from - step);
            const price = changesStop ? s.hostPrice : toward(s.hostPrice, direction * (1 + pick(40)));
            const trigger = changesStop
              ? s.hostTrigger
              : s.hostTrigger === undefined
                ? undefined
                : toward(s.hostTrigger, direction * (1 + pick(1_500)));
            const total = changesStop ? s.hostSize : Math.max(shownFilled + LOT, s.hostSize + (pick(4) - 1) * LOT);
            const amendId = `${s.id}-a${s.amends.length}`;
            // the amend's gate reserves resting rows no reservation holds, as every gate may
            const before = state.sends.length;
            reserveResting();
            const amend: ReservationAmend = {
              amendId,
              venueOrderId: s.vid,
              ...(s.clientId ? { clientOrderId: s.id } : {}),
              account: ACCOUNT,
              symbol: SYMBOL,
              side: s.side,
              leg: s.leg,
              price,
              ...(trigger !== undefined ? { trigger } : {}),
              marketFilled: false,
              nativeFilled: shownFilled,
              nativeRemaining: total - shownFilled,
              ...(bracketStop === undefined ? {} : { bracketStop }),
            };
            try {
              state = reserveAmend(state, amend);
            } catch (error) {
              // its order is reserved nowhere and shows no row to reserve: the host does not send it
              if (error instanceof EnforcedRiskReservationError && error.code === 'notReserved') return true;
              throw error;
            }
            if (s.amends.some((a) => !a.answered)) stats.amendsOverlapping++;
            if (!s.acked) stats.amendsBeforeAck++;
            s.amends.push({
              id: amendId,
              price,
              trigger,
              total,
              venue: 'pending',
              answered: false,
              ...(bracketStop === undefined ? {} : { bracketStop }),
            });
            if (bracketStop !== undefined) stats.entryStopAmends++;
            if (trigger !== undefined && (buy ? trigger < 59_000 : trigger > 61_000)) stats.pastStop++;
            s.hostPrice = price;
            s.hostTrigger = trigger;
            s.hostSize = total;
            stats.amends++;
            if (lowering) stats.amendsLowering++;
            if (state.sends.length > before) stats.amendsCreated++;
            return true;
          },
          // the venue applies an order's amends in the order sent
          () => {
            const waiting = sends.filter((o) => o.amends.some((a) => a.venue === 'pending'));
            if (waiting.length === 0) return false;
            const s = waiting[pick(waiting.length)];
            const amend = s.amends.find((a) => a.venue === 'pending');
            if (!amend) return false;
            const r = random();
            if (r < (stalls ? 0.4 : 0.1)) amend.venue = 'lost';
            else if (r < 0.85 && isOpen(s) && amend.total > s.filled + EPS) {
              amend.venue = 'applied';
              s.size = amend.total;
              s.price = amend.price;
              s.trigger = amend.trigger;
              if (amend.bracketStop !== undefined) s.bracket = amend.bracketStop;
            } else amend.venue = 'refused';
            return true;
          },
          // an amend's answer, or its timeout
          () => {
            const ready = sends.flatMap((o) =>
              o.amends.filter((a) => a.venue !== 'pending' && !a.answered).map((a) => [o, a] as const),
            );
            if (ready.length === 0) return false;
            const [s, amend] = ready[pick(ready.length)];
            amend.answered = true;
            if (amend.venue === 'refused' && random() < 0.6) {
              const before = state;
              state = releaseNotSent(state, amend.id);
              if (state !== before) stats.amendsReverted++;
              if (amend.bracketStop !== undefined) stats.refusedEntryStops++;
            } else {
              // an applied amend is usually answered as accepted; otherwise it timed out
              const applied = amend.venue === 'applied';
              const accepted = applied && random() < 0.8;
              const confirmation =
                amend.bracketStop !== undefined && s.bracket === amend.bracketStop && random() < 0.8
                  ? {
                      stop: amend.bracketStop,
                      scope: random() < 0.8 ? ('order' as const) : ('position' as const),
                      replacesPrevious: random() < 0.9,
                    }
                  : undefined;
              const beforeBracket = ours(state).sends.find((held) => held.venueOrderIds.includes(s.vid))?.bracketStop;
              state = acknowledgeSend(state, amend.id, {
                venueOrderIds: applied && random() < 0.5 ? [s.vid] : [],
                readAfter: clock + 1 + pick(3),
                accepted,
                ...(confirmation ? { confirmedBracket: confirmation } : {}),
              });
              if (amend.bracketStop !== undefined) {
                const now = ours(state).sends.find((held) => held.venueOrderIds.includes(s.vid));
                if (beforeBracket == null && typeof now?.bracketStop === 'number') stats.confirmedEntryStops++;
                else stats.unconfirmedEntryStops++;
              }
            }
            return true;
          },
          // a later gate reserves resting rows again: idempotent, and stale rows only overcount
          () => {
            reserveResting();
            return true;
          },
          // one-way: an unsized reduce-only close goes out against the position the store shows
          () => {
            const net = positionAfter(landed).net?.size ?? 0;
            if (!closers || Math.abs(net) < LOT - EPS) return false;
            const c: Close = {
              id: `z${closes.length}`,
              vid: `vz${closes.length}`,
              side: net > 0 ? OrderSide.Sell : OrderSide.Buy,
              venue: 'pending',
              acked: false,
            };
            closes.push(c);
            state = reserveSend(state, {
              sendId: c.id,
              clientIds: [c.id],
              account: ACCOUNT,
              symbol: SYMBOL,
              side: c.side,
              leg: 'net',
              price: 60_000,
              nativeSize: 0,
              marketFilled: true,
              closeOnly: true,
            });
            stats.unsizedCloses++;
            return true;
          },
          // the venue takes it or not: it closes whatever is left of the position on its side, reduce-only
          () => {
            const pending = closes.filter((o) => o.venue === 'pending');
            if (pending.length === 0) return false;
            const c = pending[pick(pending.length)];
            const r = random();
            c.venue = r < 0.8 ? 'placed' : r < 0.9 ? 'refused' : 'lost';
            if (c.venue !== 'placed') return true;
            const net = positionAfter(executions.length).net.size;
            const closing = c.side === OrderSide.Sell ? Math.max(0, net) : Math.max(0, -net);
            if (closing <= EPS) return true;
            const lost = random() < 0.4;
            if (lost) stats.unsizedUnheard++;
            executions.push({
              send: -1,
              close: closes.indexOf(c),
              leg: 'net',
              signed: c.side === OrderSide.Sell ? -closing : closing,
              price: 60_000,
              lost,
              heard: false,
            });
            return true;
          },
          () => {
            const ready = closes.filter((o) => !o.acked && o.venue !== 'pending' && holds(o.id));
            if (ready.length === 0) return false;
            const c = ready[pick(ready.length)];
            c.acked = true;
            if (c.venue === 'refused' && random() < 0.6) state = releaseNotSent(state, c.id);
            else {
              const venueOrderIds = c.venue === 'placed' && random() < 0.85 ? [c.vid] : [];
              state = acknowledgeSend(state, c.id, { venueOrderIds, readAfter: clock + 1 + pick(3) });
            }
            return true;
          },
          // An unread entry's stop is replaced without changing its price or size; the answer may still be lost.
          () => {
            const able = sends.filter(
              (s) =>
                isOpen(s) &&
                !s.market &&
                s.row?.status === OrderStatus.Open &&
                s.row.price === s.price &&
                s.row.amount === s.size &&
                s.amends.every((amend) => amend.answered),
            );
            const s = able[pick(able.length)];
            if (!s || !s.row) return false;
            reserveResting();
            const held = ours(state).sends.find((r) => r.venueOrderIds.includes(s.vid));
            if (!held || held.pendingAmends || held.bracketStop != null) return false;
            const buy = s.side === OrderSide.Buy;
            const activation = buy ? Math.min(s.price, s.trigger ?? s.price) : Math.max(s.price, s.trigger ?? s.price);
            if (buy ? activation <= 59_002 : activation >= 60_998) return false;
            const bracketStop = buy
              ? 59_001 + pick(Math.floor(activation - 59_001))
              : 60_999 - pick(Math.floor(60_999 - activation));
            const amendId = `${s.id}-a${s.amends.length}`;
            const pending = reserveAmend(state, {
              amendId,
              venueOrderId: s.vid,
              account: ACCOUNT,
              symbol: SYMBOL,
              side: s.side,
              leg: s.leg,
              price: s.price,
              marketFilled: false,
              ...(s.trigger === undefined ? {} : { trigger: s.trigger }),
              nativeFilled: s.row.amount - s.row.remaining,
              nativeRemaining: s.row.remaining,
              bracketStop,
            });
            const roll = random();
            const accepted = roll < 0.55;
            const applied = accepted || (roll < 0.8 && random() < 0.5);
            if (applied) s.bracket = bracketStop;
            s.amends.push({
              id: amendId,
              price: s.price,
              trigger: s.trigger,
              total: s.size,
              bracketStop,
              venue: applied ? 'applied' : roll < 0.8 ? 'lost' : 'refused',
              answered: true,
            });
            stats.amends++;
            stats.entryStopAmends++;
            if (roll >= 0.8) {
              state = releaseNotSent(pending, amendId);
              stats.refusedEntryStops++;
            } else {
              state = acknowledgeSend(pending, amendId, {
                readAfter: clock + 1,
                ...(accepted
                  ? {
                      accepted: true,
                      confirmedBracket: { stop: bracketStop, scope: 'order' as const, replacesPrevious: true },
                    }
                  : {}),
              });
              if (accepted) stats.confirmedEntryStops++;
              else stats.unconfirmedEntryStops++;
            }
            return true;
          },
        ];
        // fills, their events and position frames come often; venue reads are rarer
        const weights = [2, 2, 2, 3, 1, 1.2, 3, 3, 1, 0.4, 0.4, 1, 0.8, 1, 1, 0.2, 0.5, 1, 1, 1];
        const total = weights.reduce((t, w) => t + w, 0);
        // another account shares the ledger and rests orders under the same venue ids
        if (decoy) {
          state = reserveRestingEntries(state, enforcedRiskBook({ orders: rows() }), 'decoy', SYMBOL, {
            at: clock,
            hedged: hedge,
          });
        }
        reserveResting();
        heldBefore = heldNow();
        check('ledger start');
        for (let step = 0; step < 70; step++) {
          clock++;
          let roll = random() * total;
          const action = weights.findIndex((w) => (roll -= w) < 0);
          if (actions[action]()) check(`action ${action} at step ${step}`);
        }
        // drain: every send and amend is decided and finished at the venue, every surviving event is heard
        // and landed, and a read issued after every readAfter lands
        for (const s of sends) {
          if (!s.admitted) admit(s);
          if (s.venue === 'pending') s.venue = 'lost';
          s.cancelled = true;
          for (const amend of s.amends) if (amend.venue === 'pending') amend.venue = 'lost';
        }
        for (const s of sends) {
          if (!s.acked && holds(s.id)) {
            s.acked = true;
            state = acknowledgeSend(state, s.id, { readAfter: clock });
          }
          for (const amend of s.amends) {
            if (amend.answered) continue;
            amend.answered = true;
            state = acknowledgeSend(state, amend.id, { readAfter: clock });
          }
        }
        for (const c of closes) {
          if (c.venue === 'pending') c.venue = 'lost';
          if (!c.acked && holds(c.id)) {
            c.acked = true;
            state = acknowledgeSend(state, c.id, { readAfter: clock });
          }
        }
        clock += 10;
        for (const e of executions) if (!e.heard && !e.lost) hear(e);
        land(executions.length);
        check('drain');
        // a close with no venue id waits for the trader: a live reduce-only stop is a read's only sight of it
        for (const r of ours(state).sends) {
          if (r.closeOnly && r.venueOrderIds.length === 0) {
            clearedIds.add(r.sendId);
            state = clearReservation(state, r.sendId, clock);
          }
        }
        check('closes cleared');
        clock++;
        const before = state;
        const at = positionAfter(executions.length);
        state = applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: clock,
          orders: VENUE_STOPS,
          positions: Object.fromEntries(legs.map((leg) => [leg, at[leg].size])),
        });
        tally(before, 'read');
        check('final read');
        expect(ours(state), `run ${run} (sample ${sample}): ${JSON.stringify({ state, executions, clock })}`).toEqual(NO_RESERVATIONS);
      }
      // The census covers the whole seed, so it is checked on both parts' totals once the second has run.
      const census = ledgerCensus.get(seed) ?? { parts: new Set<number>(), stats: { ...stats } };
      if (census.parts.size > 0)
        for (const key of Object.keys(stats) as (keyof typeof stats)[])
          census.stats[key] = key === 'maxSends' ? Math.max(census.stats[key], stats[key]) : census.stats[key] + stats[key];
      census.parts.add(part);
      ledgerCensus.set(seed, census);
      if (census.parts.size < PARTS) return;
      const total = census.stats;
      expect(total.maxSends).toBe(5);
      // both modes, both sides, tiny lots, closes while nothing is held, amends of every kind, older orders
      expect(total.hedgeRuns).toBeGreaterThan(RUNS / 5);
      expect(total.tinyRuns).toBeGreaterThan(RUNS / 10);
      expect(total.sellSends).toBeGreaterThan(RUNS);
      expect(total.idleCloses).toBeGreaterThan(RUNS / 10);
      expect(total.amendsOverlapping).toBeGreaterThan(RUNS / 4);
      expect(total.amendsBeforeAck).toBeGreaterThan(100);
      expect(total.amendsCreated).toBeGreaterThan(RUNS / 20);
      expect(total.amendsReverted).toBeGreaterThan(RUNS / 20);
      expect(total.amendsLowering).toBeGreaterThan(RUNS / 4);
      expect(total.preexisting).toBeGreaterThan(RUNS / 4);
      expect(total.preexistingAhead).toBeGreaterThan(RUNS / 20);
      // trigger entries dragged past the stop, stalls, unsized closes heard or not, and a shared ledger
      expect(total.conditional).toBeGreaterThan(RUNS / 2);
      expect(total.pastStop).toBeGreaterThan(RUNS / 50);
      expect(total.stalledRuns).toBeGreaterThan(RUNS / 5);
      expect(total.unsizedCloses).toBeGreaterThan(RUNS / 4);
      expect(total.unsizedUnheard).toBeGreaterThan(RUNS / 40);
      expect(total.decoyRuns).toBeGreaterThan(RUNS / 5);
      expect(total.releases).toBeGreaterThan(RUNS * 2);
      expect(total.steps).toBeGreaterThan(RUNS * 15);
      expect(total.lossChecks).toBeGreaterThan(RUNS * 3);
      // every release path is exercised, and fills release sends while others are still held
      expect(total.absorbed).toBeGreaterThan(RUNS / 8);
      expect(total.absorbedBesideHeld).toBeGreaterThan(RUNS / 20);
      expect(total.read).toBeGreaterThan(RUNS * 2);
      expect(total.notSent).toBeGreaterThan(RUNS / 12);
      expect(total.cleared).toBeGreaterThan(RUNS / 5);
      expect(total.entryStopAmends).toBeGreaterThan(RUNS / 10);
      expect(total.confirmedEntryStops).toBeGreaterThan(RUNS / 100);
      expect(total.unconfirmedEntryStops).toBeGreaterThan(RUNS / 100);
      expect(total.refusedEntryStops).toBeGreaterThan(RUNS / 100);
    },
  );

  it('TEAL-504: an unanswered amend counts both sets of terms, and the venue floor holds its order at one', () => {
    // a buy for 0.05 resting at 59,500, amended to 59,800 and unanswered: the venue holds one of the two. The gate
    // counts both; the floor walks the terms the row shows, or the first without a row, never both at once
    let state = reserveSend(
      NO_RESERVATIONS,
      send('c1', 0.05, { price: 59_500, marketFilled: false, bracketStop: 59_000 }),
    );
    state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    state = reserveAmend(state, amendOf('a1', 59_800, 0.05, { bracketStop: 59_000 }));
    const book = (orders: Order[]) =>
      enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 500 },
        positions: [openPosition(PositionSide.Long, 0.1, 60_000)],
        orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' }), ...orders],
        farthestBrackets: { long: 59_000 },
      });
    const row = limitEntry(PositionSide.Long, 59_500, 0.05, { id: 'v1', stopLoss: 59_000 });
    const alone = (price: number) =>
      readEnforcedRiskVenueFloor(
        book([limitEntry(PositionSide.Long, price, 0.05, { id: 'v1', stopLoss: 59_000 })]),
        PositionSide.Long,
      ) as number;
    // the row shows the old terms: the amend's layer is the other terms
    const shown = withReservations(book([row]), state, ACCOUNT, SYMBOL);
    expect(shown.extraEntries).toEqual([expect.objectContaining({ price: 59_800, alternateTerms: true })]);
    expect(readEnforcedRiskVenueFloor(shown, PositionSide.Long)).toBeCloseTo(alone(59_500), 9);
    // no row: both layers, the amend's the other terms
    const unshown = withReservations(book([]), state, ACCOUNT, SYMBOL);
    expect(unshown.extraEntries).toEqual([
      expect.not.objectContaining({ alternateTerms: true }),
      expect.objectContaining({ price: 59_800, alternateTerms: true }),
    ]);
    expect(readEnforcedRiskVenueFloor(unshown, PositionSide.Long)).toBeCloseTo(alone(59_500), 9);
    // the count walks both
    expect(readEnforcedRiskBudget(unshown, PositionSide.Long)?.committedLoss).toBeGreaterThan(
      Math.max(alone(59_500), alone(59_800)),
    );
  });

  describe('review round 13', () => {
    const BUFFER = 0.0005;
    /** One lot's loss at a stop, linear, fee 0.05% and buffer 5 bps; a stop through the fill exits there. */
    const longLoss = (fill: number, size: number, stop: number) => {
      const exit = Math.min(stop, fill) * (1 - BUFFER);
      return size * (fill - exit) + BUFFER * size * (fill + exit);
    };
    const shortLoss = (fill: number, size: number, stop: number) => {
      const exit = Math.max(stop, fill) * (1 + BUFFER);
      return size * (exit - fill) + BUFFER * size * (fill + exit);
    };
    const admitted = (decision: ReturnType<typeof decide>, requested: number) =>
      decision.kind === 'cap' ? decision.availableSize : decision.kind === 'fits' ? requested : 0;

    it('review A B1: a whole-position stop from a wide resting entry never takes a tight market add past the max loss', () => {
      // flat, no planned stop: a resting buy of 0.05 @ 59,900 with a 59,000 stop, then a market buy with 59,800
      const resting = limitEntry(LONG, 59_900, 0.05, { id: 'v1', stopLoss: 59_000 });
      const books = {
        'its row': enforcedRiskBook({ orders: [resting] }),
        'its reservation': withReservations(
          enforcedRiskBook(),
          reserveSend(NO_RESERVATIONS, send('c1', 0.05, { price: 59_900, marketFilled: false, bracketStop: 59_000 })),
          ACCOUNT,
          SYMBOL,
        ),
      };
      for (const [name, book] of Object.entries(books)) {
        const size = admitted(decide(book, marketBuy(60_000, 1, { attachedStop: 59_800 })), 1);
        // it used to cap at 0.158, for 220 against 100 once the resting entry fills last and its stop covers both
        expect(size, name).toBe(0.045);
        const wholePosition = longLoss(59_900, 0.05, 59_000) + longLoss(60_000 * (1 + BUFFER), size, 59_000);
        expect(wholePosition, name).toBeLessThanOrEqual(100);
        expect(wholePosition + longLoss(60_000 * (1 + BUFFER), 0.001, 59_000), name).toBeGreaterThan(100);
      }
    });

    it('review A B1: the same on the planned-stop path, and for a short', () => {
      // planned 59,800, the candidate rides it; the resting entry was sent with 59,000
      const planned = enforcedRiskBook({
        plannedStops: { long: 59_800 },
        farthestBrackets: { long: 59_000 },
        orders: [limitEntry(LONG, 59_900, 0.05, { id: 'v1', stopLoss: 59_000 })],
      });
      const outcome = enforceOpeningRisk(planned, marketBuy(60_000, 1), 'cap');
      expect(outcome).toMatchObject({ send: true, sends: [{ bracketStop: 59_800 }] });
      const size = outcome.send ? outcome.nativeSize : 0;
      expect(size).toBe(0.045);
      expect(longLoss(59_900, 0.05, 59_000) + longLoss(60_030, size, 59_000)).toBeLessThanOrEqual(100);
      // the mirror: a resting sell of 0.05 @ 60,100 with a 61,000 stop, then a market sell with 60,200
      const short = enforcedRiskBook({ orders: [limitEntry(SHORT, 60_100, 0.05, { id: 'v2', stopLoss: 61_000 })] });
      const sold = admitted(decide(short, marketSell(60_000, 1, { attachedStop: 60_200 })), 1);
      expect(sold).toBeGreaterThan(0);
      const truth = shortLoss(60_100, 0.05, 61_000) + shortLoss(60_000 * (1 - BUFFER), sold, 61_000);
      expect(truth).toBeLessThanOrEqual(100);
      expect(truth + shortLoss(60_000 * (1 - BUFFER), 0.001, 61_000)).toBeGreaterThan(100);
    });

    it('review B N2: an admitted order reads on the next book exactly as the gate priced it', () => {
      // planned 61,400 and an attached 61,300: the gate prices the sell at the farther, as its reservation reads
      const book = enforcedRiskBook({ plannedStops: { short: 61_400 } });
      const outcome = enforceOpeningRisk(book, marketSell(60_000, 1, { attachedStop: 61_300 }), 'cap');
      if (!outcome.send) throw new Error('expected a send');
      expect(outcome.sends).toMatchObject([{ bracketStop: 61_300 }]);
      const size = outcome.nativeSize;
      const priced = decide(book, marketSell(60_000, size, { attachedStop: 61_300 }));
      if (priced.kind !== 'fits') throw new Error(`expected fits, got ${priced.kind}`);
      const state = reserveSend(NO_RESERVATIONS, sell('c1', size, { bracketStop: 61_300 }));
      const next = readEnforcedRiskBudget(withReservations(book, state, ACCOUNT, SYMBOL), SHORT);
      expect(next?.committedLoss).toBeCloseTo(priced.committedLoss, 9);
      expect(next?.overBy).toBe(0);
      expect(next?.committedLoss).toBeCloseTo(shortLoss(60_000 * (1 - BUFFER), size, 61_400), 4);
    });

    it('review B N3: a farther admitted bracket leaves a known row where admission priced it', () => {
      const knownRow = limitEntry(LONG, 59_900, 0.02, { id: 'x', stopLoss: 59_200 });
      const book = (farthest: number) =>
        enforcedRiskBook({
          plannedStops: { long: 59_500 },
          farthestBrackets: { long: farthest },
          orders: [knownRow],
        });
      const outcome = enforceOpeningRisk(book(59_200), limitBuy(59_950, 1, { attachedStop: 58_800 }), 'cap');
      if (!outcome.send) throw new Error('expected a send');
      const size = outcome.nativeSize;
      const state = reserveSend(
        NO_RESERVATIONS,
        send('c1', size, { price: 59_950, marketFilled: false, bracketStop: 58_800 }),
      );
      // the new entry carries 58,800: the known row prices there too, as admission already priced it
      const next = readEnforcedRiskBudget(withReservations(book(58_800), state, ACCOUNT, SYMBOL), LONG);
      expect(next?.overBy).toBe(0);
      expect(next?.committedLoss).toBeCloseTo(longLoss(59_900, 0.02, 58_800) + longLoss(59_950, size, 58_800), 4);
      expect(next?.committedLoss).toBeGreaterThan(99);
    });

    it('review B N4: flat with no planned stop, an unknown bracket with no record says so', () => {
      const unknownRow = limitEntry(LONG, 59_800, 0.01, { id: 'x' });
      expect(
        decide(enforcedRiskBook({ orders: [unknownRow] }), limitBuy(59_900, 1, { attachedStop: 59_000 })),
      ).toMatchObject({
        kind: 'refuse',
        reason: 'unknownBracket',
      });
      // with a record and no planned stop, the unread entry may carry none: with the candidate cancelled nothing closes
      // it (CodeRabbit r4869130293, round 3b), so the book is unbounded and names it
      const recorded = enforcedRiskBook({ orders: [unknownRow], farthestBrackets: { long: 58_000 } });
      const named = { orderId: 'x', side: OrderSide.Buy, price: 59_800, nativeSize: 0.01 };
      expect(decide(recorded, limitBuy(59_900, 1, { attachedStop: 59_000 }))).toMatchObject({
        kind: 'refuse',
        reason: 'beyondLastStop',
        unknownBracketEntries: [named],
      });
      // riding no stop it still has none
      expect(decide(recorded, limitBuy(59_900, 1))).toMatchObject({ reason: 'noStop' });
      // A current plan does not prove the existing row was sent with a bracket (TEAL-540).
      const planned = { ...recorded, plannedStops: { long: 59_000 } };
      expect(decide(planned, limitBuy(59_900, 1, { attachedStop: 59_000 }))).toMatchObject({
        kind: 'refuse',
        reason: 'beyondLastStop',
        unknownBracketEntries: [named],
      });
    });

    it('review B N1: unaccepted amends over market-at-once older terms refuse neither side', () => {
      for (const side of [OrderSide.Buy, OrderSide.Sell]) {
        const long = side === OrderSide.Buy;
        let state = reserveSend(
          NO_RESERVATIONS,
          send('c1', 0.01, { side, bracketStop: long ? 59_000 : 61_000, clientIds: ['c1'] }),
        );
        state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
        state = reserveAmend(state, amendOf('a1', long ? 59_500 : 60_500, 0.01, { side }));
        state = acknowledgeSend(state, 'a1', { readAfter: 2 });
        const sent = state.sends[0];
        expect(sent.olderRest, side).toBe(long ? Infinity : -Infinity);
        const book = enforcedRiskBook({ plannedStops: long ? { long: 59_000 } : { short: 61_000 } });
        const candidate = long ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001);
        expect(decide(withReservations(book, state, ACCOUNT, SYMBOL), candidate).kind, side).toBe('fits');
      }
    });

    it("review A N4: an amend that moves or removes a resting entry's attached stop prices at the farther, or at no bound", () => {
      const row = (stopLoss?: number) =>
        limitEntry(LONG, 59_900, 0.05, { id: 'v1', clientOrderId: 'c1', ...(stopLoss ? { stopLoss } : {}) });
      const flat = (stopLoss?: number) =>
        enforcedRiskBook({ orders: [row(stopLoss)], farthestBrackets: { long: 59_000 } });
      let state = reserveRestingEntries(NO_RESERVATIONS, flat(59_500), ACCOUNT, SYMBOL, { at: 1, hedged: false });
      const loss = (stopLoss: number | undefined, at = state) =>
        readEnforcedRiskBudget(withReservations(flat(stopLoss), at, ACCOUNT, SYMBOL), LONG)?.committedLoss;
      const atBracket = (stop: number) => longLoss(59_900, 0.05, stop);
      expect(loss(59_500)).toBeCloseTo(atBracket(59_500), 5);
      // the row alone showing a farther stop (an amend that skipped the ledger) prices there
      expect(loss(59_200)).toBeCloseTo(atBracket(59_200), 5);
      // moved nearer: the row shows 59,800, the old 59,500 still counts, answered or not
      state = reserveAmend(state, amendOf('a1', 59_900, 0.05, { bracketStop: 59_800 }));
      expect(loss(59_800)).toBeCloseTo(atBracket(59_500), 5);
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      expect(loss(59_800)).toBeCloseTo(atBracket(59_500), 5);
      expect(loss(undefined)).toBeCloseTo(atBracket(59_500), 5);
      // moved farther: priced there while pending, whatever the row shows; a refusal reverts it
      const farther = reserveAmend(state, amendOf('a2', 59_900, 0.05, { bracketStop: 59_100 }));
      expect(loss(59_800, farther)).toBeCloseTo(atBracket(59_100), 5);
      expect(loss(59_800, releaseNotSent(farther, 'a2'))).toBeCloseTo(atBracket(59_500), 5);
      expect(loss(59_800, acknowledgeSend(farther, 'a2', { readAfter: 3 }))).toBeCloseTo(atBracket(59_100), 5);
      // removed: the entry may have no stop, so the side has no bound and every opening refuses
      const removed = reserveAmend(state, amendOf('a3', 59_900, 0.05, { bracketStop: null }));
      for (const at of [removed, acknowledgeSend(removed, 'a3', { readAfter: 3, accepted: true })]) {
        const budget = readEnforcedRiskBudget(withReservations(flat(59_800), at, ACCOUNT, SYMBOL), LONG);
        expect(budget?.committedLoss).toBe(Infinity);
        expect(budget?.entriesBeyondLastStop).toBe(1);
        expect(
          decide(
            withReservations(flat(59_800), at, ACCOUNT, SYMBOL),
            marketBuy(60_000, 0.001, { attachedStop: 59_800 }),
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        // reducing still passes
        expect(
          decide(withReservations(flat(59_800), at, ACCOUNT, SYMBOL), marketSell(60_000, 1, { reduceOnly: true })),
        ).toMatchObject({
          kind: 'allow',
        });
      }
      expect(loss(59_800, releaseNotSent(removed, 'a3'))).toBeCloseTo(atBracket(59_500), 5);
      // Reserved from a row with no readable stop: a pending alternative does not prove the old terms had one.
      const planned = enforcedRiskBook({
        orders: [row()],
        plannedStops: { long: 59_800 },
        farthestBrackets: { long: 59_000 },
      });
      const unknown = reserveAmend(
        reserveRestingEntries(NO_RESERVATIONS, planned, ACCOUNT, SYMBOL, { at: 1, hedged: false }),
        amendOf('a4', 59_900, 0.05, { bracketStop: 59_800 }),
      );
      for (const at of [unknown, acknowledgeSend(unknown, 'a4', { readAfter: 2, accepted: true })]) {
        // The row's new price does not establish protection on the older layer.
        const budget = readEnforcedRiskBudget(withReservations(planned, at, ACCOUNT, SYMBOL), LONG);
        expect(budget?.committedLoss).toBe(Infinity);
      }
    });

    it('decideEntryStopAmend: closer passes where it strands no entry; farther only within the max loss; a removal never', () => {
      const book = (state: EnforcedRiskReservations, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        withReservations(enforcedRiskBook({ farthestBrackets: { long: 59_000 }, ...extra }), state, ACCOUNT, SYMBOL);
      const base = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.04, { price: 59_900, marketFilled: false, bracketStop: 59_500 }),
      );
      // while pending, the amend counts beside the terms under it (the accepted brief double count)
      const amended = (bracketStop: number | null) =>
        reserveAmend(
          acknowledgeSend(base, 'c1', { venueOrderIds: ['v1'], readAfter: 1 }),
          amendOf('a1', 59_900, 0.04, { bracketStop }),
        );
      const decideAmend = (toStop: number | null, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        decideEntryStopAmend(book(base, extra), book(amended(toStop), extra), LONG, { fromStop: 59_500, toStop });
      expect(decideAmend(59_800)).toEqual({ kind: 'allow' });
      expect(decideAmend(59_000)).toEqual({ kind: 'allow' });
      expect(decideAmend(58_000)).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      // round 16: without a stop of its own, the entry could fill once a take profit or close has flattened the trade
      expect(decideAmend(null)).toEqual({
        kind: 'refuse',
        reason: 'removesEntryStop',
        maxLossPrice: null,
        messageInfo: expect.any(Object),
        message:
          "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Move it closer.",
      });
      expect(decideAmend(null, { ...{ maxLoss: { kind: 'amount' as const, value: 10_000 } } })).toMatchObject({
        reason: 'removesEntryStop',
      });
      // over-risked, nothing farther passes, even one that adds nothing the record does not already count
      const over = { orders: [limitEntry(LONG, 59_900, 0.1, { id: 'x' })], farthestBrackets: { long: 58_000 } };
      expect(decideAmend(58_500, over)).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      // TEAL-485: closer is modelled too, since its bracket may close the trade before another entry fills, so a data
      // gap refuses it; cancelling the entry still goes through
      expect(decideAmend(59_800, { positionsLoaded: false })).toEqual({
        kind: 'refuse',
        reason: 'unknownSize',
        maxLossPrice: null,
        messageInfo: expect.any(Object),
        message: "Entry's stop loss not moved. Positions have not loaded. Retry when they have.",
      });
      expect(decideAmend(58_000, { positionsLoaded: false })).toMatchObject({ kind: 'refuse', reason: 'unknownSize' });
    });
  });
  describe('review round 14: open, the whole position prices at the farthest bracket', () => {
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const wideMax = { maxLoss: { kind: 'amount' as const, value: 10_000 } };
    /** A held lot's loss at a stop (its entry fee is already paid), linear, fee 0.05% and buffer 5 bps. */
    const heldLong = (entry: number, size: number, stop: number) => {
      const exit = stop * (1 - BUFFER);
      return size * (entry - exit) + FEE * size * exit;
    };
    const heldShort = (entry: number, size: number, stop: number) => {
      const exit = stop * (1 + BUFFER);
      return size * (exit - entry) + FEE * size * exit;
    };
    /** A lot added at `fill`, both fees paid; a stop through the fill exits there. */
    const addedLong = (fill: number, size: number, stop: number) => {
      const exit = Math.min(stop, fill) * (1 - BUFFER);
      return size * (fill - exit) + FEE * size * (fill + exit);
    };
    const addedShort = (fill: number, size: number, stop: number) => {
      const exit = Math.max(stop, fill) * (1 + BUFFER);
      return size * (exit - fill) + FEE * size * (fill + exit);
    };
    const MARKET_BUY = 60_000 * (1 + BUFFER);
    const MARKET_SELL = 60_000 * (1 - BUFFER);
    const longBook = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [stopOrder(LONG, 59_800, 0, { id: 'stop' }), ...(extra.orders ?? [])],
        ...Object.fromEntries(Object.entries(extra).filter(([key]) => key !== 'orders')),
      });
    const shortBook = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
      enforcedRiskBook({
        positions: [openPosition(SHORT, 0.1, 60_000)],
        orders: [stopOrder(SHORT, 60_200, 0, { id: 'stop' }), ...(extra.orders ?? [])],
        ...Object.fromEntries(Object.entries(extra).filter(([key]) => key !== 'orders')),
      });
    const committed = (decision: ReturnType<typeof decide>) => {
      if (decision.kind !== 'fits') throw new Error(`expected fits, got ${JSON.stringify(decision)}`);
      return decision.committedLoss;
    };

    it('lead repro: a position stopped at 59,800 and an add with an attached 59,000 count the whole position there', () => {
      const add = marketBuy(60_000, 0.1, { attachedStop: 59_000 });
      const perOrder = heldLong(60_000, 0.1, 59_800) + addedLong(MARKET_BUY, 0.1, 59_000);
      const whole = heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.1, 59_000);
      // per order it read about 120 plus costs; the venue may stop all 0.2 at 59,000, about 200 plus costs
      expect(perOrder).toBeLessThan(140);
      expect(whole).toBeGreaterThan(200);
      expect(committed(decide(longBook(wideMax), add))).toBeCloseTo(whole, 4);
      // at the default $100 the held position alone risks about 106 at 59,000: nothing more fits beside it
      expect(enforceOpeningRisk(longBook(), add, 'cap')).toMatchObject({
        send: false,
        decision: { kind: 'refuse', reason: 'exceedsMaxLoss' },
      });
      // admitted and reserved, the next book reads it exactly as the gate priced it
      const outcome = enforceOpeningRisk(longBook(wideMax), add, 'refuse');
      expect(outcome).toMatchObject({ send: true, sends: [{ nativeSize: 0.1, bracketStop: 59_000 }] });
      const state = reserveSend(NO_RESERVATIONS, send('c1', 0.1, { bracketStop: 59_000 }));
      expect(
        readEnforcedRiskBudget(withReservations(longBook(wideMax), state, ACCOUNT, SYMBOL), LONG)?.committedLoss,
      ).toBeCloseTo(whole, 4);
    });

    it('the short side mirrors it', () => {
      const add = marketSell(60_000, 0.1, { attachedStop: 61_000 });
      const whole = heldShort(60_000, 0.1, 61_000) + addedShort(MARKET_SELL, 0.1, 61_000);
      expect(whole).toBeGreaterThan(200);
      expect(committed(decide(shortBook(wideMax), add))).toBeCloseTo(whole, 4);
      expect(decide(shortBook(), add)).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      // a nearer attached stop widens nothing: the position's own 60,200 still bounds every lot
      const nearer = marketSell(60_000, 0.1, { attachedStop: 60_100 });
      expect(committed(decide(shortBook(wideMax), nearer))).toBeCloseTo(
        heldShort(60_000, 0.1, 60_200) + addedShort(MARKET_SELL, 0.1, 60_200),
        4,
      );
    });

    it('a resting row or a reservation carrying a farther bracket prices the whole position there, the candidate included', () => {
      const bracketed = limitEntry(LONG, 59_900, 0.05, { id: 'v1', stopLoss: 59_000 });
      const reserved = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.05, { price: 59_900, marketFilled: false, bracketStop: 59_000 }),
      );
      const books = {
        'its row': longBook({ ...wideMax, orders: [bracketed] }),
        'its reservation': withReservations(longBook(wideMax), reserved, ACCOUNT, SYMBOL),
        'its row and reservation': withReservations(
          longBook({ ...wideMax, orders: [limitEntry(LONG, 59_900, 0.05, { id: 'v1', clientOrderId: 'c1' })] }),
          reserved,
          ACCOUNT,
          SYMBOL,
        ),
      };
      const resting = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.05, 59_000);
      for (const [name, book] of Object.entries(books)) {
        expect(readEnforcedRiskBudget(book, LONG)?.committedLoss, name).toBeCloseTo(resting, 4);
        // a riding market add carries no bracket, yet a resting entry's may govern it too
        expect(committed(decide(book, marketBuy(60_000, 0.01))), name).toBeCloseTo(
          resting + addedLong(MARKET_BUY, 0.01, 59_000),
          4,
        );
      }
      // the short mirror, and at the default max loss every opening refuses: the trade is over-risked
      const short = shortBook({ orders: [limitEntry(SHORT, 60_100, 0.05, { id: 'v2', stopLoss: 61_000 })] });
      expect(readEnforcedRiskBudget(short, SHORT)?.committedLoss).toBeCloseTo(
        heldShort(60_000, 0.1, 61_000) + addedShort(60_100, 0.05, 61_000),
        4,
      );
      expect(decide(short, marketSell(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      expect(decide(short, marketBuy(60_000, 0.05, { reduceOnly: true }))).toMatchObject({ kind: 'allow' });
    });

    it('sized and laddered stops read fail-closed: the whole position at the farthest stop of any size', () => {
      // E's ladder: 0.05 at 59,500 and the full stop at 59,000; an add with its own 59,800
      const ladder = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [stopOrder(LONG, 59_500, 0.05, { id: 'partial' }), stopOrder(LONG, 59_000, 0, { id: 'full' })],
          ...extra,
        });
      expect(committed(decide(ladder(wideMax), marketBuy(60_000, 0.02, { attachedStop: 59_800 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.02, 59_000),
        4,
      );
      // Q6's sized ladder (0.05 at 59,500 and 0.05 at 59,000, no full stop): the last sized stop bounds every lot
      const sized = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [stopOrder(LONG, 59_500, 0.05, { id: 'partial' }), stopOrder(LONG, 59_000, 0.05, { id: 'last' })],
          ...extra,
        });
      expect(committed(decide(sized(wideMax), marketBuy(60_000, 0.02, { attachedStop: 59_500 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.02, 59_000),
        4,
      );
      // an attached stop past the ladder sets the bound itself
      expect(committed(decide(sized(wideMax), marketBuy(60_000, 0.02, { attachedStop: 58_500 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 58_500) + addedLong(MARKET_BUY, 0.02, 58_500),
        4,
      );
      // riding a sized ladder still needs its own stop, and with no bracket in play the walk prices slice by slice
      expect(decide(sized(), marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'needsAttachedStop' });
      expect(readEnforcedRiskBudget(ladder(), LONG)?.committedLoss).toBeCloseTo(80.92, 2);
    });

    it('a hedge leg prices on its own: the farther bracket covers its leg, never the other one', () => {
      const hedged = { positionMode: PositionMode.Hedged };
      const book = enforcedRiskBook({
        ...wideMax,
        positions: [
          openPosition(LONG, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
          openPosition(SHORT, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
        ],
        orders: [
          stopOrder(LONG, 59_800, 0, { id: 'long-stop', positionSide: LONG } as Partial<Order>),
          stopOrder(SHORT, 60_200, 0, { id: 'short-stop', positionSide: SHORT } as Partial<Order>),
          limitEntry(SHORT, 60_100, 0.05, { id: 'v2', stopLoss: 61_000 }),
        ],
      });
      expect(committed(decide(book, marketBuy(60_000, 0.1, { positionSide: LONG, attachedStop: 59_000 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.1, 59_000),
        4,
      );
      // the short leg's resting entry and its 61,000 bracket govern only the short leg
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(
        heldShort(60_000, 0.1, 61_000) + addedShort(60_100, 0.05, 61_000),
        4,
      );
      expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeCloseTo(heldLong(60_000, 0.1, 59_800), 4);
    });

    it('an entry with no bracket of its own that fills after a nearer bracket may have flattened the trade is beyond the last stop', () => {
      // stopped at 59,000 with a riding buy resting at 59,500: an add whose 59,800 replaces the position's stop
      // closes everything at 59,800, and the buy then opens at 59,500 with nothing to close it
      // the riding buy's row shows no stop: the record holds the position's stop alone (round 15)
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' }), limitEntry(LONG, 59_500, 0.01, { id: 'riding' })],
        farthestBrackets: { long: 59_000 },
        ...wideMax,
      });
      expect(decide(book, marketBuy(60_000, 0.01, { attachedStop: 59_800 }))).toMatchObject({
        kind: 'refuse',
        reason: 'beyondLastStop',
      });
      // riding, or with its own stop past the riding buy, the add is priced
      expect(decide(book, marketBuy(60_000, 0.01)).kind).toBe('fits');
      expect(decide(book, marketBuy(60_000, 0.01, { attachedStop: 59_400 })).kind).toBe('fits');
      // a resting entry carrying 59,700 does the same to the riding buy: every opening refuses, reducing passes
      const resting = enforcedRiskBook({
        ...wideMax,
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [
          stopOrder(LONG, 59_000, 0, { id: 'stop' }),
          limitEntry(LONG, 59_900, 0.01, { id: 'bracketed', stopLoss: 59_700 }),
          limitEntry(LONG, 59_500, 0.01, { id: 'riding' }),
        ],
        farthestBrackets: { long: 59_000 },
      });
      const budget = readEnforcedRiskBudget(resting, LONG);
      expect(budget?.entriesBeyondLastStop).toBe(1);
      expect(budget?.committedLoss).toBe(Infinity);
      expect(decide(resting, marketBuy(60_000, 0.001, { attachedStop: 59_000 }))).toMatchObject({
        reason: 'beyondLastStop',
      });
      expect(decide(resting, marketSell(60_000, 0.1, { reduceOnly: true }))).toMatchObject({ kind: 'allow' });
    });

    describe('round 16: a resting entry carries its own stop, so a take profit or close flattening first strands nothing', () => {
      const limitSell = (price: number, nativeSize: number) => ({
        side: OrderSide.Sell,
        legs: [{ price, nativeSize, marketFilled: false }],
      });
      /** Long 0.05 @ 60,000 stopped at 59,800 with a take profit at 61,000 (review A B1). */
      const tpLong = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 0.05, 60_000)],
          orders: [
            stopOrder(LONG, 59_800, 0, { id: 'stop' }),
            limitEntry(SHORT, 61_000, 0.05, { id: 'tp', reduceOnly: true }),
          ],
          plannedStops: { long: 59_800 },
          ...extra,
        });
      const tpShort = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(SHORT, 0.05, 60_000)],
          orders: [
            stopOrder(SHORT, 60_200, 0, { id: 'stop' }),
            limitEntry(LONG, 59_000, 0.05, { id: 'tp', reduceOnly: true }),
          ],
          plannedStops: { short: 60_200 },
          ...extra,
        });

      it('review A B1: a resting rider is sent with the farthest stop it was priced at, and still has it once flat', () => {
        for (const [side, book, candidate, fill, stop, held, added] of [
          [LONG, tpLong, limitBuy(59_900, 0.02), 59_900, 59_800, heldLong, addedLong],
          [SHORT, tpShort, limitSell(60_100, 0.02), 60_100, 60_200, heldShort, addedShort],
        ] as const) {
          const outcome = enforceOpeningRisk(book(), candidate, 'refuse');
          expect(outcome).toMatchObject({
            send: true,
            sends: [{ nativeSize: 0.02, reserve: 'send', bracketStop: stop }],
          });
          const state = reserveSend(
            NO_RESERVATIONS,
            send('c1', 0.02, { side: candidate.side, price: fill, marketFilled: false, bracketStop: stop }),
          );
          // open, it costs nothing the position's stop did not already price
          expect(
            readEnforcedRiskBudget(withReservations(book(), state, ACCOUNT, SYMBOL), side)?.committedLoss,
          ).toBeCloseTo(held(60_000, 0.05, stop) + added(fill, 0.02, stop), 4);
          // the take profit (or a reduce-only close) flattens the position and the venue drops its stop: the entry
          // still rests with its own stop, so filling later it loses no more than that, and openings stay gated
          const flat = withReservations(
            enforcedRiskBook({ plannedStops: side === LONG ? { long: stop } : { short: stop } }),
            state,
            ACCOUNT,
            SYMBOL,
          );
          expect(readEnforcedRiskBudget(flat, side)).toMatchObject({ entriesBeyondLastStop: 0 });
          expect(readEnforcedRiskBudget(flat, side)?.committedLoss).toBeCloseTo(added(fill, 0.02, stop), 4);
          const more = side === LONG ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001);
          expect(decide(flat, more).kind).toBe('fits');
          // a resting trigger entry rides the same way
          const trigger = {
            ...candidate,
            legs: [{ price: fill, trigger: fill, nativeSize: 0.02, marketFilled: true }],
          };
          expect(enforceOpeningRisk(book(), trigger, 'refuse')).toMatchObject({ sends: [{ bracketStop: stop }] });
        }
      });

      it('an at-once rider still carries none: it is part of the position before anything can flatten it', () => {
        const outcome = enforceOpeningRisk(tpLong(), marketBuy(60_000, 0.01), 'refuse');
        expect(outcome).toMatchObject({
          send: true,
          sends: [{ nativeSize: 0.01, reserve: 'send', bracketStop: null }],
        });
        // its reservation counts as filled at once, never walked: nothing closes the trade before it
        const state = reserveSend(NO_RESERVATIONS, send('c1', 0.01, { bracketStop: null }));
        expect(
          readEnforcedRiskBudget(withReservations(tpLong(), state, ACCOUNT, SYMBOL), LONG)?.committedLoss,
        ).toBeCloseTo(heldLong(60_000, 0.05, 59_800) + addedLong(MARKET_BUY, 0.01, 59_800), 4);
        // a resting rider reserved with no bracket (sent before round 16) is still stranded once flat: openings refuse
        const legacy = reserveSend(
          NO_RESERVATIONS,
          send('c1', 0.01, { price: 59_900, marketFilled: false, bracketStop: null }),
        );
        const flat = withReservations(enforcedRiskBook({ plannedStops: { long: 59_800 } }), legacy, ACCOUNT, SYMBOL);
        expect(readEnforcedRiskBudget(flat, LONG)?.entriesBeyondLastStop).toBe(1);
        expect(decide(flat, marketBuy(60_000, 0.001))).toMatchObject({ reason: 'beyondLastStop' });
      });

      it('where the host cannot attach a stop to a resting order, only an at-once order rides; a resting one needs its own', () => {
        const message =
          "Not sent. This venue can't attach a stop loss to a resting order of this type. Send it as a market order instead.";
        for (const capability of [false, undefined]) {
          // unreadable fails closed, as false does
          const book = { ...tpLong(), attachedStopOnResting: capability as boolean };
          for (const candidate of [
            limitBuy(59_900, 0.02),
            {
              ...limitBuy(59_900, 0.02),
              legs: [{ price: 59_900, trigger: 59_900, nativeSize: 0.02, marketFilled: true }],
            },
            // a marketable limit can still rest the part it does not fill
            limitBuy(60_010, 0.02),
          ]) {
            expect(enforceOpeningRisk(book, candidate, 'cap')).toMatchObject({
              send: false,
              decision: { kind: 'refuse', reason: 'restingNeedsStop' },
              message,
            });
          }
          expect(enforceOpeningRisk(book, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
            send: true,
            sends: [{ bracketStop: null }],
          });
          expect(enforceOpeningRisk(book, limitBuy(59_900, 0.02, { attachedStop: 59_700 }), 'refuse')).toMatchObject({
            send: true,
            sends: [{ bracketStop: 59_700 }],
          });
          // flat, a resting order's planned stop is attached by the host too: where it cannot, the same applies
          const flat = {
            ...enforcedRiskBook({ plannedStops: { long: 59_800 } }),
            attachedStopOnResting: capability as boolean,
          };
          // round 17 (NX): with only a planned stop no stop the trader adds can clear it either, so the message
          // offers only the market order; with no planned stop it is `noStop`, whose text advises nothing
          expect(enforceOpeningRisk(flat, limitBuy(59_900, 0.02), 'cap')).toMatchObject({
            send: false,
            decision: { reason: 'restingNeedsStop' },
            message,
          });
          const unplanned = { ...enforcedRiskBook(), attachedStopOnResting: capability as boolean };
          expect(enforceOpeningRisk(unplanned, limitBuy(59_900, 0.02), 'cap')).toMatchObject({
            send: false,
            decision: { reason: 'noStop' },
            messageInfo: expect.any(Object),
            message: 'Not sent. The trade has no stop loss.',
          });
          expect(enforceOpeningRisk(flat, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
            sends: [{ bracketStop: 59_800 }],
          });
          // reduce-only orders and closes always pass
          expect(decide(book, { ...limitBuy(61_000, 0.05), side: OrderSide.Sell, reduceOnly: true }).kind).toBe(
            'allow',
          );
        }
      });

      it('review A N1: a sized stop that flattens the trade once a bracket replaced the whole stop strands an entry with no bracket', () => {
        // simulator seed 91,000,947: the bracket replaces the whole 58,787, the sized 59,942 closes all 0.091, the
        // bracket dies with the position, and the entry with no bracket of its own fills at 59,746 with no stop
        const book = withReservations(
          enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 200 },
            positions: [openPosition(LONG, 0.083, 60_224)],
            orders: [stopOrder(LONG, 58_787, 0, { id: 'whole' }), stopOrder(LONG, 59_942, 0.108, { id: 'sized' })],
            farthestBrackets: { long: 58_575 },
          }),
          reserveSend(NO_RESERVATIONS, send('r1', 0.061, { price: 59_746, marketFilled: false, bracketStop: null })),
          ACCOUNT,
          SYMBOL,
        );
        // it was capped at 0.008
        expect(decide(book, marketBuy(60_000, 1, { attachedStop: 58_988 }))).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
        });
        // with no bracket in play nothing replaces the whole stop: the per-order walk prices it as before
        expect(decide(book, marketBuy(60_000, 0.001)).kind).not.toBe('refuse');
      });

      it('a beyondLastStop caused by unread stops names those entries and says to cancel them', () => {
        const book = enforcedRiskBook({
          ...wideMax,
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [
            stopOrder(LONG, 59_000, 0, { id: 'stop' }),
            limitEntry(LONG, 59_900, 0.01, { id: 'u1' }),
            limitEntry(LONG, 59_500, 0.01, { id: 'u2' }),
          ],
          farthestBrackets: { long: 59_000 },
        });
        const u2 = { orderId: 'u2', side: OrderSide.Buy, price: 59_500, nativeSize: 0.01 };
        expect(enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'cap')).toEqual({
          send: false,
          decision: {
            kind: 'refuse',
            reason: 'beyondLastStop',
            reducingSize: 0,
            openingSize: 0.001,
            unknownBracketEntries: [u2],
          },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The resting entry buy 0.01 at 59500 has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.',
        });
        // cancelling it clears the side
        const cancelled = { ...book, orders: book.orders.filter((o) => o.id !== 'u2') };
        expect(decide(cancelled, marketBuy(60_000, 0.001)).kind).toBe('fits');
        // a legacy entry with no bracket stranded by a known bracket is not cleared by cancelling an unread one
        const mixed = withReservations(
          enforcedRiskBook({
            ...wideMax,
            positions: [openPosition(LONG, 0.1, 60_000)],
            orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' }), limitEntry(LONG, 59_900, 0.01, { stopLoss: 59_850 })],
          }),
          reserveSend(NO_RESERVATIONS, send('r1', 0.01, { price: 59_500, marketFilled: false, bracketStop: null })),
          ACCOUNT,
          SYMBOL,
        );
        const refused = enforceOpeningRisk(mixed, marketBuy(60_000, 0.001), 'cap');
        expect(refused).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
        expect(
          refused.send === false && refused.decision.kind === 'refuse' && refused.decision.unknownBracketEntries,
        ).toEqual([expect.objectContaining({ side: OrderSide.Buy, nativeSize: 0.01, price: 59_900 })]);
        expect(refused.send === false && refused.message).toBe(
          'Not sent. Cancel the resting entry buy 0.01 at 59900, then retry this order.',
        );
      });

      it('review A N4: a fill the position does not hold yet is named as a fill, to wait out rather than cancel', () => {
        const state = recordFill(
          NO_RESERVATIONS,
          { ...fill('elsewhere', 0.01, 1, 59_950), clientOrderId: undefined },
          0.05,
        );
        const book = withReservations(tpLong({ farthestBrackets: {} }), state, ACCOUNT, SYMBOL);
        const outcome = enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'cap');
        expect(outcome).toMatchObject({
          send: false,
          decision: {
            reason: 'unknownBracket',
            unknownBracketEntries: [{ side: OrderSide.Buy, price: 59_950, nativeSize: 0.01, filled: true }],
          },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The fill buy 0.01 at 59950, not in the position yet, has no stop loss this app can read, so its risk cannot be measured. Retry when the position updates.',
        });
        expect(
          unknownBracketMessage([
            { orderId: 'u1', side: OrderSide.Buy, price: 59_900, nativeSize: 0.05 },
            { side: OrderSide.Buy, price: 59_950, nativeSize: 0.01, filled: true },
          ]),
        ).toBe(
          'The resting entry buy 0.05 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it. The fill buy 0.01 at 59950, not in the position yet, has no stop loss this app can read, so its risk cannot be measured. Retry when the position updates.',
        );
      });

      it('review B B1: flat, an amend widening an unread entry stop is priced at its new bracket, not only at the record', () => {
        const book = (orders: Order[]) =>
          enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 50 },
            plannedStops: { short: 61_365 },
            farthestBrackets: { short: 61_365 },
            orders,
          });
        const truth = addedShort(60_955, 0.075, 61_808);
        expect(truth).toBeCloseTo(70.9, 1);
        for (const shows of [false, true]) {
          const row = limitEntry(SHORT, 60_955, 0.075, { id: 'v1', ...(shows ? { stopLoss: 61_365 } : {}) });
          const state = reserveRestingEntries(NO_RESERVATIONS, book([row]), ACCOUNT, SYMBOL, { at: 0, hedged: false });
          const amended = reserveAmend(
            state,
            amendOf('a1', 60_955, 0.075, { venueOrderId: 'v1', side: OrderSide.Sell, bracketStop: 61_808 }),
          );
          const before = withReservations(book([row]), state, ACCOUNT, SYMBOL);
          const after = withReservations(book([row]), amended, ACCOUNT, SYMBOL);
          // the host has not folded 61,808 into its record yet: the gate read 37.64 at the record and allowed it
          if (shows) expect(readEnforcedRiskBudget(after, SHORT)?.committedLoss).toBeCloseTo(truth, 4);
          else expect(readEnforcedRiskBudget(after, SHORT)?.committedLoss).toBe(Infinity);
          const decision = decideEntryStopAmend(before, after, SHORT, {
            ...(shows ? { fromStop: 61_365 } : {}),
            toStop: 61_808,
          });
          expect(decision).toMatchObject({
            kind: 'refuse',
            reason: shows ? 'exceedsMaxLoss' : 'overRisked',
            messageInfo: expect.any(Object),
            message: shows
              ? "Entry's stop loss not moved farther. That price risks more than the max loss. Moving it closer still works."
              : "Entry's stop loss not added. The trade already risks more than the max loss.",
          });
          // answered, the amend's bracket still counts until the reservation leaves
          const answered = acknowledgeSend(amended, 'a1', { readAfter: 1, accepted: true });
          const counted = readEnforcedRiskBudget(
            withReservations(book([row]), answered, ACCOUNT, SYMBOL),
            SHORT,
          )?.committedLoss;
          if (shows) expect(counted).toBeCloseTo(truth, 4);
          else expect(counted).toBe(Infinity);
        }
      });

      it('NX: decideEntryStopAmend prices the new stop in the record itself, so the host may fold it after deciding', () => {
        // open long 0.1 stopped at 59,800 beside a row whose stop this venue never reports, record 59,800: a farther
        // 59,000 added to it would take the whole position to about 155 against a max of 100
        const row = limitEntry(LONG, 59_900, 0.05, { id: 'u1' });
        const book = longBook({ orders: [row], farthestBrackets: { long: 59_800 } });
        const state = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 0, hedged: false });
        const amended = reserveAmend(state, amendOf('a1', 59_900, 0.05, { venueOrderId: 'u1', bracketStop: 59_000 }));
        const before = withReservations(book, state, ACCOUNT, SYMBOL);
        const refused = {
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          messageInfo: expect.any(Object),
          message: "Entry's stop loss not added. That price risks more than the max loss.",
        };
        // the host has not folded 59,000 into its record: the reserved amend and the internal fold each price it
        expect(
          decideEntryStopAmend(before, withReservations(book, amended, ACCOUNT, SYMBOL), LONG, { toStop: 59_000 }),
        ).toMatchObject(refused);
        expect(decideEntryStopAmend(before, before, LONG, { toStop: 59_000 })).toMatchObject(refused);
        // folded first it is the same, and one within the record or the max loss passes
        const foldedBook = longBook({ orders: [row], farthestBrackets: { long: 59_000 } });
        expect(
          decideEntryStopAmend(before, withReservations(foldedBook, amended, ACCOUNT, SYMBOL), LONG, {
            toStop: 59_000,
          }),
        ).toMatchObject(refused);
        expect(decideEntryStopAmend(before, before, LONG, { toStop: 59_850 })).toEqual({ kind: 'allow' });
        expect(decideEntryStopAmend(before, before, LONG, { toStop: 59_700 })).toEqual({ kind: 'allow' });
      });

      it('review A N2: where adding a stop cannot unblock, the refusal says to cancel the entry', () => {
        // no record: the amend refuses, and an accepted one would leave the stop unread, so only cancelling helps
        const book = longBook({ ...wideMax, orders: [limitEntry(LONG, 59_900, 0.05, { id: 'u1' })] });
        expect(decideEntryStopAmend(book, book, LONG, { toStop: 59_700 })).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message:
            "Entry's stop loss not added. The resting entry buy 0.05 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it.",
          unknownBracketEntries: [{ orderId: 'u1', side: OrderSide.Buy, price: 59_900, nativeSize: 0.05 }],
        });
        expect(decideEntryStopAmend(book, book, LONG, { toStop: null })).toMatchObject({
          reason: 'removesEntryStop',
          messageInfo: expect.any(Object),
          message:
            "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Cancel the entry instead.",
        });
      });

      it('review B F1: a resting entry with its own stop past the position stop reads on the next book as the gate priced it', () => {
        const book = (state = NO_RESERVATIONS) =>
          withReservations(
            enforcedRiskBook({
              maxLoss: { kind: 'amount', value: 500 },
              positions: [openPosition(LONG, 0.256, 60_223)],
              orders: [stopOrder(LONG, 59_543, 0, { id: 'stop' })],
            }),
            state,
            ACCOUNT,
            SYMBOL,
          );
        const whole = heldLong(60_223, 0.256, 58_639) + addedLong(59_124, 0.107, 58_639);
        const decision = decide(book(), limitBuy(59_124, 0.107, { attachedStop: 58_639 }));
        expect(decision).toMatchObject({ kind: 'fits' });
        expect(committed(decision)).toBeCloseTo(whole, 4);
        const state = reserveSend(
          NO_RESERVATIONS,
          send('c1', 0.107, { price: 59_124, marketFilled: false, bracketStop: 58_639 }),
        );
        // it read as filling past the last stop, unbounded, and refused every further opening
        expect(readEnforcedRiskBudget(book(state), LONG)).toMatchObject({ entriesBeyondLastStop: 0 });
        expect(readEnforcedRiskBudget(book(state), LONG)?.committedLoss).toBeCloseTo(whole, 4);
        expect(decide(book(state), marketBuy(60_000, 0.001)).kind).not.toBe('refuse');
      });
    });

    describe("round 17: a market rider's unabsorbed fill never wedges a flat side", () => {
      // A market rider: an at-once opening admitted riding an open position's stops, reserved with `bracketStop: null`.
      // Its fill blocks the side once the position is flat and no frame has absorbed it: it has no stop of its own.
      // Only evidence releases it: (a) a position frame that absorbs the fill, (b) a venue read issued no earlier than
      // its `readAfter` proving the order gone, (c) the trader's Clear. Elapsed time alone releases nothing.
      const sides = [
        { side: LONG, buy: OrderSide.Buy, close: OrderSide.Sell, stop: 59_800, sign: 1 },
        { side: SHORT, buy: OrderSide.Sell, close: OrderSide.Buy, stop: 60_200, sign: -1 },
      ] as const;
      type Case = (typeof sides)[number];
      const plan = (c: Case) => (c.side === LONG ? { long: c.stop } : { short: c.stop });
      const openBook = (c: Case) =>
        enforcedRiskBook({
          positions: [openPosition(c.side, 0.05, 60_000)],
          orders: [stopOrder(c.side, c.stop, 0, { id: 'stop' })],
          plannedStops: plan(c),
        });
      const flatBook = (c: Case, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({ plannedStops: plan(c), ...extra });
      const rider = (c: Case, size: number) => (c.side === LONG ? marketBuy(60_000, size) : marketSell(60_000, size));
      const outcome = (c: Case, state: EnforcedRiskReservations, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforceOpeningRisk(withReservations(flatBook(c, extra), state, ACCOUNT, SYMBOL), rider(c, 0.001), 'refuse');
      /**
       * The host's own Clear guard (TEAL-469): nothing of this device's working or in flight on the side. A send is in
       * flight until resolved: `answered`, or by a venue read issued no earlier than its `readAfter` (`latestRead`). A
       * timeout alone resolves nothing; an answered order still working is refused through the book.
       */
      const hostMayClear = (
        c: Case,
        state: EnforcedRiskReservations,
        book: ReturnType<typeof flatBook>,
        answered: readonly string[],
        latestRead = -Infinity,
      ) =>
        !book.orders.some((o) => isWorkingOpeningOrder(o, c.buy)) &&
        state.sends.every(
          (r) =>
            r.side !== c.buy || answered.includes(r.sendId) || (r.readAfter !== undefined && latestRead >= r.readAfter),
        );
      /**
       * Long (or short) 0.05 @ 60,000 stopped at the planned stop; the rider (0.01) is admitted with `bracketStop:
       * null`, `heard` of its fill reaches `recordFill` at 5, the take profit closes everything at 6 and the store
       * reads flat with no frame absorbing yet. Acked at the answer unless `ack` is false.
       */
      const flattened = (
        c: Case,
        heard: number,
        ack: ReservationAck | false = { venueOrderIds: ['v1'], readAfter: 10 },
      ) => {
        expect(enforceOpeningRisk(openBook(c), rider(c, 0.01), 'refuse')).toMatchObject({
          send: true,
          sends: [{ nativeSize: 0.01, bracketStop: null }],
        });
        let state = reserveSend(NO_RESERVATIONS, send('r1', 0.01, { side: c.buy, bracketStop: null }));
        if (ack) state = acknowledgeSend(state, 'r1', ack);
        if (heard > 0) state = recordFill(state, fill('r1', heard, 5, 60_030, c.buy), c.sign * 0.05);
        state = recordFill(
          state,
          { ...fill('tp', 0.06, 6, c.side === LONG ? 61_000 : 59_000, c.close), clientOrderId: undefined },
          // the store may already show the rider's lot, heard or not
          c.sign * 0.06,
        );
        // blocked: the fill (or the unheard rest of the rider) has no stop of its own once the position's is gone
        expect(outcome(c, state)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
        return state;
      };

      it('(a) a position frame that absorbs the fill releases it', () => {
        for (const c of sides) {
          const state = absorbFills(flattened(c, 0.01), ACCOUNT, SYMBOL, { net: 0 });
          expect(state).toEqual(NO_RESERVATIONS);
          expect(outcome(c, state)).toMatchObject({ send: true });
          // a frame older than both fills proves nothing yet: the side waits for the next one
          const stale = absorbFills(flattened(c, 0.01), ACCOUNT, SYMBOL, { net: c.sign * 0.05 });
          expect(outcome(c, stale)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
          expect(outcome(c, absorbFills(stale, ACCOUNT, SYMBOL, { net: 0 }))).toMatchObject({ send: true });
        }
      });

      it('(b) a venue read issued no earlier than readAfter that proves the order gone releases it, fill heard or not', () => {
        for (const c of sides) {
          // its fill event was lost: no frame can credit it, and a read before readAfter proves nothing
          let state = absorbFills(flattened(c, 0), ACCOUNT, SYMBOL, { net: 0 });
          expect(held(state)).toEqual(['r1']);
          expect(outcome(c, state)).toMatchObject({ send: false });
          state = applyVenueRead(state, ACCOUNT, SYMBOL, read(9, 0));
          expect(outcome(c, state)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
          // a read at readAfter that still lists the order live releases nothing either
          const live = applyVenueRead(
            state,
            ACCOUNT,
            SYMBOL,
            read(10, 0, [{ id: 'v1', status: OrderStatus.Open, side: c.buy }]),
          );
          expect(outcome(c, live)).toMatchObject({ send: false });
          for (const orders of [[], [{ id: 'v1', status: OrderStatus.Closed, side: c.buy }]]) {
            const released = applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, orders));
            expect(released).toEqual(NO_RESERVATIONS);
            expect(outcome(c, released)).toMatchObject({ send: true });
          }
          // a send that timed out with no venue id: released once no opening order is open on its side at all
          const timedOut = flattened(c, 0, { readAfter: 10 });
          expect(outcome(c, applyVenueRead(timedOut, ACCOUNT, SYMBOL, read(10, 0)))).toMatchObject({ send: true });
          // while any opening order rests on its side the read cannot tell it from the rider: the trader's cancel
          // (never gated) is what lets the next read release it, and until then the host's Clear guard refuses too
          const entry = { id: 'e1', clientOrderId: 'e1', status: OrderStatus.Open, side: c.buy };
          const besideEntry = applyVenueRead(timedOut, ACCOUNT, SYMBOL, read(10, 0, [entry]));
          expect(held(besideEntry)).toEqual(['r1']);
          const cancelled = applyVenueRead(
            besideEntry,
            ACCOUNT,
            SYMBOL,
            read(11, 0, [{ ...entry, status: OrderStatus.Canceled }]),
          );
          expect(outcome(c, cancelled)).toMatchObject({ send: true });
          // never answered: no read releases it until the ack or timeout sets readAfter, which itself releases nothing
          const unanswered = flattened(c, 0, false);
          expect(outcome(c, applyVenueRead(unanswered, ACCOUNT, SYMBOL, read(100, 0)))).toMatchObject({ send: false });
          const answered = acknowledgeSend(unanswered, 'r1', { readAfter: 10 });
          expect(outcome(c, answered)).toMatchObject({ send: false });
          expect(outcome(c, applyVenueRead(answered, ACCOUNT, SYMBOL, read(10, 0)))).toMatchObject({ send: true });
        }
      });

      it("(c) the trader's Clear releases it once the host's guards allow it, pricing what the position may not hold at the record", () => {
        for (const c of sides) {
          for (const heard of [0.01, 0.004, 0]) {
            // the host's guards: confirmed, the generation bumped, and nothing of this device working or in flight
            const inFlight = flattened(c, heard, false);
            expect(hostMayClear(c, inFlight, flatBook(c), [])).toBe(false);
            const state = acknowledgeSend(inFlight, 'r1', { venueOrderIds: ['v1'], readAfter: 10 });
            expect(hostMayClear(c, state, flatBook(c), ['r1'])).toBe(true);
            const cleared = clearReservation(state, 'r1', 20);
            expect(held(cleared)).toEqual([]);
            // what the position may not hold yet still counts, now at the record rather than unbounded
            expect(outcome(c, cleared)).toMatchObject({ send: true });
            // with the record unreadable it fails closed until a frame or read shows the position
            expect(outcome(c, cleared, { farthestBrackets: {} })).toMatchObject({
              send: false,
              decision: { reason: 'unknownBracket' },
            });
            const shown =
              heard === 0.01
                ? absorbFills(cleared, ACCOUNT, SYMBOL, { net: 0 })
                : applyVenueRead(cleared, ACCOUNT, SYMBOL, read(20, 0));
            expect(outcome(c, shown, { farthestBrackets: {} })).toMatchObject({ send: true });
          }
          // a resting order of this device's on the side keeps the Clear refused: the trader cancels it first
          const resting = flatBook(c, { orders: [limitEntry(c.side, 60_000 - c.sign * 100, 0.01, { id: 'e1' })] });
          expect(hostMayClear(c, flattened(c, 0.01), resting, ['r1'])).toBe(false);
        }
      });

      it('(c) a timed-out rider keeps the Clear refused until a venue read issued no earlier than readAfter resolves it', () => {
        for (const c of sides) {
          // part or none of its fill heard: a fill heard whole is absorbed by any flat position, path (a)
          for (const heard of [0.004, 0]) {
            // timed out: its outcome is unknown and the order may be working, so it is still in flight
            const timedOut = flattened(c, heard, { readAfter: 10 });
            expect(hostMayClear(c, timedOut, flatBook(c), [])).toBe(false);
            expect(hostMayClear(c, timedOut, flatBook(c), [], 100)).toBe(true);
            // a read before readAfter resolves nothing and releases nothing
            const early = applyVenueRead(timedOut, ACCOUNT, SYMBOL, read(9, 0));
            expect(held(early)).toEqual(['r1']);
            expect(hostMayClear(c, early, flatBook(c), [], 9)).toBe(false);
            expect(outcome(c, early)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
            // the read at readAfter resolves the send and is path (b): it releases the rider outright
            const resolved = applyVenueRead(early, ACCOUNT, SYMBOL, read(10, 0));
            expect(held(resolved)).toEqual([]);
            expect(hostMayClear(c, resolved, flatBook(c), [], 10)).toBe(true);
            expect(outcome(c, resolved)).toMatchObject({ send: true });
            // where that read cannot release it (an entry rests beside it), it still resolves the send: once the
            // trader cancels the entry the Clear is allowed, and releases it
            const entry = limitEntry(c.side, 60_000 - c.sign * 100, 0.01, { id: 'e1' });
            const beside = applyVenueRead(
              early,
              ACCOUNT,
              SYMBOL,
              read(10, 0, [{ id: 'e1', clientOrderId: 'e1', status: OrderStatus.Open, side: c.buy }]),
            );
            expect(held(beside)).toEqual(['r1']);
            expect(hostMayClear(c, beside, flatBook(c, { orders: [entry] }), [], 10)).toBe(false);
            expect(hostMayClear(c, beside, flatBook(c), [], 9)).toBe(false);
            expect(hostMayClear(c, beside, flatBook(c), [], 10)).toBe(true);
            expect(outcome(c, clearReservation(beside, 'r1', 20))).toMatchObject({ send: true });
          }
        }
      });

      it('property: every run that ends flat with a market rider unabsorbed is released by any of the three paths, never wedged', () => {
        // Long or short, open beside a full stop; 1-3 market riders are admitted riding it (`bracketStop: null`) and
        // reserved; each is answered with a venue id, times out without one, or is still unanswered. Each fills at the
        // venue; its fill events are heard whole, in two parts, in part, or lost, and the store's frames absorb when
        // they come. A take profit (always heard: no reservation holds it) flattens the position, with or without a
        // frame after it. Every run left blocked is then released by one evidence path: (a) the flat frame, only where
        // every fill was heard; (b) a venue read issued at the latest readAfter; (c) the trader's Clear of every held
        // rider, once nothing of this device's is in flight. A timed-out send stays in flight until a read issued no
        // earlier than its readAfter resolves it, so the Clear first refuses and then follows that read, which is
        // itself path (b). Each must leave an opening that fits admitted.
        const RUNS = 2_000;
        const stats = {
          blocked: 0,
          wedged: 0,
          absorbed: 0,
          read: 0,
          cleared: 0,
          clearRefused: 0,
          lost: 0,
          timedOut: 0,
          unanswered: 0,
        };
        for (let run = 0; run < RUNS; run++) {
          const random = seededRandom(run + 1_700_001);
          const pick = (n: number) => Math.floor(random() * n);
          const c = sides[pick(2)];
          const sign = c.sign;
          const stop = c.side === LONG ? 59_400 + pick(500) : 60_600 - pick(500);
          const planned = c.side === LONG ? { long: stop } : { short: stop };
          const farther = random() < 0.5 ? stop - sign * pick(600) : stop;
          const farthestBrackets = c.side === LONG ? { long: farther } : { short: farther };
          const heldSize = (10 + pick(40)) * 0.001;
          const open = enforcedRiskBook({
            positions: [openPosition(c.side, heldSize, 60_000)],
            orders: [stopOrder(c.side, stop, 0, { id: 'stop' })],
            plannedStops: planned,
            farthestBrackets,
          });
          const flat = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
            enforcedRiskBook({ plannedStops: planned, farthestBrackets, ...extra });
          const fits = (state: EnforcedRiskReservations) =>
            enforceOpeningRisk(withReservations(flat(), state, ACCOUNT, SYMBOL), rider(c, 0.001), 'refuse').send;
          let state = NO_RESERVATIONS;
          const riders: { id: string; size: number; ack: 'venue' | 'timeout' | 'none' }[] = [];
          for (let i = 1 + pick(3); i > 0; i--) {
            const outcome = enforceOpeningRisk(
              withReservations(open, state, ACCOUNT, SYMBOL),
              rider(c, (1 + pick(10)) * 0.001),
              'cap',
            );
            if (!outcome.send) continue;
            const [part] = outcome.sends;
            expect(part.bracketStop).toBeNull();
            const id = `r${riders.length}`;
            state = reserveSend(state, send(id, part.nativeSize, { side: c.buy, bracketStop: null }));
            const roll = random();
            const ack = roll < 0.6 ? 'venue' : roll < 0.8 ? 'timeout' : 'none';
            if (ack === 'venue')
              state = acknowledgeSend(state, id, { venueOrderIds: [`v-${id}`], readAfter: 50 + pick(50) });
            if (ack === 'timeout') state = acknowledgeSend(state, id, { readAfter: 50 + pick(50) });
            riders.push({ id, size: part.nativeSize, ack });
          }
          if (riders.length === 0) continue;
          let t = 1;
          let position = sign * heldSize;
          let allHeard = true;
          for (const r of riders) {
            const roll = random();
            const parts =
              roll < 0.4 ? [r.size] : roll < 0.65 ? [r.size / 3, (2 * r.size) / 3] : roll < 0.85 ? [r.size / 2] : [];
            if (roll >= 0.65) allHeard = false;
            let filled = 0;
            for (const size of parts) {
              state = recordFill(
                state,
                fill(r.id, size, t++, 60_000 + sign * pick(60), c.buy),
                position + sign * filled,
              );
              filled += size;
            }
            position += sign * r.size;
            if (random() < 0.5) state = absorbFills(state, ACCOUNT, SYMBOL, { net: position });
          }
          if (!allHeard) stats.lost++;
          const total = Math.abs(position);
          state = recordFill(
            state,
            { ...fill('tp', total, t++, c.side === LONG ? 61_000 : 59_000, c.close), clientOrderId: undefined },
            position,
          );
          position = 0;
          if (random() < 0.5) state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
          // under the premise every fill is heard before its frame, so once flat a frame always absorbs them
          if (allHeard && fits(absorbFills(state, ACCOUNT, SYMBOL, { net: 0 })) !== true) {
            throw new Error(`run ${run}: the flat frame did not release ${JSON.stringify(state)}`);
          }
          if (fits(state)) continue;
          stats.blocked++;
          // the host answers every send by its answer or timeout: that sets readAfter and releases nothing
          for (const r of riders.filter((o) => o.ack === 'none')) {
            stats.unanswered++;
            state = acknowledgeSend(state, r.id, { readAfter: 50 + pick(50) });
            if (fits(state)) throw new Error(`run ${run}: an ack released ${r.id}`);
          }
          if (riders.some((r) => r.ack === 'timeout')) stats.timedOut++;
          const paths = allHeard ? ['absorb', 'absorb', 'read', 'clear'] : ['read', 'clear'];
          const path = paths[pick(paths.length)];
          let released: EnforcedRiskReservations;
          if (path === 'absorb') {
            stats.absorbed++;
            released = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
          } else if (path === 'read') {
            stats.read++;
            const issuedAt = Math.max(t, ...state.sends.map((r) => r.readAfter ?? 0));
            // a terminal row for a filled market order may come back too; it is not live
            const orders = riders
              .filter((r) => r.ack === 'venue' && random() < 0.5)
              .map((r) => ({ id: `v-${r.id}`, status: OrderStatus.Closed, side: c.buy }));
            released = applyVenueRead(state, ACCOUNT, SYMBOL, read(issuedAt, 0, orders));
          } else {
            stats.cleared++;
            const answered = riders.filter((r) => r.ack === 'venue').map((r) => r.id);
            let latestRead = -Infinity;
            let resolving = state;
            if (!hostMayClear(c, state, flat(), answered)) {
              // only a timed-out send, unresolved, refuses it; the read that resolves it is itself path (b)
              if (!state.sends.some((r) => !answered.includes(r.sendId)))
                throw new Error(`run ${run}: the host's guard refuses the Clear with every send answered`);
              stats.clearRefused++;
              latestRead = Math.max(t, ...state.sends.map((r) => r.readAfter ?? 0));
              resolving = applyVenueRead(state, ACCOUNT, SYMBOL, read(latestRead, 0));
              if (!hostMayClear(c, resolving, flat(), answered, latestRead))
                throw new Error(`run ${run}: a read at readAfter left the Clear refused`);
            }
            released = resolving.sends.reduce((at, r) => clearReservation(at, r.sendId, t + 1), resolving);
          }
          if (!fits(released)) {
            stats.wedged++;
            throw new Error(`run ${run}: ${path} left the side wedged: ${JSON.stringify(released)}`);
          }
        }
        expect(stats.wedged).toBe(0);
        expect(stats.blocked).toBeGreaterThan(RUNS / 3);
        expect(stats.absorbed).toBeGreaterThan(RUNS / 20);
        expect(stats.read).toBeGreaterThan(RUNS / 10);
        expect(stats.cleared).toBeGreaterThan(RUNS / 10);
        expect(stats.clearRefused).toBeGreaterThan(RUNS / 50);
        expect(stats.lost).toBeGreaterThan(RUNS / 5);
        expect(stats.timedOut).toBeGreaterThan(RUNS / 20);
        expect(stats.unanswered).toBeGreaterThan(RUNS / 20);
      }, 300_000);
    });

    it("an amend that removes a resting entry's bracket keeps the open position priced at the old one", () => {
      let state = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.02, { price: 59_900, marketFilled: false, bracketStop: 59_000 }),
      );
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      const whole = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.02, 59_000);
      const read = (at: EnforcedRiskReservations, orders: Order[] = []) =>
        readEnforcedRiskBudget(withReservations(longBook({ ...wideMax, orders }), at, ACCOUNT, SYMBOL), LONG)
          ?.committedLoss;
      expect(read(state)).toBeCloseTo(whole, 4);
      const removed = reserveAmend(state, amendOf('a1', 59_900, 0.02, { bracketStop: null }));
      const row = limitEntry(LONG, 59_900, 0.02, { id: 'v1', clientOrderId: 'c1' });
      const accepted = acknowledgeSend(removed, 'a1', { readAfter: 2, accepted: true });
      // the venue may not have applied it: 59,000 still bounds the whole position, with its row or without (while
      // pending and no row shows either terms, each layer counts on its own: the documented brief double count)
      expect(read(removed)).toBeCloseTo(whole + addedLong(59_900, 0.02, 59_000), 4);
      for (const [at, orders] of [
        [removed, [row]],
        [accepted, []],
        [accepted, [row]],
      ] as const) {
        expect(read(at, [...orders])).toBeCloseTo(whole, 4);
      }
      expect(read(releaseNotSent(removed, 'a1'))).toBeCloseTo(whole, 4);
    });

    it('open: entries with attached stops never take the venue past the max loss, per order or with any bracket on the whole position', () => {
      // An open position (long or short) with a full stop. Limit entries are gated in cap mode, riding the
      // position's stop or with their own attached stop (nearer or farther), sent and reserved with the bracket the
      // outcome names (null when riding). Rows show with or without their `stopLoss`; acks bind venue ids; a reload
      // rebuilds the ledger from the rows (rows report the attached stop, the open premise). Amends move or remove an
      // entry's bracket through `decideEntryStopAmend` (applied at once, later or never; accepted, timed out or
      // refused), the trader tightens the position's stop, and market adds are gated beside the entries. The venue
      // truth is the worse of per-order stops and whole-position stops (the last bracket to fill replaces the
      // position's stop, and a flattened trade keeps no stop), over every set of entries the trader may cancel: after
      // every step it must fit the max loss, and the gate's book must count at least it, or no bound when it has none.
      // Round 15: on half the runs the venue's rows never report the attached stop, so a reload leaves every entry's
      // stop unknown; another device places entries this one never reserved; the host folds every bracket into the
      // record, which some reads cannot see. With the record unreadable the gate must refuse every opening instead.
      // Round 16: a take profit or reduce-only close may flatten the position at any point of the walk (before it,
      // or after any fill or stop), closing every open lot at the market and taking the position's stop and every
      // filled entry's bracket with it; resting entries keep their own. On some runs the host cannot attach a stop
      // to a resting order, so a resting entry without its own must refuse while a market add still rides.
      const RUNS = 3_000;
      const BUFFER = 0.0005;
      const FEE = 0.0005;
      const stats = {
        admitted: 0,
        admittedRiding: 0,
        admittedFarther: 0,
        refusedBeyond: 0,
        wholeWorse: 0,
        unbounded: 0,
        reloads: 0,
        amends: 0,
        amendsRefused: 0,
        marketAdmitted: 0,
        marketFarther: 0,
        tightened: 0,
        tighteningRefused: 0,
        tighteningRefusedLoss: 0,
        elsewhere: 0,
        unreportedReloads: 0,
        unknownPriced: 0,
        unknownRefused: 0,
        flattenedWorse: 0,
        restingRefused: 0,
        marketRiding: 0,
      };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + 1_400_001);
        const pick = (n: number) => Math.floor(random() * n);
        const isLong = random() < 0.5;
        const side = isLong ? LONG : SHORT;
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        // long-space prices map to the side: stops on integers, entries on halves, so nothing ties
        const at = (x: number) => (isLong ? x : 120_000 - x);
        /** `a` is reached after `b` as price walks toward the stops. */
        const after = (a: number, b: number) => (isLong ? a < b : a > b);
        const exitAt = (stop: number) => stop * (isLong ? 1 - BUFFER : 1 + BUFFER);
        const lotLoss = (size: number, entry: number, exit: number) => size * (isLong ? entry - exit : exit - entry);
        let stop = at(59_000 + pick(900));
        const heldSize = (5 + pick(60)) * 0.001;
        // the venue's rows report the attached stop on half the runs
        const reports = random() < 0.5;
        // the host attaches a stop to a resting order on most runs
        const attaches = random() < 0.7;
        // the host's durable record of every bracket; some reads cannot see it
        let record = stop;
        let recordUnread = false;
        const fold = (bracket: number | null | undefined) => {
          if (typeof bracket === 'number' && after(bracket, record)) record = bracket;
        };
        type Entry = {
          id: string;
          price: number;
          size: number;
          venue: number | null;
          shown: boolean;
          row: boolean;
          clientId: boolean;
          acked: boolean;
          /** This host knows the entry's stop: it sent it, or a row reported it. */
          hostKnows: boolean;
          pending: { amendId: string; bracket: number | null; applied: boolean }[];
        };
        const entries: Entry[] = [];
        let state = NO_RESERVATIONS;
        let amendCount = 0;
        const rows = () =>
          entries.flatMap((e) =>
            e.row
              ? [
                  limitEntry(side, e.price, e.size, {
                    id: `v-${e.id}`,
                    clientOrderId: e.clientId ? e.id : undefined,
                    ...(reports && e.shown && e.venue !== null ? { stopLoss: e.venue } : {}),
                  }),
                ]
              : [],
          );
        const book = () =>
          enforcedRiskBook({
            positions: [openPosition(side, heldSize, 60_000)],
            orders: [stopOrder(side, stop, 0, { id: 'stop' }), ...rows()],
            plannedStops: isLong ? { long: stop } : { short: stop },
            farthestBrackets: recordUnread ? {} : isLong ? { long: record } : { short: record },
            attachedStopOnResting: attaches,
          });
        const gated = () => withReservations(book(), state, ACCOUNT, SYMBOL);
        type Lot = { price: number; size: number; bracket: number | null };
        /**
         * Per order: each bracket closes its own lot, the full stop everything, once. With `flattenAfter`, a take profit
         * or close flattens the position after that many fills and stops, at the market: the full stop and every
         * filled lot's bracket go with it.
         */
        const perOrder = (atOnce: Lot | undefined, resting: Lot[], flattenAfter?: number) => {
          let total = 0;
          let events = 0;
          let market = 60_000;
          const held: { size: number; price: number; own: number | null; entered: boolean }[] = [
            { size: heldSize, price: 60_000, own: null, entered: false },
          ];
          if (atOnce) held.push({ ...atOnce, own: atOnce.bracket, entered: true });
          let full: number | undefined = stop;
          const queue = [...resting].sort((a, b) => (isLong ? b.price - a.price : a.price - b.price));
          const close = (lot: (typeof held)[number], price: number) => {
            const exit = exitAt(price);
            total +=
              lotLoss(lot.size, lot.price, exit) +
              FEE * lot.size * exit +
              (lot.entered ? FEE * lot.size * lot.price : 0);
          };
          for (;;) {
            if (events++ === flattenAfter) {
              for (const lot of held.splice(0)) close(lot, market);
              full = undefined;
            }
            const next = queue[0];
            const stops = [
              ...(full === undefined ? [] : [full]),
              ...held.flatMap((l) => (l.own === null ? [] : [l.own])),
            ];
            const nearest = stops.length > 0 ? stops.reduce((a, b) => (after(a, b) ? b : a)) : undefined;
            if (next && (nearest === undefined || !after(next.price, nearest))) {
              queue.shift();
              held.push({ size: next.size, price: next.price, own: next.bracket, entered: true });
              market = next.price;
              continue;
            }
            if (nearest === undefined) break;
            market = nearest;
            if (full !== undefined && nearest === full) {
              for (const lot of held.splice(0)) close(lot, full);
              full = undefined;
            } else {
              for (const lot of held.filter((l) => l.own === nearest)) close(lot, nearest);
              held.splice(0, held.length, ...held.filter((l) => l.own !== nearest));
            }
          }
          return held.length > 0 ? Infinity : total;
        };
        /** Whole-position: each filled bracket replaces the position's stop; a flattened trade keeps none. */
        const wholePosition = (atOnce: Lot | undefined, resting: Lot[], flattenAfter?: number) => {
          let total = 0;
          let events = 0;
          let market = 60_000;
          let open: { size: number; price: number; entered: boolean }[] = [
            { size: heldSize, price: 60_000, entered: false },
          ];
          let governing: number | undefined = stop;
          if (atOnce) {
            open.push({ ...atOnce, entered: true });
            if (atOnce.bracket !== null) governing = atOnce.bracket;
          }
          const flatten = (price: number) => {
            const exit = exitAt(price);
            for (const lot of open) {
              total +=
                lotLoss(lot.size, lot.price, exit) +
                FEE * lot.size * exit +
                (lot.entered ? FEE * lot.size * lot.price : 0);
            }
            open = [];
            governing = undefined;
          };
          const closeAtMarket = () => {
            if (events++ === flattenAfter) flatten(market);
          };
          for (const next of [...resting].sort((a, b) => (isLong ? b.price - a.price : a.price - b.price))) {
            closeAtMarket();
            if (governing !== undefined && after(next.price, governing)) {
              market = governing;
              flatten(governing);
              closeAtMarket();
            }
            // filled with nothing to close it: the trader may cancel whatever would have brought a stop later
            if (governing === undefined && next.bracket === null) return Infinity;
            open.push({ size: next.size, price: next.price, entered: true });
            market = next.price;
            if (next.bracket !== null) governing = next.bracket;
          }
          closeAtMarket();
          if (governing !== undefined) flatten(governing);
          return open.length > 0 ? Infinity : total;
        };
        const trueLoss = (atOnce?: Lot) => {
          const lots = entries.map((e) => ({ price: e.price, size: e.size, bracket: e.venue }));
          let worst = 0;
          let wholeWorse = false;
          let flattenedWorse = false;
          for (let mask = 0; mask < 1 << lots.length; mask++) {
            const kept = lots.filter((_, i) => mask & (1 << i));
            const p = perOrder(atOnce, kept);
            const w = wholePosition(atOnce, kept);
            if (w > p + 1e-9) wholeWorse = true;
            worst = Math.max(worst, p, w);
            // a take profit or close may flatten the position first, at any point of the walk
            for (let at = 0; at <= 2 * kept.length + 1 && worst !== Infinity; at++) {
              const flattened = Math.max(perOrder(atOnce, kept, at), wholePosition(atOnce, kept, at));
              if (flattened > Math.max(p, w) + 1e-9) flattenedWorse = true;
              worst = Math.max(worst, flattened);
            }
            if (worst === Infinity) break;
          }
          if (wholeWorse) stats.wholeWorse++;
          if (flattenedWorse) stats.flattenedWorse++;
          return worst;
        };
        const fail = (what: string) =>
          new Error(`run ${run}: ${what}: ${JSON.stringify({ isLong, stop, heldSize, entries, state })}`);
        const check = () => {
          const truth = trueLoss();
          const budget = readEnforcedRiskBudget(gated(), side);
          if (budget === null) {
            // only an unknown stop with no readable record may blind the gate, and then every opening refuses
            const refused = decide(gated(), {
              side: entrySide,
              legs: [{ price: 60_000, nativeSize: 0.001, marketFilled: true }],
              attachedStop: at(59_990),
            });
            if (!(refused.kind === 'refuse' && refused.reason === 'unknownBracket' && recordUnread)) {
              throw fail(`no budget, yet the gate decides ${JSON.stringify(refused)}`);
            }
            stats.unknownRefused++;
            if (truth !== Infinity && truth > 100 + 1e-6) throw fail(`the venue risks ${truth}`);
            return;
          }
          const counted = budget.committedLoss;
          if (entries.some((e) => e.row && !e.hostKnows)) stats.unknownPriced++;
          if (truth === Infinity) {
            stats.unbounded++;
            if (counted !== Infinity) throw fail(`the venue has no bound, yet the gate counts ${counted}`);
            return;
          }
          if (truth > 100 + 1e-6) throw fail(`the venue risks ${truth}`);
          if (counted === undefined || counted < truth - 1e-5 * (1 + entries.length)) {
            throw fail(`the gate counts ${counted}, true ${truth}`);
          }
        };
        const bracketNear = (price: number) =>
          at(57_500 + pick(Math.max(1, Math.floor(isLong ? price : 120_000 - price) - 57_500)));
        const actions: (() => void)[] = [
          // a limit entry, riding or with its own stop
          () => {
            if (entries.length >= 6) return;
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const price = at(58_500 + pick(1_499) + 0.5);
            const attachedStop = random() < 0.35 ? undefined : bracketNear(price);
            const candidate = {
              side: entrySide,
              legs: [{ price, nativeSize: (1 + pick(40)) * 0.001, marketFilled: false }],
              ...(attachedStop === undefined ? {} : { attachedStop }),
            };
            const outcome = enforceOpeningRisk(gated(), candidate, 'cap');
            if (!outcome.send) {
              if (outcome.decision.kind === 'refuse' && outcome.decision.reason === 'beyondLastStop')
                stats.refusedBeyond++;
              if (outcome.decision.kind === 'refuse' && outcome.decision.reason === 'restingNeedsStop') {
                if (attaches || attachedStop !== undefined) throw fail(`refused restingNeedsStop with ${attachedStop}`);
                stats.restingRefused++;
              }
              return;
            }
            const bracket = outcome.sends[0].bracketStop;
            // a resting entry always carries a stop of its own: its attached one, or the farthest it was priced at
            if (attachedStop !== undefined) expect(bracket).toBe(attachedStop);
            else if (!attaches || typeof bracket !== 'number' || after(stop, bracket)) {
              throw fail(`a resting rider was sent with ${bracket}`);
            }
            fold(bracket);
            const id = `c${entries.length}`;
            const clientId = random() < 0.8;
            entries.push({
              id,
              price,
              size: outcome.nativeSize,
              venue: bracket ?? null,
              shown: random() < 0.6,
              row: false,
              clientId,
              acked: false,
              hostKnows: true,
              pending: [],
            });
            state = reserveSend(
              state,
              send(id, outcome.nativeSize, {
                side: entrySide,
                clientIds: clientId ? [id] : [],
                price,
                marketFilled: false,
                bracketStop: bracket ?? null,
              }),
            );
            stats.admitted++;
            if (attachedStop === undefined) stats.admittedRiding++;
            else if (after(bracket as number, stop)) stats.admittedFarther++;
          },
          () => {
            const e = entries[pick(entries.length)];
            if (e) e.row = true;
          },
          () => {
            const e = entries.find((o) => !o.acked);
            if (!e) return;
            e.acked = true;
            state = acknowledgeSend(state, e.id, { venueOrderIds: [`v-${e.id}`], readAfter: 1 });
          },
          // a reload: pending amends apply now or never; where rows report the attached stop the host reads it,
          // and where they do not every entry's stop is unknown from here
          () => {
            for (const e of entries) {
              for (const a of e.pending) if (a.applied || random() < 0.5) e.venue = a.bracket;
              e.pending = [];
              e.row = true;
              e.shown = true;
              e.hostKnows = reports;
            }
            state = reserveRestingEntries(NO_RESERVATIONS, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            stats.reloads++;
            if (!reports) stats.unreportedReloads++;
          },
          // another device places an entry, gated on the same book: this one never reserved it, and on a venue
          // whose rows do not report the attached stop it cannot read its stop; the record holds its bracket
          () => {
            if (entries.length >= 6) return;
            const price = at(58_500 + pick(1_499) + 0.5);
            const attachedStop = random() < 0.35 ? undefined : bracketNear(price);
            const outcome = enforceOpeningRisk(
              gated(),
              {
                side: entrySide,
                legs: [{ price, nativeSize: (1 + pick(40)) * 0.001, marketFilled: false }],
                ...(attachedStop === undefined ? {} : { attachedStop }),
              },
              'cap',
            );
            if (!outcome.send) return;
            const bracket = outcome.sends[0].bracketStop ?? null;
            fold(bracket);
            entries.push({
              id: `e${entries.length}`,
              price,
              size: outcome.nativeSize,
              venue: bracket,
              shown: true,
              row: true,
              clientId: false,
              acked: true,
              hostKnows: reports,
              pending: [],
            });
            stats.elsewhere++;
          },
          // an amend moves an entry's bracket, or rarely removes it
          () => {
            const amendable = entries.filter((o) => o.row);
            const e = amendable[pick(amendable.length)];
            if (!e) return;
            const current = e.pending.length > 0 ? e.pending[e.pending.length - 1].bracket : e.venue;
            const bracket = random() < 0.1 ? null : bracketNear(e.price);
            const amendId = `a${amendCount++}`;
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const unamendedBook = withReservations(book(), state, ACCOUNT, SYMBOL);
            // the host folds the amend's bracket into the record before deciding (taking it back if refused) or only
            // once it sends it (review B B1: the gate must not need it first)
            const recordBefore = record;
            const foldFirst = random() < 0.5;
            if (foldFirst) fold(bracket);
            state = reserveAmend(state, {
              amendId,
              venueOrderId: `v-${e.id}`,
              clientOrderId: e.clientId ? e.id : undefined,
              account: ACCOUNT,
              symbol: SYMBOL,
              side: entrySide,
              leg: 'net',
              price: e.price,
              marketFilled: false,
              nativeFilled: 0,
              nativeRemaining: e.size,
              bracketStop: bracket,
            });
            stats.amends++;
            const decision = decideEntryStopAmend(unamendedBook, gated(), side, {
              fromStop: e.hostKnows ? (current ?? undefined) : undefined,
              toStop: bracket,
            });
            if (decision.kind !== 'allow') {
              state = releaseNotSent(state, amendId);
              record = recordBefore;
              stats.amendsRefused++;
              return;
            }
            if (!foldFirst) fold(bracket);
            const applied = random() < 0.5;
            if (applied) {
              for (const a of e.pending) a.applied = true;
              e.venue = bracket;
            }
            e.pending.push({ amendId, bracket, applied });
            if (random() < 0.5) e.shown = true;
          },
          // the oldest pending amend is answered: accepted, timed out or refused
          () => {
            const e = entries.find((o) => o.pending.length > 0);
            if (!e) return;
            const [amend] = e.pending.splice(0, 1);
            const roll = random();
            if (!amend.applied && roll < 0.5) {
              state = releaseNotSent(state, amend.amendId);
              return;
            }
            const accepted = amend.applied ? roll < 0.6 : roll < 0.75;
            if (accepted && !amend.applied && !e.pending.some((a) => a.applied)) e.venue = amend.bracket;
            state = acknowledgeSend(state, amend.amendId, { readAfter: 1, ...(accepted ? { accepted: true } : {}) });
          },
          // the trader tightens the position's stop: closer passes unless it may strand an entry whose stop the gate
          // cannot read (TEAL-485), or the record is unreadable, or it may take the venue past the max loss and the
          // floor under its loss before (round 5: the gate's count before may read the venue high)
          () => {
            const next = isLong ? Math.min(59_990, stop + 1 + pick(300)) : Math.max(60_010, stop - 1 - pick(300));
            // already at the market's edge: an edit to the same price moves nothing
            if (next === stop) return;
            // the host decides on its book with the reservations, as for openings
            const edit = editStop(gated(), side, 'stop', next, 'refuse');
            if (edit.kind === 'refuse' && edit.reason === 'unknownBracket' && recordUnread) return;
            if (edit.kind === 'refuse' && edit.reason === 'beyondLastStop') {
              // it names what to cancel: here a row or reservation whose stop the gate cannot read
              if (!edit.unknownBracketEntries?.length)
                throw fail(`tightening refused: ${JSON.stringify(edit)} to ${next}`);
              stats.tighteningRefused++;
              return;
            }
            if (edit.kind === 'refuse' && edit.reason === 'exceedsMaxLoss') {
              stats.tighteningRefusedLoss++;
              return;
            }
            if (edit.kind !== 'allow') throw fail(`tightening refused: ${JSON.stringify(edit)} to ${next}`);
            stop = next;
            stats.tightened++;
          },
          // a market add beside the entries, riding or with its own stop: gated, never kept
          () => {
            const attachedStop = random() < 0.4 ? undefined : at(57_500 + pick(2_499));
            const outcome = enforceOpeningRisk(
              gated(),
              {
                side: entrySide,
                legs: [{ price: 60_000, nativeSize: (1 + pick(40)) * 0.001, marketFilled: true }],
                ...(attachedStop === undefined ? {} : { attachedStop }),
              },
              'cap',
            );
            if (!outcome.send) return;
            const bracket = outcome.sends[0].bracketStop ?? null;
            if (attachedStop === undefined && bracket !== null) throw fail(`a market rider was sent with ${bracket}`);
            if (attachedStop === undefined) stats.marketRiding++;
            const lot = { price: 60_000 * (isLong ? 1 + BUFFER : 1 - BUFFER), size: outcome.nativeSize, bracket };
            const truth = trueLoss(lot);
            if (truth > 100 + 1e-6) throw fail(`a market add of ${outcome.nativeSize} at ${bracket} risks ${truth}`);
            stats.marketAdmitted++;
            if (bracket !== null && after(bracket, stop)) stats.marketFarther++;
          },
        ];
        const weights = [3, 1.5, 1, 0.4, 0.8, 1.5, 1, 0.6, 1.2];
        const total = weights.reduce((t, w) => t + w, 0);
        // the held position itself must fit, or nothing is ever admitted
        if (wholePosition(undefined, []) > 100) continue;
        for (let step = 0; step < 16; step++) {
          recordUnread = random() < 0.1;
          let roll = random() * total;
          actions[weights.findIndex((w) => (roll -= w) < 0)]();
          check();
        }
      }
      // an entry whose stop is unknown may flatten the trade at its fill, so fewer riding entries below one fit
      expect(stats.admitted).toBeGreaterThan(RUNS * 0.9);
      expect(stats.admittedRiding).toBeGreaterThan(RUNS / 6);
      expect(stats.admittedFarther).toBeGreaterThan(RUNS / 4);
      expect(stats.refusedBeyond).toBeGreaterThan(RUNS / 20);
      expect(stats.wholeWorse).toBeGreaterThan(RUNS);
      // round 16: no resting entry is left without a stop of its own, so the venue always has a bound
      expect(stats.unbounded).toBe(0);
      expect(stats.reloads).toBeGreaterThan(RUNS / 5);
      expect(stats.amends).toBeGreaterThan(RUNS / 2);
      expect(stats.amendsRefused).toBeGreaterThan(RUNS / 20);
      expect(stats.marketAdmitted).toBeGreaterThan(RUNS / 2);
      expect(stats.marketFarther).toBeGreaterThan(RUNS / 10);
      expect(stats.tightened).toBeGreaterThan(RUNS / 2);
      // only a tightening that strands an entry anew refuses (review A B2)
      expect(stats.tighteningRefused).toBeGreaterThan(RUNS / 100);
      expect(stats.elsewhere).toBeGreaterThan(RUNS / 4);
      expect(stats.unreportedReloads).toBeGreaterThan(RUNS / 10);
      expect(stats.unknownPriced).toBeGreaterThan(RUNS);
      expect(stats.unknownRefused).toBeGreaterThan(RUNS / 10);
      expect(stats.flattenedWorse).toBeGreaterThan(RUNS / 10);
      expect(stats.restingRefused).toBeGreaterThan(RUNS / 20);
      expect(stats.marketRiding).toBeGreaterThan(RUNS / 10);
    }, 900_000);

    it("decideEntryStopAmend: open, moving a resting entry's bracket farther is priced on the whole position", () => {
      const base = acknowledgeSend(
        reserveSend(NO_RESERVATIONS, send('c1', 0.02, { price: 59_900, marketFilled: false, bracketStop: 59_700 })),
        'c1',
        { venueOrderIds: ['v1'], readAfter: 1 },
      );
      const amended = (bracketStop: number | null) => reserveAmend(base, amendOf('a1', 59_900, 0.02, { bracketStop }));
      const decideAmend = (toStop: number | null) =>
        decideEntryStopAmend(
          withReservations(longBook(), base, ACCOUNT, SYMBOL),
          withReservations(longBook(), amended(toStop), ACCOUNT, SYMBOL),
          LONG,
          { fromStop: 59_700, toStop },
        );
      // per order this entry alone risks about 5 at 59,000; the whole position there risks about 127
      expect(decideAmend(59_000)).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      expect(decideAmend(59_650)).toEqual({ kind: 'allow' });
      expect(decideAmend(59_750)).toEqual({ kind: 'allow' });
    });

    describe('review round 15: open, an entry whose stop is unknown prices at the record', () => {
      const unknownRow = (extra: Partial<Order> = {}) => limitEntry(LONG, 59_900, 0.05, { id: 'u1', ...extra });
      const named = { orderId: 'u1', side: OrderSide.Buy, price: 59_900, nativeSize: 0.05 };
      const why =
        'The resting entry buy 0.05 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it.';

      it('lead gap: beside an open position, an entry whose rows never report its farther stop prices the whole position at the record', () => {
        // this venue's rows never report the attached stop; the entry was sent with 59,000, which the venue applies to
        // the whole position once it fills. Read as riding the position's 59,800 it counted about 120 too little.
        const book = longBook({ ...wideMax, orders: [unknownRow()], farthestBrackets: { long: 59_000 } });
        const venue = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.05, 59_000);
        const riding = heldLong(60_000, 0.1, 59_800) + addedLong(59_900, 0.05, 59_800);
        expect(venue - riding).toBeGreaterThan(100);
        expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeCloseTo(venue, 4);
        expect(committed(decide(book, marketBuy(60_000, 0.01)))).toBeCloseTo(
          venue + addedLong(MARKET_BUY, 0.01, 59_000),
          4,
        );
        // at the default $100 that trade is over-risked: every opening refuses, reducing passes
        const tight = longBook({ orders: [unknownRow()], farthestBrackets: { long: 59_000 } });
        expect(decide(tight, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
        expect(decide(tight, marketSell(60_000, 0.1, { reduceOnly: true }))).toMatchObject({ kind: 'allow' });
        expect(decide(tight, marketSell(60_000, 0.1, { closesPosition: true }))).toMatchObject({ kind: 'allow' });
        // the short mirror
        const short = shortBook({
          ...wideMax,
          orders: [limitEntry(SHORT, 60_100, 0.05, { id: 'u2' })],
          farthestBrackets: { short: 61_000 },
        });
        expect(readEnforcedRiskBudget(short, SHORT)?.committedLoss).toBeCloseTo(
          heldShort(60_000, 0.1, 61_000) + addedShort(60_100, 0.05, 61_000),
          4,
        );
      });

      it('a record nearer than the position stop widens nothing, and a reservation or row stop makes the entry known again', () => {
        const near = longBook({ ...wideMax, orders: [unknownRow()], farthestBrackets: { long: 59_850 } });
        expect(readEnforcedRiskBudget(near, LONG)?.committedLoss).toBeCloseTo(
          heldLong(60_000, 0.1, 59_800) + addedLong(59_900, 0.05, 59_800),
          4,
        );
        // its row showing 59,700 prices it there, whatever the record holds
        const shown = longBook({
          ...wideMax,
          orders: [unknownRow({ stopLoss: 59_700 })],
          farthestBrackets: { long: 59_000 },
        });
        expect(readEnforcedRiskBudget(shown, LONG)?.committedLoss).toBeCloseTo(
          heldLong(60_000, 0.1, 59_700) + addedLong(59_900, 0.05, 59_700),
          4,
        );
      });

      it('with no record for the side it refuses every opening, naming the entry to cancel', () => {
        const book = longBook({ ...wideMax, orders: [unknownRow()] });
        for (const candidate of [
          marketBuy(60_000, 0.01),
          limitBuy(59_950, 0.01),
          marketBuy(60_000, 0.01, { attachedStop: 59_500 }),
        ]) {
          for (const mode of ['cap', 'refuse'] as const) {
            expect(enforceOpeningRisk(book, candidate, mode)).toEqual({
              send: false,
              decision: {
                kind: 'refuse',
                reason: 'unknownBracket',
                reducingSize: 0,
                openingSize: 0.01,
                unknownBracketEntries: [named],
              },
              messageInfo: expect.any(Object),
              message: `Not sent. ${why}`,
            });
          }
        }
        expect(readEnforcedRiskBudget(book, LONG)).toBeNull();
        // reducing always passes
        expect(enforceOpeningRisk(book, marketSell(60_000, 0.1, { reduceOnly: true }), 'refuse')).toMatchObject({
          send: true,
          sends: [{ nativeSize: 0.1, reduceOnly: true }],
        });
        expect(decide(book, marketSell(60_000, 0.1, { closesPosition: true }))).toMatchObject({ kind: 'allow' });
        // a stop loss on the entry, or cancelling it, unblocks
        expect(
          decide(longBook({ ...wideMax, orders: [unknownRow({ stopLoss: 59_700 })] }), marketBuy(60_000, 0.01)).kind,
        ).toBe('fits');
        expect(decide(longBook(wideMax), marketBuy(60_000, 0.01)).kind).toBe('fits');
        // a hedge leg's unknown entry blocks only its own leg
        const hedged = { positionMode: PositionMode.Hedged };
        const hedgeBook = enforcedRiskBook({
          ...wideMax,
          positions: [
            openPosition(LONG, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
            openPosition(SHORT, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
          ],
          orders: [
            stopOrder(LONG, 59_800, 0, { id: 'long-stop', positionSide: LONG } as Partial<Order>),
            stopOrder(SHORT, 60_200, 0, { id: 'short-stop', positionSide: SHORT } as Partial<Order>),
            limitEntry(SHORT, 60_100, 0.05, { id: 'u2' }),
          ],
        });
        expect(decide(hedgeBook, marketSell(60_000, 0.01, { positionSide: SHORT }))).toMatchObject({
          reason: 'unknownBracket',
        });
        expect(decide(hedgeBook, marketBuy(60_000, 0.01, { positionSide: LONG })).kind).toBe('fits');
      });

      it('flat, the same refusal gives the same guidance, and several entries are all named', () => {
        const flat = enforcedRiskBook({
          plannedStops: { long: 59_000 },
          farthestBrackets: {},
          orders: [unknownRow({ amount: 0.02, remaining: 0.02 })],
        });
        expect(enforceOpeningRisk(flat, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
          send: false,
          decision: { reason: 'unknownBracket', unknownBracketEntries: [{ ...named, nativeSize: 0.02 }] },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The resting entry buy 0.02 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it.',
        });
        // a running TWAP the order list cannot show is named by its algo id
        const twap: EnforcedRiskWorkingEntry = {
          side: OrderSide.Buy,
          id: 'twap-1',
          price: 59_800,
          nativeSize: 0.03,
          marketFilled: false,
        };
        const several = longBook({ ...wideMax, orders: [unknownRow()], extraEntries: [twap] });
        expect(enforceOpeningRisk(several, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
          send: false,
          decision: {
            reason: 'unknownBracket',
            unknownBracketEntries: [named, { orderId: 'twap-1', side: OrderSide.Buy, price: 59_800, nativeSize: 0.03 }],
          },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The resting entries buy 0.05 at 59900 and buy 0.03 at 59800 have no stop loss this app can read, so their risk cannot be measured. Cancel them.',
        });
        expect(unknownBracketMessage()).toBe(
          "A resting entry's stop loss cannot be read, so its risk cannot be measured. Cancel that entry.",
        );
        // a flip's opening part says so too, and that the close goes through
        const flipBook = enforcedRiskBook({
          positions: [openPosition(SHORT, 0.1, 60_000)],
          orders: [stopOrder(SHORT, 60_200, 0, { id: 'stop' }), unknownRow()],
          plannedStops: { long: 59_000 },
          farthestBrackets: {},
        });
        expect(enforceOpeningRisk(flipBook, marketBuy(60_000, 0.12), 'refuse')).toMatchObject({
          send: false,
          messageInfo: expect.any(Object),
          message: `Not sent: this order would flip the position, and its opening part is refused. ${why} A reduce-only close of the existing position goes through.`,
        });
      });

      it('a stop edit or entry stop amend refused for an unknown stop says which entry to fix', () => {
        const book = longBook({ ...wideMax, orders: [unknownRow()] });
        // TEAL-485: with an entry on the side, closer is modelled too, so the same gap refuses it where it crosses that
        // entry; short of it, a stop moved closer is admitted whatever the data (rule B)
        expect(editStop(book, LONG, 'stop', 59_700, 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved farther. ${why}`,
          unknownBracketEntries: [named],
        });
        expect(editStop(book, LONG, 'stop', 59_850, 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book, LONG, 'stop', 59_950, 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. ${why}`,
          unknownBracketEntries: [named],
        });
        const amendBook = (stopLoss: number) =>
          longBook({ ...wideMax, orders: [unknownRow(), limitEntry(LONG, 59_950, 0.01, { id: 'v1', stopLoss })] });
        expect(
          decideEntryStopAmend(amendBook(59_700), amendBook(59_500), LONG, { fromStop: 59_700, toStop: 59_500 }),
        ).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Entry's stop loss not moved farther. ${why} Moving it closer still works.`,
          unknownBracketEntries: [named],
        });
        expect(
          decideEntryStopAmend(amendBook(59_700), amendBook(59_750), LONG, { fromStop: 59_700, toStop: 59_750 }),
        ).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Entry's stop loss not moved. ${why}`,
          unknownBracketEntries: [named],
        });
      });

      it('an amend removing a stop nobody read keeps it priced at the record, pending or answered', () => {
        // reloaded on a venue whose rows never report the attached stop, the entry's stop is unknown; the venue may
        // never apply the removal, and lots it filled before may carry the old stop either way
        const row = unknownRow({ id: 'v1' });
        const reloaded = reserveRestingEntries(NO_RESERVATIONS, longBook({ orders: [row] }), ACCOUNT, SYMBOL, {
          at: 1,
          hedged: false,
        });
        const removed = reserveAmend(reloaded, amendOf('a1', 59_900, 0.05, { bracketStop: null }));
        const whole = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.05, 59_000);
        for (const [name, state] of Object.entries({
          pending: removed,
          accepted: acknowledgeSend(removed, 'a1', { readAfter: 2, accepted: true }),
          'timed out': acknowledgeSend(removed, 'a1', { readAfter: 2 }),
        })) {
          const book = (farthestBrackets: EnforcedRiskBook['farthestBrackets']) =>
            withReservations(longBook({ ...wideMax, orders: [row], farthestBrackets }), state, ACCOUNT, SYMBOL);
          expect(readEnforcedRiskBudget(book({ long: 59_000 }), LONG)?.committedLoss, name).toBeCloseTo(whole, 4);
          expect(decide(book({}), marketBuy(60_000, 0.01)), name).toMatchObject({ reason: 'unknownBracket' });
        }
      });

      it('its stop may also be nearer: an entry riding the position that fills after it is beyond the last stop', () => {
        // its unread stop may be 59,850: filled at 59,900 it replaces the position's stop and closes everything at
        // 59,850, and a riding buy at 59,500 then opens with nothing to close it
        const book = enforcedRiskBook({
          ...wideMax,
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' }), limitEntry(LONG, 59_900, 0.01, { id: 'u1' })],
          farthestBrackets: { long: 59_000 },
        });
        // round 16: a resting rider carries the farthest stop it is priced at (the record, 59,000), so it is priced;
        // where the host cannot attach one it needs its own
        expect(enforceOpeningRisk(book, limitBuy(59_500, 0.01), 'refuse')).toMatchObject({
          send: true,
          sends: [{ bracketStop: 59_000 }],
        });
        expect(decide({ ...book, attachedStopOnResting: false }, limitBuy(59_500, 0.01))).toMatchObject({
          reason: 'restingNeedsStop',
        });
        // with its own stop, filling first, or at the market, the add is priced
        expect(decide(book, limitBuy(59_500, 0.01, { attachedStop: 59_400 })).kind).toBe('fits');
        expect(decide(book, limitBuy(59_950, 0.01)).kind).toBe('fits');
        expect(decide(book, marketBuy(60_000, 0.01)).kind).toBe('fits');
        // a riding entry already resting after it leaves the trade unbounded
        const both = enforcedRiskBook({
          ...wideMax,
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [
            stopOrder(LONG, 59_000, 0, { id: 'stop' }),
            limitEntry(LONG, 59_900, 0.01, { id: 'u1' }),
            limitEntry(LONG, 59_500, 0.01, { id: 'u2' }),
          ],
          farthestBrackets: { long: 59_000 },
        });
        expect(readEnforcedRiskBudget(both, LONG)).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1 });
      });
    });
  });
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

describe("Luke's review (TEAL-485)", () => {
  const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
  // long-space prices map to the side: a short mirrors the long around 100
  const sides = [
    { side: LONG, at: (x: number) => x, entrySide: OrderSide.Buy },
    { side: SHORT, at: (x: number) => 200 - x, entrySide: OrderSide.Sell },
  ] as const;
  const record = (side: PositionSide, price: number) => (side === LONG ? { long: price } : { short: price });
  /**
   * Takes each action a refused stop edit closer (or larger, not farther) offers, alone, and checks the gate admits the
   * edit after it (round 3b): cancelling the entries it names, the nearest price it names, or a stop past the market.
   * Returns the actions taken; it offers at least one.
   */
  const followAdvice = (
    book: EnforcedRiskBook,
    side: PositionSide,
    edit: Parameters<typeof decideStopEdit>[2],
    refusal: ReturnType<typeof decideStopEdit>,
  ): string[] => {
    if (refusal.kind !== 'refuse') return [];
    const admitted = (on: EnforcedRiskBook, toPrice = edit.toPrice) =>
      decideStopEdit(on, side, { ...edit, toPrice }, 'refuse').kind === 'allow';
    const fail = (why: string) => new Error(`${why}: ${refusal.message}`);
    const taken: string[] = [];
    if (/ Cancel (it|them) first\./.test(refusal.message)) {
      const named = new Set((refusal.unknownBracketEntries ?? []).map((entry) => entry.orderId));
      if (named.size === 0) throw fail('names no entry to cancel');
      const without = {
        ...book,
        orders: book.orders.filter((order) => !named.has(order.id)),
        extraEntries: (book.extraEntries ?? []).filter((entry) => entry.id === undefined || !named.has(entry.id)),
      };
      if (!admitted(without)) throw fail(`cancelling ${[...named]} is not admitted`);
      taken.push(refusal.reason === 'exceedsMaxLoss' ? 'cancelLate' : 'cancel');
    }
    const nearest = refusal.message.match(
      /The nearest stop (?:that keeps (?:it|them|every entry) covered|within the max loss) is (\d+(?:\.\d+)?)\./,
    );
    if (nearest) {
      if (!admitted(book, Number(nearest[1]))) throw fail(`${nearest[1]} is not admitted`);
      if (refusal.reason === 'exceedsMaxLoss' && refusal.maxLossPrice !== Number(nearest[1]))
        throw fail('maxLossPrice differs from the text');
      taken.push('nearest');
    }
    if (refusal.message.includes(' A stop moved past the market closes the trade and goes through.')) {
      if (!admitted(book, book.referencePrice as number)) throw fail('a stop past the market is not admitted');
      taken.push('pastMarket');
    }
    if (taken.length === 0) throw fail('offers nothing the gate admits');
    return taken;
  };

  /**
   * A reservation the gate reads with more than one set of terms (TEAL-504), in the side's prices: `unheard` may have
   * filled unheard at a worse price (`worst`); `older` may still rest at older terms (`rest`, with their bracket), and
   * where those are earlier on the walk they are also its worst fill; `pending` has an amend unanswered, so the gate
   * reads one layer at each set of terms. The venue holds one order of `size` at any of them.
   */
  type Reservation504 = {
    readonly id: string;
    readonly shape: 'unheard' | 'older' | 'pending';
    readonly price: number;
    readonly size: number;
    readonly bracket?: number;
    readonly worst?: number;
    readonly rest?: number;
    readonly restBracket?: number;
  };
  /**
   * One such reservation from `random`, in long space mapped by `at`: its own terms at `own`, older terms or an unheard
   * fill up to `spread` either side (an unheard fill no later than `latest`, which may be past the market), each set of
   * terms carrying `bracketAt` of its price, or none.
   */
  const reservation504 = (
    random: () => number,
    id: string,
    {
      at,
      own,
      size,
      spread,
      latest,
      market: last,
      bracketAt,
    }: {
      at: (x: number) => number;
      own: number;
      size: number;
      spread: number;
      latest: number;
      market: number;
      bracketAt: ((price: number) => number) | undefined;
    },
  ): Reservation504 => {
    const shape = (['unheard', 'older', 'pending'] as const)[Math.floor(random() * 3)];
    const away = Math.max(0.5, Math.round(random() * spread * 2) / 2);
    const bracket = bracketAt?.(own);
    if (shape === 'unheard') {
      return {
        id,
        shape,
        price: at(own),
        size,
        worst: at(Math.min(latest, own + away)),
        ...(bracket ? { bracket } : {}),
      };
    }
    // older terms earlier on the walk fill worse and rest on the loss side; later ones fill better
    const earlier = random() < 0.5;
    const rest = earlier ? Math.min(last - 0.5, own + away) : own - away;
    const restBracket = bracketAt === undefined ? undefined : earlier && random() < 0.5 ? bracket : bracketAt(rest);
    return {
      id,
      shape,
      price: at(own),
      size,
      rest: at(rest),
      ...(earlier && rest > own ? { worst: at(rest) } : {}),
      ...(bracket ? { bracket } : {}),
      ...(restBracket ? { restBracket } : {}),
    };
  };
  /**
   * What the gate reads for it: one entry, or one per layer while an amend is unanswered, the newer marked as the
   * other terms its order may hold (no row shows either).
   */
  const reservedEntries = (r: Reservation504, side: OrderSide, isLong: boolean): EnforcedRiskWorkingEntry[] => {
    const known = [r.bracket, r.restBracket].filter((stop): stop is number => stop !== undefined);
    const farther =
      known.length === 0 ? null : known.reduce((far, stop) => (isLong ? Math.min(far, stop) : Math.max(far, stop)));
    const bracket = { stop: farther, ...(known.length > 0 ? { knownStops: known } : {}) };
    const entry = (price: number, extra: Partial<EnforcedRiskWorkingEntry>): EnforcedRiskWorkingEntry => ({
      id: r.id,
      side,
      price,
      nativeSize: r.size,
      marketFilled: false,
      ...bracket,
      ...extra,
    });
    const worstFill = r.worst === undefined ? {} : { worstFill: { price: r.worst, marketFilled: false } };
    if (r.shape === 'pending') {
      return [entry(r.rest as number, {}), entry(r.price, { ...worstFill, alternateTerms: true })];
    }
    return [entry(r.price, { ...worstFill, ...(r.rest === undefined ? {} : { latestRest: r.rest }) })];
  };
  type VenuePart = { entries: VenueEntry[]; lots: VenueLot[]; brackets: { price: number; size: number }[] };
  /**
   * The venue's worlds for it: cancelled, resting wholly at its own or its older terms with their bracket, held from the
   * start at its worst fill with the older bracket, or half at one of those and half at another.
   */
  const reservationWorlds = (r: Reservation504): VenuePart[] => {
    const resting =
      (price: number, bracket: number | undefined) =>
      (size: number): VenuePart => ({
        entries: [{ id: r.id, price, size, ...(bracket === undefined ? {} : { bracket }) }],
        lots: [],
        brackets: [],
      });
    const heldBracket = r.restBracket ?? r.bracket;
    const places: ((size: number) => VenuePart)[] = [
      resting(r.price, r.bracket),
      ...(r.rest === undefined ? [] : [resting(r.rest, r.restBracket)]),
      ...(r.worst === undefined
        ? []
        : [
            (size: number): VenuePart => ({
              entries: [],
              lots: [{ id: r.id, price: r.worst as number, size }],
              brackets: heldBracket === undefined ? [] : [{ price: heldBracket, size }],
            }),
          ]),
    ];
    const join = (a: VenuePart, b: VenuePart): VenuePart => ({
      entries: [...a.entries, ...b.entries],
      lots: [...a.lots, ...b.lots],
      brackets: [...a.brackets, ...b.brackets],
    });
    return [
      { entries: [], lots: [], brackets: [] },
      ...places.map((place) => place(r.size)),
      ...places.flatMap((a, i) => places.slice(i + 1).map((b) => join(a(r.size / 2), b(r.size / 2)))),
    ];
  };
  /** Every combination of each reservation's venue worlds. */
  const reservationCombos = (reserved: readonly Reservation504[]): VenuePart[] => {
    let combos: VenuePart[] = [{ entries: [], lots: [], brackets: [] }];
    for (const r of reserved) {
      const worlds = reservationWorlds(r);
      combos = combos.flatMap((chosen) =>
        worlds.map((part) => ({
          entries: [...chosen.entries, ...part.entries],
          lots: [...chosen.lots, ...part.lots],
          brackets: [...chosen.brackets, ...part.brackets],
        })),
      );
    }
    return combos;
  };

  describe('every stop edit asks the model, a move closer at the same size included', () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100 stopped at 90, with a resting buy for 1 at 95 that carries no stop of its own
      const book = (stop = at(90), orders: Order[] = [limitEntry(side, at(95), 1, { id: 'entry' })]) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, market)],
          orders: [stopOrder(side, stop, 0, { id: 'stop' }), ...orders],
          farthestBrackets: record(side, at(90)),
        });
      const entry = { orderId: 'entry', side: entrySide, price: at(95), nativeSize: 1 };

      it(`${side}: Luke's example: a stop moved closer past a resting entry with no stop of its own refuses, naming it`, () => {
        // at 90 the entry fills first and the stop closes both; at 97 the stop closes the trade, then the entry fills
        expect(readEnforcedRiskBudget(book(), side)?.entriesBeyondLastStop).toBe(0);
        expect(readEnforcedRiskBudget(book(at(97)), side)?.entriesBeyondLastStop).toBe(1);
        expect(editStop(book(), side, 'stop', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The resting entry ${entrySide} 1 at ${at(95)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is ${at(94.99)}.`,
          unknownBracketEntries: [entry],
        });
      });

      it(`${side}: in the UI it snaps one tick past the entry, never to the entry's own price`, () => {
        expect(editStop(book(), side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        // a stop at the entry's own price fires on a touch and may close the trade before the entry fills
        expect(readEnforcedRiskBudget(book(at(95)), side)?.entriesBeyondLastStop).toBe(1);
        expect(readEnforcedRiskBudget(book(at(94.99)), side)?.entriesBeyondLastStop).toBe(0);
        expect(editStop(book(), side, 'stop', at(95), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
        });
        // two entries whose stops an amend removed (an unread one may carry a nearer stop, stranding the other at
        // any price): the farther one bounds the snap
        const two = {
          ...book(at(90), [
            limitEntry(side, at(95), 1, { id: 'entry' }),
            limitEntry(side, at(93), 1, { id: 'second' }),
          ]),
          bracketStopOf: () => null,
        };
        expect(readEnforcedRiskBudget(two, side)?.entriesBeyondLastStop).toBe(0);
        expect(editStop(two, side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(92.99) });
        expect(editStop(two, side, 'stop', at(97), 'refuse')).toMatchObject({
          reason: 'beyondLastStop',
          unknownBracketEntries: [entry, { orderId: 'second', side: entrySide, price: at(93), nativeSize: 1 }],
        });
      });

      it(`${side}: closer short of the entry, with the entry cancelled, or past the market still passes`, () => {
        expect(editStop(book(), side, 'stop', at(93), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(at(90), []), side, 'stop', at(97), 'refuse')).toEqual({ kind: 'allow' });
        // an entry carrying its own stop is closed by it
        const own = book(at(90), [limitEntry(side, at(95), 1, { id: 'entry', stopLoss: at(88) })]);
        expect(editStop(own, side, 'stop', at(97), 'refuse')).toEqual({ kind: 'allow' });
        // past the market it fires at once: it closes the trade as a close does, which always goes through (TEAL-495),
        // naming the entry that may then fill without it
        // the stop left past the market leaves the entry unbounded, so the trade's warning follows the close's
        const closeWarning = `Past the market this stop fires at once. The resting entry ${entrySide} 1 at ${at(95)} may then fill without it. Cancel it if the trade is done.`;
        expect(editStop(book(), side, 'stop', at(101), 'refuse')).toEqual({
          kind: 'allow',
          warning: {
            messageInfo: {
              kind: 'unboundedTrade',
              params: { entries: [entry], preceding: { kind: 'stopCloseWarning', params: { entries: [entry] } } },
            },
            message: `${closeWarning} ${unboundedWarning([entry]).message}`,
            entries: [entry],
          },
        });
        // with nothing resting nothing can reopen the trade
        expect(editStop(book(at(90), []), side, 'stop', at(101), 'refuse')).toEqual({ kind: 'allow' });
      });

      it(`${side}: a larger stop moved closer is asked too`, () => {
        // the only stop, sized for both lots at 90; made larger and moved to 97 it closes the 1 held, and the entry
        // fills after
        const sized = {
          ...book(),
          orders: [stopOrder(side, at(90), 2, { id: 'sized' }), limitEntry(side, at(95), 1, { id: 'entry' })],
        };
        expect(readEnforcedRiskBudget(sized, side)?.entriesBeyondLastStop).toBe(0);
        expect(
          decideStopEdit(
            sized,
            side,
            {
              orderId: 'sized',
              fromPrice: at(90),
              toPrice: at(97),
              fromNativeSize: 2,
              toNativeSize: 3,
              reduceOnly: true,
            },
            'refuse',
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop', unknownBracketEntries: [entry] });
      });

      it(`${side}: an entry's stop moved closer that leaves another entry past it refuses, naming that entry`, () => {
        // stopped at 80; entry a at 95 carries its stop at 85, entry b at 90 has none this app can read (record 80)
        const amendBook = (stopLoss: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(80), 0, { id: 'stop' }),
              limitEntry(side, at(95), 1, { id: 'a', stopLoss: at(stopLoss) }),
              limitEntry(side, at(90), 1, { id: 'b' }),
            ],
            farthestBrackets: record(side, at(80)),
          });
        // at 92, a's stop may replace the position's and close the trade before b fills at 90
        expect(decideEntryStopAmend(amendBook(85), amendBook(92), side, { fromStop: at(85), toStop: at(92) })).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Entry's stop loss not moved. The resting entry ${entrySide} 1 at ${at(90)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first.`,
          unknownBracketEntries: [{ orderId: 'b', side: entrySide, price: at(90), nativeSize: 1 }],
        });
        // at 89, b fills first
        expect(decideEntryStopAmend(amendBook(85), amendBook(89), side, { fromStop: at(85), toStop: at(89) })).toEqual({
          kind: 'allow',
        });
      });

      it(`${side}: a tightening that strands no entry the old stop did not already strand passes`, () => {
        // the buy at 85 is already past the stop at 90 (its stop unread, at most the record): moving the stop to 97
        // leaves it exactly as exposed as before
        const stranded = book(at(90), [limitEntry(side, at(85), 1, { id: 'far' })]);
        expect(readEnforcedRiskBudget(stranded, side)?.entriesBeyondLastStop).toBe(1);
        // admitted, and still named as unbounded
        const far = unboundedWarning([{ orderId: 'far', side: entrySide, price: at(85), nativeSize: 1 }]);
        expect(editStop(stranded, side, 'stop', at(97), 'refuse')).toEqual({ kind: 'allow', warning: far });
        expect(editStop(stranded, side, 'stop', at(92), 'snap')).toEqual({ kind: 'allow', warning: far });
        // with the buy at 95 beside it, only that one is newly stranded: it alone is named, and the snap clears it
        const both = book(at(90), [
          limitEntry(side, at(85), 1, { id: 'far' }),
          limitEntry(side, at(95), 1, { id: 'entry' }),
        ]);
        expect(editStop(both, side, 'stop', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The resting entry ${entrySide} 1 at ${at(95)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is ${at(94.99)}. ${far.message}`,
          unknownBracketEntries: [entry],
          warning: far,
        });
        expect(editStop(both, side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99), warning: far });
      });

      it(`${side}: an entry's stop moved closer passes where every entry it leaves past the stops was already past them`, () => {
        // stopped at 90; entry a at 95 carries its stop at 85; entry c at 75 has none this app can read (record 85),
        // so it is past the last stop before and after the amend
        const amendBook = (stopLoss: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(90), 0, { id: 'stop' }),
              limitEntry(side, at(95), 1, { id: 'a', stopLoss: at(stopLoss) }),
              limitEntry(side, at(75), 1, { id: 'c' }),
            ],
            farthestBrackets: record(side, at(85)),
          });
        expect(readEnforcedRiskBudget(amendBook(85), side)?.entriesBeyondLastStop).toBe(1);
        expect(decideEntryStopAmend(amendBook(85), amendBook(87), side, { fromStop: at(85), toStop: at(87) })).toEqual({
          kind: 'allow',
        });
      });
    }
  });

  describe('a stop moved closer past a resting entry still respects the max loss when a farther stop remains', () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100, whole stops at 90 and 60, a buy for 1 resting at 95 known to carry no stop, max loss 30: at 90
      // the entry fills first and the near stop closes both; at 97 the near stop closes the 1 held, then the entry
      // fills and only the stop at 60 closes it
      const book = (near: number, orders: Order[] = [limitEntry(side, at(95), 1, { id: 'entry' })]) => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 30 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [stopOrder(side, near, 0, { id: 'near' }), stopOrder(side, at(60), 0, { id: 'far' }), ...orders],
        }),
        bracketStopOf: () => null,
      });
      const entry = { orderId: 'entry', side: entrySide, price: at(95), nativeSize: 1 };
      const lossAt = (near: number) => readEnforcedRiskBudget(book(near), side)?.committedLoss as number;
      const [before, past] = side === LONG ? [15.23, 38.2] : [15.27, 38.3];

      it(`${side}: moving the near stop past the entry refuses, naming it, with the nearest stop within the max loss`, () => {
        expect(lossAt(at(90))).toBeCloseTo(before, 2);
        expect(lossAt(at(97))).toBeCloseTo(past, 2);
        expect(editStop(book(at(90)), side, 'near', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(94.99),
          messageInfo: expect.any(Object),
          message: `Stop not moved: that price risks more than the max loss. The resting entry ${entrySide} 1 at ${at(95)} would fill after this stop closes the trade, and only a farther stop closes it. Cancel it first. The nearest stop within the max loss is ${at(94.99)}.`,
          unknownBracketEntries: [entry],
        });
      });

      it(`${side}: in the UI it snaps one tick past the entry, within the larger of the max loss and the loss before`, () => {
        expect(editStop(book(at(90)), side, 'near', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        expect(lossAt(at(94.99))).toBeLessThanOrEqual(Math.max(30, before));
        // the stop at the entry's own price may fire first, and the entry then fills for the stop at 60 to close
        expect(lossAt(at(95))).toBeGreaterThan(30);
      });

      it(`${side}: a closer move short of the entry, one with the entry cancelled, or past the market passes`, () => {
        expect(editStop(book(at(90)), side, 'near', at(94), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(at(90), []), side, 'near', at(97), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(at(90)), side, 'near', at(101), 'refuse')).toEqual({
          kind: 'allow',
          warning: {
            messageInfo: expect.any(Object),
            message: `Past the market this stop fires at once. The resting entry ${entrySide} 1 at ${at(95)} may then fill without it. Cancel it if the trade is done.`,
            entries: [entry],
          },
        });
      });

      it(`${side}: an over-risked book may still move a stop closer that does not raise its loss`, () => {
        // with the far stop at 20 the trade already risks more than 30 on the 90 → 97 move; a move to 93 lowers it
        const deep = (near: number) => ({
          ...book(near),
          orders: [
            stopOrder(side, near, 0, { id: 'near' }),
            stopOrder(side, at(20), 0, { id: 'far' }),
            limitEntry(side, at(95), 1, { id: 'entry' }),
            limitEntry(side, at(65), 1, { id: 'deep' }),
          ],
        });
        expect(readEnforcedRiskBudget(deep(at(60)), side)?.committedLoss).toBeGreaterThan(30);
        expect(editStop(deep(at(60)), side, 'near', at(93), 'refuse')).toEqual({ kind: 'allow' });
      });
    }
  });

  describe("a stop-limit's trigger moved closer keeps its limit: it may close more there", () => {
    for (const { side, at } of sides) {
      // long 1 @ 100: a sized stop for 0.5 at 95, and a whole stop-limit triggered at 90 with its limit at 80; moved to
      // 97 it fires first and the whole position exits at 80, with no entry resting
      const book = (trigger: number) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 15 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(95), 0.5, { id: 'sized' }),
            stopOrder(side, at(trigger), 0, { id: 'whole', extra: { conditionalOrderPrice: at(80) } }),
          ],
        });
      const lossAt = (trigger: number) => readEnforcedRiskBudget(book(trigger), side)?.committedLoss as number;

      it(`${side}: refuses past the max loss, and snaps where the sized stop still fires first`, () => {
        expect(lossAt(90)).toBeLessThan(15);
        expect(lossAt(97)).toBeGreaterThan(15);
        // at the sized stop's own trigger either may fire first: the stop-limit first exits the whole position at 80
        // (review A B2, round 3)
        expect(lossAt(95)).toBeGreaterThan(15);
        expect(lossAt(94.99)).toBeLessThan(15);
        expect(editStop(book(90), side, 'whole', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(94.99),
          messageInfo: expect.any(Object),
          message: `Stop not moved: that price risks more than the max loss. The nearest stop within the max loss is ${at(94.99)}.`,
        });
        expect(editStop(book(90), side, 'whole', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        expect(editStop(book(90), side, 'whole', at(93), 'refuse')).toEqual({ kind: 'allow' });
      });
    }
  });

  describe('the whole-position walk lets sized stops alone flatten the trade wherever a bracket may replace the full stops', () => {
    for (const { side, at } of sides) {
      // long 1 @ 100: a sized stop for 2 at 97 and a full stop at 93; a buy for 1 at `bracketed` carries its stop at 80,
      // and a buy for 1 at 96 carries none
      const book = (bracketed: number) => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(97), 2, { id: 'sized' }),
            stopOrder(side, at(93), 0, { id: 'full' }),
            limitEntry(side, at(bracketed), 1, { id: 'bracketed', stopLoss: at(80) }),
            limitEntry(side, at(96), 1, { id: 'bare' }),
          ],
          farthestBrackets: record(side, at(80)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
      });
      const add = (size: number) => (side === LONG ? marketBuy(100, size) : marketSell(100, size));

      it(`${side}: the sized stops flatten the trade before the entry with none fills, whenever the bracketed one fills`, () => {
        // stricter than waiting for the bracketed fill (review A, round 3): a full stop may close the trade first and a
        // bracket replace the rest before the sized stops close it again, so the full stop at 93 is not relied on
        // TEAL-525: with the bracketed buy at 94 the venue's listed worlds are bounded (about 33), and the gate admits a
        // market add there: the budget reads what the gate decides, not the strict walk's stranded entry
        const listed = readEnforcedRiskBudget(book(94), side);
        expect(listed).toMatchObject({ entriesBeyondLastStop: 0, committedLoss: expect.closeTo(33.4, 0) });
        expect(listed?.warning).toBeUndefined();
        expect(decide(book(94), add(1))).toMatchObject({ kind: 'fits' });
        const beyond = readEnforcedRiskBudget(book(98), side);
        expect(beyond).toMatchObject({ entriesBeyondLastStop: 1, committedLoss: Infinity });
        expect(decide(book(98), add(0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        // PR #4291 reviews A and B: nor does a decision on that book call the trade unbounded. Stop edits there carry no
        // unbounded warning, and a resting opening is judged by its own walk, its refusal reading what the budget reads
        const fullTo = (price: number) => ({ orderId: 'full', fromPrice: at(93), toPrice: at(price), reduceOnly: true });
        expect(decideStopEdit(book(94), side, fullTo(92), 'refuse')).toEqual({ kind: 'allow' });
        expect(decideStopEdit(book(94), side, fullTo(94.5), 'refuse')).toEqual({ kind: 'allow' });
        const resting = { side: side === LONG ? OrderSide.Buy : OrderSide.Sell, legs: [{ price: at(99), nativeSize: 0.01, marketFilled: false }] };
        for (const candidate of [resting, { ...resting, attachedStop: at(98) }]) {
          const refused = decide(book(94), candidate);
          expect(refused).toMatchObject({ kind: 'refuse' });
          expect(refused.kind === 'refuse' && refused.warning).toBeFalsy();
          if (refused.kind === 'refuse' && refused.committedLoss !== undefined) {
            expect(refused.committedLoss).toBe(listed?.committedLoss);
          }
        }
        // outside the listing's scope (both buys' stops unread, at the record) the reading stays the strict walk's
        const unread = {
          ...book(94),
          bracketStopOf: () => undefined,
          orders: book(94).orders.map((order) => ({ ...order, stopLoss: undefined })),
        };
        expect(readEnforcedRiskBudget(unread, side)).toMatchObject({ entriesBeyondLastStop: 2, committedLoss: Infinity });
        expect(decide(unread, add(0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A: a full stop's flatten, then a bracket replacing the far stop, leaves the stopless buy unbounded`, () => {
        // long 1 @ 100, full stops at 95 and 70; a buy for 1 at 93 carries its stop at 80; a sized stop for 2 at 92; a
        // buy for 1 at 90 carries none. 95 closes the trade, 93 fills and its bracket replaces 70, 92 closes that lot
        // and the bracket goes with the position, then 90 fills with no stop
        const loose = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'F' }),
              stopOrder(side, at(70), 0, { id: 'G' }),
              limitEntry(side, at(93), 1, { id: 'B', stopLoss: at(80) }),
              stopOrder(side, at(92), 2, { id: 'S1' }),
              limitEntry(side, at(90), 1, { id: 'C' }),
            ],
            farthestBrackets: record(side, at(80)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'C' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(loose, side)).toMatchObject({ committedLoss: Infinity });
        expect(decide(loose, add(0.5))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A: at the bracketed fill's own price, the entry fills first and the sized stop then flattens`, () => {
        // long 0.5 @ 100, a sized stop for 2 at 98, full stops at 80 and 75; a buy for 1 at 98 carries its stop at 78, a
        // buy for 0.5 at 95 carries none
        const tie = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 0.5, 100, market)],
            orders: [
              stopOrder(side, at(98), 2, { id: 'sized' }),
              stopOrder(side, at(80), 0, { id: 'full' }),
              stopOrder(side, at(75), 0, { id: 'far' }),
              limitEntry(side, at(98), 1, { id: 'bracketed', stopLoss: at(78) }),
              limitEntry(side, at(95), 0.5, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(78)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(tie, side)).toMatchObject({ committedLoss: Infinity });
        expect(decide(tie, add(0.1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review B: a flatten, a bracketed fill, a sized flatten, then a stopless fill is beyond`, () => {
        // long 1 @ 100, whole stops at 95 and 70, a sized stop for 2 at 92; a buy for 1 at 94 carries its stop at 80, a
        // buy for 1 at 90 carries none. 95 closes the trade, 94 fills and its stop replaces 70, 92 closes that lot and
        // the stop goes with it, then 90 fills with nothing to close it
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'F' }),
              stopOrder(side, at(70), 0, { id: 'G' }),
              stopOrder(side, at(92), 2, { id: 'S' }),
              limitEntry(side, at(94), 1, { id: 'B', stopLoss: at(80) }),
              limitEntry(side, at(90), 1, { id: 'C' }),
            ],
            farthestBrackets: record(side, at(80)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'C' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(book, side)).toMatchObject({ entriesBeyondLastStop: 1, committedLoss: Infinity });
        expect(decide(book, add(0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });
    }
  });

  describe('refusals of a stop moved closer name a way out', () => {
    for (const { side, at } of sides) {
      const book = (orders: Order[], bufferBps?: number) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          ...(bufferBps === undefined ? {} : { bufferBps }),
          positions: [openPosition(side, 1, 100, market)],
          orders: [...orders, limitEntry(side, at(95), 1, { id: 'entry' })],
          farthestBrackets: record(side, at(90)),
        });

      it(`${side}: an invalid buffer, or a stop the walk cannot price, says to cancel the entries or close`, () => {
        const way = "Cancel this side's resting entries first, or move the stop past the market.";
        // short of the entry a stop moved closer is admitted whatever the data (rule B); across it, it is modelled
        expect(
          editStop(book([stopOrder(side, at(90), 0, { id: 'stop' })], -1), side, 'stop', at(93), 'refuse'),
        ).toEqual({ kind: 'allow' });
        expect(
          editStop(book([stopOrder(side, at(90), 0, { id: 'stop' })], -1), side, 'stop', at(96), 'refuse'),
        ).toEqual({
          kind: 'refuse',
          reason: 'invalidFeeOrBuffer',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The market's taker fee or the safety buffer is invalid. Check the safety buffer in Trading settings. ${way}`,
        });
        // a stop-limit left on the wrong side moved closer changes nothing and passes (TEAL-493); one being cancelled is
        // no stop the walk holds
        const wrong = stopOrder(side, at(90), 0, { id: 'stop', extra: { conditionalOrderPrice: at(99) } });
        expect(editStop(book([wrong]), side, 'stop', at(93), 'refuse')).toEqual({ kind: 'allow' });
        const cancelling = stopOrder(side, at(90), 0, { id: 'stop', status: OrderStatus.Canceling });
        expect(editStop(book([cancelling]), side, 'stop', at(93), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'stopNotFound',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. That stop is not a working stop loss on this trade, so its risk cannot be measured. ${way}`,
        });
      });

      it(`${side}: over-risked, a farther edit drops the closer hint while entries rest`, () => {
        const deep = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 5 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(90), 0, { id: 'stop' }),
            limitEntry(side, at(95), 1, { id: 'entry', stopLoss: at(85) }),
          ],
          farthestBrackets: record(side, at(85)),
        });
        // past the entry's stop at 85, the whole position exits farther
        expect(editStop(deep, side, 'stop', at(84), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'overRisked',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: 'Stop not moved farther. The trade already risks more than the max loss.',
        });
      });
    }
  });

  describe('a stop moved farther never leaves part of a fully stopped trade unstopped', () => {
    for (const { side } of sides) {
      // long 0.032 @ 60000 with only a sized stop for 0.033 at 59044.25; a buy for 0.006 at 58702.5 carries its stop at
      // 58234.75: past the buy, its bracket closes what the sized stop leaves, within the max loss (TEAL-512)
      const at = (x: number) => (side === LONG ? x : 120_000 - x);
      const book = (sized: number) =>
        enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 0.032, 60_000, market)],
          orders: [
            stopOrder(side, at(sized), 0.033, { id: 'sized' }),
            limitEntry(side, at(58_702.5), 0.006, { id: 'entry', stopLoss: at(58_234.75) }),
          ],
          farthestBrackets: record(side, at(58_234.75)),
        });
      const edit = (to: number) => ({
        orderId: 'sized',
        fromPrice: at(59_044.25),
        toPrice: at(to),
        fromNativeSize: 0.033,
        toNativeSize: 0.033,
        reduceOnly: true,
      });

      it(`${side}: the entry stays covered by its bracket when the sized stop moves past it`, () => {
        expect(Number.isFinite(readEnforcedRiskBudget(book(59_044.25), side)?.committedLoss)).toBe(true);
        const after = readEnforcedRiskBudget(book(58_220.25), side);
        expect(after?.stopState).toBe('sizedLadder');
        expect(after?.committedLoss).toBeGreaterThan(0);
        expect(after?.committedLoss).toBeLessThanOrEqual(100);
        expect(decideStopEdit(book(59_044.25), side, edit(58_800), 'refuse')).toEqual({ kind: 'allow' });
      });

      it(`${side}: TEAL-491: past a bracketed entry it passes, since that bracket closes what the entry opens`, () => {
        // The strict walk and every venue world agree: the buy's bracket closes its size (or, replacing the stops,
        // the whole trade) and the sized stop
        // closes the rest, within the max loss
        expect(decideStopEdit(book(59_044.25), side, edit(58_220.25), 'refuse')).toEqual({ kind: 'allow' });
        // TEAL-525: and the budget read right after it says so, rather than unbounded (about 62 of 100). It pinned the
        // listed 62.1465 (short 62.2905) until master's TEAL-512 walk read this book bounded itself (62.23, short
        // 62.38): within the max loss, the strict reading stands, at or above the venue's
        const after = readEnforcedRiskBudget(book(58_220.25), side);
        expect(after).toMatchObject({ entriesBeyondLastStop: 0, overBy: 0 });
        expect(after?.committedLoss).toBeGreaterThanOrEqual((side === LONG ? 62.1465 : 62.2905) - 1e-4);
        expect(after?.committedLoss).toBeLessThanOrEqual(100);
        expect(after?.warning).toBeUndefined();
      });
    }
  });

  describe("an entry with no stop of its own never relies on another entry's stop: that entry may be cancelled", () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100 stopped at 97, a sized stop for 0.5 at 94; a buy for 0.5 at 96 carries its stop at 85, a buy for
      // 0.5 at 93 has none: the 96 entry's stop closes the 93 lot only while the 96 entry rests
      const book = (full = at(97)) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, full, 0, { id: 'stop' }),
            stopOrder(side, at(94), 0.5, { id: 'sized' }),
            limitEntry(side, at(96), 0.5, { id: 'bracketed', stopLoss: at(85) }),
            limitEntry(side, at(93), 0.5, { id: 'bare' }),
          ],
          farthestBrackets: record(side, at(85)),
        });
      const bare = { orderId: 'bare', side: entrySide, price: at(93), nativeSize: 0.5 };

      it(`${side}: the walk and the gate read it beyond the last stop, naming it`, () => {
        expect(readEnforcedRiskBudget(book(), side)).toMatchObject({
          entriesBeyondLastStop: 1,
          committedLoss: Infinity,
        });
        expect(decide(book(), side === LONG ? marketBuy(100, 0.1) : marketSell(100, 0.1))).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [bare],
        });
        // with the stop beyond it, it is covered whatever is cancelled
        expect(readEnforcedRiskBudget(book(at(90)), side)?.entriesBeyondLastStop).toBe(0);
      });

      it(`${side}: another entry's stop at its own price does not cover it: that stop may fire first`, () => {
        // stopped at 80; a buy at 97 carries its stop at 95, which may replace the position's; a buy at `price` is
        // known to carry none
        const tie = (price: number) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(80), 0, { id: 'stop' }),
              limitEntry(side, at(97), 1, { id: 'bracketed', stopLoss: at(95) }),
              limitEntry(side, at(price), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(95)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        });
        expect(readEnforcedRiskBudget(tie(95), side)?.entriesBeyondLastStop).toBe(1);
        expect(readEnforcedRiskBudget(tie(95.01), side)?.entriesBeyondLastStop).toBe(0);
      });

      it(`${side}: a stop moved closer past it refuses, naming it`, () => {
        expect(editStop(book(at(90)), side, 'stop', at(97), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [bare],
        });
      });
    }
  });

  describe('an entry is already stranded only where the old stop leaves it beyond on its own', () => {
    for (const { side, at, entrySide } of sides) {
      const C = { orderId: 'C', side: entrySide, price: at(95), nativeSize: 1 };

      it(`${side}: review A B1: a deeper bracketed entry never sets aside the stopless one the edit strands`, () => {
        // long 1 @ 100, a sized stop for 2 at 88; a buy for 1 at 95 carries no stop, a buy for 1 at 90 carries its stop
        // at 80. Before, whatever is cancelled, the sized stop or the 90 buy's own stop closes every lot; at 95 the
        // sized stop closes the 1 held and the 95 buy then fills with no stop
        const book = (orders: Order[]) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 1, 100, market)],
            orders: [stopOrder(side, at(88), 2, { id: 'S' }), limitEntry(side, at(95), 1, { id: 'C' }), ...orders],
            farthestBrackets: record(side, at(80)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'C' ? null : undefined),
        });
        const edit = {
          orderId: 'S',
          fromPrice: at(88),
          toPrice: at(95),
          fromNativeSize: 2,
          toNativeSize: 2,
          reduceOnly: true,
        };
        const withB = book([limitEntry(side, at(90), 1, { id: 'B', stopLoss: at(80) })]);
        expect(decideStopEdit(book([]), side, edit, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [C],
        });
        expect(decideStopEdit(withB, side, edit, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [C],
        });
      });

      it(`${side}: review A B1: a later phase that strands part of two stopless entries sets aside neither`, () => {
        // long 0.5 @ 100 stopped at 97, a sized stop for 0.5 at 80; buys for 0.5 at 85 (e0) and 94 (e1) carry no stop.
        // Before, either one alone is closed by the sized stop; moved to 89 for 1.5, the sized stop closes e1's lot and
        // e0 then fills with no stop, which with e1 cancelled it did not
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 0.5, 100, market)],
            orders: [
              stopOrder(side, at(97), 0, { id: 'stop' }),
              stopOrder(side, at(80), 0.5, { id: 'sized' }),
              limitEntry(side, at(85), 0.5, { id: 'e0' }),
              limitEntry(side, at(94), 0.5, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at(97)),
          }),
          bracketStopOf: () => null,
        };
        expect(
          decideStopEdit(
            book,
            side,
            {
              orderId: 'sized',
              fromPrice: at(80),
              toPrice: at(89),
              fromNativeSize: 0.5,
              toNativeSize: 1.5,
              reduceOnly: true,
            },
            'refuse',
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });
    }
  });

  describe('TEAL-494: an entry left beyond only by its unread bracket still counts where that bracket exists', () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100, a whole stop at 94 and a sized stop for 2 at 80.25; a buy for 1 at 97.5 carries no stop, a buy
      // for 1 at 76.5 carries one nobody read (record 70.75). Read as absent, the 76.5 buy fills past every stop before
      // and after the edit, so it was set aside; carrying its stop, moving 94 → 99.5 lets the sized stop close the 97.5
      // buy at 80.25 instead
      const book = (orders: Order[] = [limitEntry(side, at(76.5), 1, { id: 'U' })]) => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(94), 0, { id: 'stop' }),
            stopOrder(side, at(80.25), 2, { id: 'sized' }),
            limitEntry(side, at(97.5), 1, { id: 'B' }),
            ...orders,
          ],
          farthestBrackets: record(side, at(70.75)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'B' ? null : undefined),
      });
      const venue = (stop: number, unreadStop?: number) => {
        const isLong = side === LONG;
        const exit = (price: number) => at(price) * (isLong ? 0.9995 : 1.0005);
        return walkVenue({
          isLong,
          fee: 0.0005,
          buffer: 0.0005,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [
            { price: at(stop), size: 'whole', exit: exit(stop) },
            { price: at(80.25), size: 2, exit: exit(80.25) },
          ],
          entries: [
            { id: 'B', price: at(97.5), size: 1 },
            { id: 'U', price: at(76.5), size: 1, ...(unreadStop === undefined ? {} : { bracket: at(unreadStop) }) },
          ],
          mode: 'perOrder',
        }).loss;
      };
      const unread = { orderId: 'U', side: entrySide, price: at(76.5), nativeSize: 1 };

      it(`${side}: a stop moved closer that takes that world past the max loss refuses, naming it`, () => {
        expect(venue(94)).toBe(Infinity);
        expect(venue(99.5)).toBe(Infinity);
        expect(venue(94, 70.75)).toBeCloseTo(side === LONG ? 15.6 : 15.7, 1);
        expect(venue(99.5, 70.75)).toBeCloseTo(side === LONG ? 23.84 : 23.96, 1);
        expect(editStop(book(), side, 'stop', at(99.5), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(97.49),
          unknownBracketEntries: [unread],
        });
        expect(editStop(book(), side, 'stop', at(99.5), 'snap')).toMatchObject({ kind: 'snap', price: at(97.49) });
        expect(venue(97.49, 70.75)).toBeLessThan(20);
      });

      it(`${side}: cancelling it, or a closer stop crossing no entry, still passes`, () => {
        expect(editStop(book([]), side, 'stop', at(99.5), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(), side, 'stop', at(97), 'refuse')).toMatchObject({ kind: 'allow' });
      });

      it(`${side}: a reserved entry whose bracket nobody read counts the same way`, () => {
        const reserved = {
          ...book([]),
          extraEntries: [
            {
              side: entrySide,
              price: at(76.5),
              nativeSize: 1,
              marketFilled: false,
              stop: null,
              bracketUnread: true as const,
            },
          ],
        };
        expect(editStop(reserved, side, 'stop', at(99.5), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(97.49),
          unknownBracketEntries: [{ side: entrySide, price: at(76.5), nativeSize: 1 }],
        });
      });

      it(`${side}: with the record short of its fill it can carry no bracket, and stays set aside`, () => {
        expect(
          editStop({ ...book(), farthestBrackets: record(side, at(77)) }, side, 'stop', at(99.5), 'refuse'),
        ).toMatchObject({ kind: 'allow' });
      });
    }
  });

  describe('a sized stop that closes the position to within float noise flattens the trade', () => {
    for (const { side } of sides) {
      it(`${side}: review B: 0.001 held and a 0.017 opening against a sized stop for 0.018 strand the stopless buy`, () => {
        // long 0.001 @ 60,000, a whole stop at 59,000, a sized stop for 0.018 at 59,800 and a buy for 0.01 at 59,500 known
        // to carry no stop; a market buy of 0.017 attaches its stop at 59,000, which may replace the whole stop. The
        // sized stop then closes the 0.018 held (3.5e-18 left in floats) and the buy fills with nothing to close it
        const at = (x: number) => (side === LONG ? x : 120_000 - x);
        expect(0.001 + 0.017 - 0.018).toBeGreaterThan(0);
        const book = {
          ...enforcedRiskBook({
            positions: [openPosition(side, 0.001, 60_000)],
            orders: [
              stopOrder(side, at(59_000), 0, { id: 'full' }),
              stopOrder(side, at(59_800), 0.018, { id: 'sized' }),
              limitEntry(side, at(59_500), 0.01, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(59_000)),
          }),
          bracketStopOf: () => null,
        };
        const add = {
          ...(side === LONG ? marketBuy(60_000, 0.017) : marketSell(60_000, 0.017)),
          attachedStop: at(59_000),
        };
        expect(decide(book, add)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });
      it(`${side}: a sized stop that leaves only float noise flattens the trade, so a later bracketed entry is covered`, () => {
        // long 0.001 @ 60,000, no whole stop; a buy for 0.017 at 59,900 and a buy for 0.01 at 59,500 each carry their stop
        // at 59,000, and a sized stop for 0.018 at 59,800 closes 0.001 + 0.017 (3.5e-18 left in floats). Flat there, the
        // 59,500 buy opens a new trade its own stop closes; read as still open, nothing closed it
        const at = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = enforcedRiskBook({
          positions: [openPosition(side, 0.001, 60_000)],
          orders: [
            limitEntry(side, at(59_900), 0.017, { id: 'first', stopLoss: at(59_000) }),
            stopOrder(side, at(59_800), 0.018, { id: 'sized' }),
            limitEntry(side, at(59_500), 0.01, { id: 'later', stopLoss: at(59_000) }),
          ],
          farthestBrackets: record(side, at(59_000)),
        });
        const budget = readEnforcedRiskBudget(book, side);
        expect(budget?.entriesBeyondLastStop).toBe(0);
        expect(Number.isFinite(budget?.committedLoss)).toBe(true);
      });
    }
  });

  describe('a stop and an entry at the same price are walked in both orders, keeping the worse', () => {
    for (const { side, at } of sides) {
      const add = (size: number) => (side === LONG ? marketBuy(100, size) : marketSell(100, size));

      it(`${side}: review A B2: the entry may fill first, and a far-limit stop-limit at its price then closes both`, () => {
        // long 1 @ 100, a whole stop-limit triggered at 96 with its limit at 88, a whole stop at 92, a buy for 1 at 96
        // with no stop: stop first, 1 exits at 88 and 1 at 92; entry first, both exit at 88
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(96), 0, { id: 'stopLimit', extra: { conditionalOrderPrice: at(88) } }),
              stopOrder(side, at(92), 0, { id: 'stop' }),
              limitEntry(side, at(96), 1, { id: 'bare' }),
            ],
          }),
          bracketStopOf: () => null,
        };
        // 12 + 8 at the limit, the entry's fee and both exits' fees
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(20 + 0.0005 * (at(96) + 2 * at(88)), 6);
        expect(decide(book, add(0.1))).toMatchObject({ kind: 'refuse' });
        // the tie still covers nothing: the stop may fire first, so the buy is beyond the stop-limit at its price
        expect(readEnforcedRiskBudget(book, side)?.entriesBeyondLastStop).toBe(0);
      });

      it(`${side}: review B N4: three stops at one trigger read their worst order, whatever the book order`, () => {
        // long 3 @ 100 at 95: a sized market stop for 1, a sized stop-limit for 1 with its limit at 90 and a whole
        // stop-limit with its limit at 85. Worst exit first is the worst of every order: the whole one closes all 3 at 85
        const stops = [
          stopOrder(side, at(95), 1, { id: 'market' }),
          stopOrder(side, at(95), 1, { id: 'limit90', extra: { conditionalOrderPrice: at(90) } }),
          stopOrder(side, at(95), 0, { id: 'whole85', extra: { conditionalOrderPrice: at(85) } }),
        ];
        const orders = (order: number[]) => order.map((k) => stops[k]);
        for (const order of [
          [0, 1, 2],
          [0, 2, 1],
          [1, 0, 2],
          [1, 2, 0],
          [2, 0, 1],
          [2, 1, 0],
        ]) {
          const book = enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 3, 100, market)],
            orders: orders(order),
          });
          expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(45 + 0.0005 * 3 * at(85), 6);
        }
      });

      it(`${side}: review A B2: two stops at one trigger fire worst exit first, in any book order`, () => {
        // long 2 @ 100, max loss 25: a stop-limit for the whole position at 95 with its limit at 85, beside a sized
        // market stop for 1 or a whole market stop at 95. Either may fire first; the stop-limit first closes both at 85
        const stopLimit = stopOrder(side, at(95), 0, { id: 'stopLimit', extra: { conditionalOrderPrice: at(85) } });
        const book = (orders: Order[]) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 25 },
            positions: [openPosition(side, 2, 100, market)],
            orders,
          });
        const worst = 30 + 0.0005 * 2 * at(85);
        for (const other of [
          stopOrder(side, at(95), 1, { id: 'sized' }),
          stopOrder(side, at(95), 0, { id: 'whole' }),
        ]) {
          for (const orders of [
            [other, stopLimit],
            [stopLimit, other],
          ]) {
            expect(readEnforcedRiskBudget(book(orders), side)?.committedLoss).toBeCloseTo(worst, 6);
            expect(decide(book(orders), add(0.1))).toMatchObject({ kind: 'refuse' });
          }
        }
      });
    }
  });

  describe('a stop-limit whose limit is on the wrong side of its trigger protects nothing', () => {
    for (const { side, at } of sides) {
      const book = (orders: Order[]) =>
        enforcedRiskBook({ market, referencePrice: 100, positions: [openPosition(side, 1, 100, market)], orders });
      const stopLimit = (trigger: number, limit: number, size = 0) =>
        stopOrder(side, at(trigger), size, { id: 'stop', extra: { conditionalOrderPrice: at(limit) } });

      it(`${side}: as the whole-position stop it leaves the trade unstopped, in the walk and at the gate`, () => {
        // a sell limit at 96 once price falls through 95 rests above the market: it never fills as protection
        const wrong = book([stopLimit(95, 96)]);
        expect(readEnforcedRiskBudget(wrong, side)).toMatchObject({ stopState: 'none', committedLoss: Infinity });
        expect(decide(wrong, side === LONG ? marketBuy(100, 0.1) : marketSell(100, 0.1))).toMatchObject({
          kind: 'refuse',
          reason: 'noStop',
        });
      });

      it(`${side}: as a sized stop ahead of the full stop it is priced as if it were not there`, () => {
        const full = stopOrder(side, at(90), 0, { id: 'full' });
        const wrong = book([stopLimit(95, 96, 1), full]);
        const without = book([full]);
        expect(readEnforcedRiskBudget(wrong, side)?.committedLoss).toBeCloseTo(
          readEnforcedRiskBudget(without, side)?.committedLoss as number,
          9,
        );
        const add = side === LONG ? marketBuy(100, 10) : marketSell(100, 10);
        expect(decide(wrong, add)).toEqual(decide(without, add));
      });

      it(`${side}: a limit on the right side still protects, at its limit where that is worse`, () => {
        // limit 94: exits there; limit at the trigger: exits no better than a market stop there
        expect(readEnforcedRiskBudget(book([stopLimit(95, 94)]), side)?.committedLoss).toBeCloseTo(
          6 + 0.0005 * at(94),
          6,
        );
        const exit = at(95) * (side === LONG ? 1 - 0.0005 : 1 + 0.0005);
        expect(readEnforcedRiskBudget(book([stopLimit(95, 95)]), side)?.committedLoss).toBeCloseTo(
          Math.abs(100 - exit) + 0.0005 * exit,
          6,
        );
      });

      it(`${side}: an edit leaving it on the wrong side cannot be priced, so farther refuses`, () => {
        expect(editStop(book([stopLimit(95, 96)]), side, 'stop', at(94.5), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'stopNotFound',
        });
        // a right-side stop-limit moved farther past its own limit cannot be priced either
        expect(editStop(book([stopLimit(95, 94)]), side, 'stop', at(93), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'stopNotFound',
        });
      });

      it(`${side}: TEAL-493: moved closer across its limit, it is judged against the trade's loss without it`, () => {
        // long 0.049 @ 60,000, max loss 50: a stop-limit for 0.058 at 58,206 limited at 58,211 protects nothing, a whole
        // stop at 57,194 and a stopless buy for 0.03 at 59,276.5. Moved to 58,574 it exits at 58,211 and the venue's
        // worst falls from 205.84 to 145.00; judged against the max loss alone, it was refused
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const crossed = (trigger: number) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 50 },
            positions: [openPosition(side, 0.049, 60_000, market)],
            orders: [
              stopOrder(side, at60(trigger), 0.058, {
                id: 'stop',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(58_211) },
              }),
              stopOrder(side, at60(57_194), 0, { id: 'far' }),
              limitEntry(side, at60(59_276.5), 0.03, { id: 'entry' }),
            ],
            farthestBrackets: record(side, at60(57_194)),
          }),
          bracketStopOf: () => null,
        });
        const before = readEnforcedRiskBudget(crossed(58_206), side);
        // a wrong-side stop-limit still protects nothing: the trade reads as it does without it
        expect(before?.slices).toEqual([expect.objectContaining({ orderId: 'far' })]);
        expect(before?.committedLoss).toBeGreaterThan(50);
        expect(readEnforcedRiskBudget(crossed(58_574), side)?.committedLoss).toBeLessThan(
          before?.committedLoss as number,
        );
        expect(editStop(crossed(58_206), side, 'stop', at60(58_574), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(crossed(58_206), side, 'stop', at60(58_574), 'snap')).toEqual({ kind: 'allow' });
        // still wrong-side after a closer move, it protects nothing before or after: the edit changes no risk and
        // passes, in both modes, though the trade stays past its max loss
        expect(editStop(crossed(58_206), side, 'stop', at60(58_208), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(crossed(58_206), side, 'stop', at60(58_208), 'snap')).toEqual({ kind: 'allow' });
        // made whole where it stands, or moved closer and made whole, it is still wrong-side and still changes nothing
        for (const toPrice of [58_206, 58_209]) {
          const larger = {
            orderId: 'stop',
            fromPrice: at60(58_206),
            toPrice: at60(toPrice),
            fromNativeSize: 0.058,
            toNativeSize: 'whole' as const,
            reduceOnly: true,
          };
          expect(decideStopEdit(crossed(58_206), side, larger, 'refuse')).toEqual({ kind: 'allow' });
        }
      });

      it(`${side}: TEAL-493: as the only stop, sized, moved across its limit it stops part of an unstopped trade`, () => {
        // long 1 @ 100, max loss 20: a stop-limit for 0.5 at 92 limited at 93 leaves the trade unstopped; at 97 it
        // closes 0.5 at 93 and the rest stays unstopped, as before
        const sized = (trigger: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(trigger), 0.5, {
                id: 'stop',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at(93) },
              }),
            ],
          });
        expect(readEnforcedRiskBudget(sized(92), side)).toMatchObject({ stopState: 'none', committedLoss: Infinity });
        expect(readEnforcedRiskBudget(sized(97), side)).toMatchObject({
          stopState: 'partially',
          slices: [expect.objectContaining({ orderId: 'stop', closedSize: 0.5 })],
        });
        expect(editStop(sized(92), side, 'stop', at(97), 'refuse')).toMatchObject({ kind: 'allow' });
      });

      it(`${side}: TEAL-493 review B B1: made smaller across its limit, it still gets no floor from the trade without it`, () => {
        // long 0.019 @ 60,000, max loss 20: a whole stop-limit at 58,263 limited at 58,267, a position-scoped whole stop
        // at 57,370 and stopless buys for 0.01 at 59,271.5 and 0.026 at 58,479.5. Made 0.019 at 59,019 it flattens the
        // trade before the buy at 58,479.5 fills, the far stop goes with the position and that buy has nothing to close
        // it; the smaller branch walks no stranding views, so it keeps the max loss alone as its bound. The refusal
        // names that buy, whose cancel lets the edit through (TEAL-1089)
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 0.019, 60_000, market)],
            orders: [
              stopOrder(side, at60(58_263), 0, {
                id: 'near',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(58_267) },
              }),
              stopOrder(side, at60(57_370), 0, { id: 'far', extra: { stopScope: OrderStopScope.Position } }),
              limitEntry(side, at60(59_271.5), 0.01, { id: 'e2' }),
              limitEntry(side, at60(58_479.5), 0.026, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at60(57_370)),
          }),
          bracketStopOf: () => null,
        };
        expect(
          decideStopEdit(
            book,
            side,
            {
              orderId: 'near',
              fromPrice: at60(58_263),
              toPrice: at60(59_019),
              fromNativeSize: 'whole',
              toNativeSize: 0.019,
              reduceOnly: true,
            },
            'refuse',
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop', unknownBracketEntries: [{ orderId: 'e1' }] });
      });

      it(`${side}: TEAL-493: moved across its limit beside an entry it already left beyond, it stays refused where the listing cannot prove it safe`, () => {
        // The stop-edit property's run 70 (seed 2,100,001): long 0.016 @ 60,000, max loss 20, a whole stop at 59,777
        // limited at 59,794 and a stop for 0.006 at 59,863 limited at 59,864 (both protect nothing), a whole stop at
        // 57,715, a buy for 0.002 at 59,777 stopped at 58,464.75 and a stopless buy for 0.028 at 56,757.5 past every
        // stop. Either stop-limit moved across its limit closes part of the trade sooner, and no world is worse. The
        // strict count reads 41.78 before and after with the stopless buy set aside, past the venue floor's 40.28 before,
        // and the venue's listing cannot prove the edit safe: the stopless buy may fill in part
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 0.016, 60_000, market)],
            orders: [
              stopOrder(side, at60(59_777), 0, { id: 'full', extra: { conditionalOrderPrice: at60(59_794) } }),
              stopOrder(side, at60(57_715), 0, { id: 'far' }),
              stopOrder(side, at60(59_863), 0.006, {
                id: 'wrong',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(59_864) },
              }),
              limitEntry(side, at60(59_777), 0.002, { id: 'e2', stopLoss: at60(58_464.75) }),
              limitEntry(side, at60(56_757.5), 0.028, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at60(58_464.75)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? null : undefined),
        };
        const edits = [
          {
            orderId: 'wrong',
            fromPrice: at60(59_863),
            toPrice: at60(59_874),
            fromNativeSize: 0.006,
            toNativeSize: 0.006,
          },
          {
            orderId: 'full',
            fromPrice: at60(59_777),
            toPrice: at60(59_990),
            fromNativeSize: 'whole' as const,
            toNativeSize: 'whole' as const,
          },
        ];
        for (const edit of edits) {
          const asked = { ...edit, reduceOnly: true };
          expect(decideStopEdit(book, side, asked, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
          expect(decideStopEdit(book, side, asked, 'snap').kind).not.toBe('allow');
        }
      });

      it(`${side}: TEAL-493: a sized stop-limit moved across its limit may not leave the trade unbounded`, () => {
        // Every size is one lot, so nothing fills in part. Before, once `e2` fills, its whole bracket closes `e` too.
        // After, the two sized stops flatten the trade first, that bracket goes with it, and `e` fills with nothing to
        // close it
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const lot = 0.001;
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 2 },
            positions: [openPosition(side, lot, 60_000, market)],
            orders: [
              stopOrder(side, at60(59_200), lot, { id: 's1', reduceOnly: true }),
              stopOrder(side, at60(59_100), lot, {
                id: 'edited',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(59_250) },
              }),
              limitEntry(side, at60(59_500), lot, { id: 'e2', stopLoss: at60(57_000) }),
              limitEntry(side, at60(58_000), lot, { id: 'e' }),
            ],
            farthestBrackets: record(side, at60(57_000)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e' ? null : undefined),
        };
        const edit = {
          orderId: 'edited',
          fromPrice: at60(59_100),
          toPrice: at60(59_400),
          fromNativeSize: lot,
          toNativeSize: lot,
          reduceOnly: true,
        };
        expect(decideStopEdit(book, side, edit, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        expect(decideStopEdit(book, side, edit, 'snap').kind).not.toBe('allow');
      });

      it(`${side}: TEAL-493: a stop-limit moved farther is never offered a price past its kept limit`, () => {
        // The stop-edit property's run 1,158 (seed 77,005,001), on master too: long 0.005 @ 60,000, max loss 20, a stop
        // for 0.002 at 59,122, a stop for 0.012 at 58,485.25, a stop-limit for 0.015 at 59,990.25 limited at 57,216.25
        // and a stopless buy for 0.009 at 59,145.5. Moved to 58,485.25 it risks more than the max loss; the max-loss
        // search found 55,947.26, past the limit, where the stop protects nothing (dropping its far limit lowers the
        // loss) and the gate refuses it
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 0.005, 60_000, market)],
            orders: [
              stopOrder(side, at60(59_122), 0.002, { id: 'full' }),
              stopOrder(side, at60(58_485.25), 0.012, { id: 'sized' }),
              stopOrder(side, at60(59_990.25), 0.015, {
                id: 'sized2',
                extra: { conditionalOrderPrice: at60(57_216.25) },
              }),
              limitEntry(side, at60(59_145.5), 0.009, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at60(59_122)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? null : undefined),
        };
        const edit = {
          orderId: 'sized2',
          fromPrice: at60(59_990.25),
          toPrice: at60(58_485.25),
          fromNativeSize: 0.015,
          toNativeSize: 0.015,
          reduceOnly: true,
        };
        const pastLimit = (price: number) => (side === LONG ? price < 57_216.25 : price > at60(57_216.25));
        const refused = decideStopEdit(book, side, edit, 'refuse');
        expect(refused).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        const offered = refused.kind === 'refuse' ? refused.maxLossPrice : null;
        if (offered !== null) {
          expect(pastLimit(offered)).toBe(false);
          expect(decideStopEdit(book, side, { ...edit, toPrice: offered }, 'refuse')).toEqual({ kind: 'allow' });
        }
        const snapped = decideStopEdit(book, side, edit, 'snap');
        if (snapped.kind === 'snap') {
          expect(pastLimit(snapped.price)).toBe(false);
          expect(decideStopEdit(book, side, { ...edit, toPrice: snapped.price }, 'refuse')).toEqual({ kind: 'allow' });
        }
      });
    }
  });

  describe('a stop moved closer never counts an entry the whole-position walk reads beyond as stranded already (round 3b)', () => {
    for (const isLong of [true, false]) {
      const side = isLong ? LONG : SHORT;
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      // the stop-edit property's book, on round prices: a short mirrors the long around 60,000
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const stopless = { orderId: 'stopless', side: entrySide, price: at(59_050), nativeSize: 0.01 };
      const book = (orders: Order[] = []) => ({
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 0.02, 60_000, market)],
          orders: [
            stopOrder(side, at(59_100), 0, { id: 'full' }),
            stopOrder(side, at(58_300), 0, { id: 'far' }),
            stopOrder(side, at(59_200), 0.02, { id: 'sized' }),
            limitEntry(side, at(59_300), 0.02, { id: 'bracketed', stopLoss: at(58_400) }),
            ...orders,
          ],
          farthestBrackets: record(side, at(58_400)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'stopless' ? null : undefined),
      });
      const withStopless = () => book([limitEntry(side, at(59_050), 0.01, { id: 'stopless' })]);
      const closer = {
        orderId: 'full',
        fromPrice: at(59_100),
        toPrice: at(59_800),
        fromNativeSize: 'whole' as const,
        toNativeSize: 'whole' as const,
        reduceOnly: true,
      };

      it(`${side}: venue stops stand after a flat and brackets go with the position, so moving the full stop closer strands the stopless entry`, () => {
        // At 59,100 the venue stays bounded: the bracketed buy fills first and its stop at 58,400 replaces the whole
        // stops, the sized stop closes part, and the stopless buy fills into a trade that bracket still closes. At
        // 59,800 the full stop closes the trade first; the bracketed buy fills and its stop replaces the whole stops
        // (the far one included), the sized stop closes it, its bracket goes with the flat position, and the stopless
        // buy fills with nothing to close it. The whole-position walk reads that buy as beyond at 59,100, so it was
        // counted as stranded already and the edit passed; every listed world covers it there.
        expect(readEnforcedRiskBudget(withStopless(), side)?.entriesBeyondLastStop).toBe(0);
        // round 5: short of the bracketed buy at 59,300 the stop crosses no entry, so it passes there
        const refusal = {
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The resting entry ${entrySide} 0.01 at ${at(59_050)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is ${at(59_299.99)}.`,
          unknownBracketEntries: [stopless],
        };
        expect(decideStopEdit(withStopless(), side, closer, 'refuse')).toEqual(refusal);
        expect(decideStopEdit(withStopless(), side, closer, 'snap')).toEqual({
          kind: 'snap',
          price: at(59_299.99),
        });
        // the advice clears it: with the stopless buy cancelled the edit goes through
        expect(decideStopEdit(book(), side, closer, 'refuse')).toEqual({ kind: 'allow' });
      });
    }
  });

  describe('CodeRabbit review of round 3', () => {
    // zero fees and buffer, as the review's books state them
    const free = { ...market, takerFee: 0 };
    for (const { side, at, entrySide } of sides) {
      const add = (size: number) => (side === LONG ? marketBuy(100, size) : marketSell(100, size));

      it(`${side}: r4869130293: flat with no stop, an unread entry beside a stopped one reads unbounded, not covered`, () => {
        // a buy at 95 stopped at 85 and a buy at 93 whose bracket cannot be read (record 85): with the stopped buy
        // and the candidate cancelled, the unread one may fill with no stop at all
        const book = enforcedRiskBook({
          market: free,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 40 },
          orders: [
            limitEntry(side, at(95), 1, { id: 'stopped', stopLoss: at(85) }),
            limitEntry(side, at(93), 1, { id: 'unread' }),
          ],
          farthestBrackets: record(side, at(85)),
        });
        const unread = { orderId: 'unread', side: entrySide, price: at(93), nativeSize: 1 };
        expect(readEnforcedRiskBudget(book, side)).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1 });
        const candidate = { ...limitBuy(at(97), 1, { attachedStop: at(85) }), side: entrySide };
        expect(decide(book, candidate)).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [unread],
        });
        // A plan does not establish protection on an existing unread entry (TEAL-540).
        const planned = { ...book, plannedStops: record(side, at(85)) };
        expect(decide(planned, candidate)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: r4869130308: an entry whose stop an amend may have removed is walked as having none`, () => {
        // long 1 @ 100, sized stops for 2 at 97 and 0.5 at 94, a buy for 0.5 at 96 stopped at 85 and a buy for 0.5 at
        // 93 whose stop at 85 an amend may have removed: with the first cancelled, the second fills after both sized
        // stops with nothing to close it
        const orders = [
          stopOrder(side, at(97), 2, { id: 'sized97' }),
          stopOrder(side, at(94), 0.5, { id: 'sized94' }),
          limitEntry(side, at(96), 0.5, { id: 'stopped', stopLoss: at(85) }),
          limitEntry(side, at(93), 0.5, { id: 'removing' }),
        ];
        const book = (removing: boolean) => ({
          ...enforcedRiskBook({
            market: free,
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 50 },
            positions: [openPosition(side, 1, 100, free)],
            orders,
            farthestBrackets: record(side, at(85)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'removing' ? (removing ? null : at(85)) : undefined),
          knownStopsOf: (order: Order) => (order.id === 'removing' ? [at(85)] : []),
        });
        expect(decide(book(true), add(0.1))).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
        });
        // A partial stopped fill can flatten at 94 before the bare walk, so this uses the general beyond-stop refusal.
        // with its stop still in place it carries one of its own
        expect(decide(book(false), add(0.1))).toMatchObject({ kind: 'fits' });
      });

      it(`${side}: r4869130321: the order at each tie is chosen on its own, so a mix of the two is priced`, () => {
        // long 1 @ 100, a whole stop-limit at 96 with its limit at 80, whole stops at 89 and 70, stopless buys for 1
        // at 96 and 90, max loss 50. Moving 89 to 90: entry first at 96 (two lots exit at 80) and stop first at 90 (the
        // buy there fills after the stop and exits at 70) loses 56, where either order everywhere loses 46 or 36
        const book = (near: number, orders: Order[] = [limitEntry(side, at(96), 1, { id: 'a' })]) => ({
          ...enforcedRiskBook({
            market: free,
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 50 },
            positions: [openPosition(side, 1, 100, free)],
            orders: [
              stopOrder(side, at(96), 0, { id: 'stopLimit', extra: { conditionalOrderPrice: at(80) } }),
              stopOrder(side, near, 0, { id: 'near' }),
              stopOrder(side, at(70), 0, { id: 'far' }),
              ...orders,
              limitEntry(side, at(90), 1, { id: 'b' }),
            ],
          }),
          bracketStopOf: () => null,
        });
        expect(readEnforcedRiskBudget(book(at(89)), side)?.committedLoss).toBeCloseTo(37, 9);
        expect(readEnforcedRiskBudget(book(at(90)), side)?.committedLoss).toBeCloseTo(56, 9);
        const edit = { orderId: 'near', fromPrice: at(89), toPrice: at(90) };
        expect(decideStopEdit(book(at(89)), side, edit, 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(89.99),
          messageInfo: expect.any(Object),
          message: `Stop not moved: that price risks more than the max loss. The resting entry ${entrySide} 1 at ${at(96)} would fill after this stop closes the trade, and only a farther stop closes it. Cancel it first. The nearest stop within the max loss is ${at(89.99)}.`,
          unknownBracketEntries: [{ orderId: 'a', side: entrySide, price: at(96), nativeSize: 1 }],
        });
        expect(decideStopEdit(book(at(89)), side, edit, 'snap')).toEqual({ kind: 'snap', price: at(89.99) });
        expect(decideStopEdit(book(at(89)), side, { ...edit, toPrice: at(89.99) }, 'refuse')).toEqual({
          kind: 'allow',
        });
        expect(decideStopEdit(book(at(89), []), side, edit, 'refuse')).toEqual({ kind: 'allow' });
      });

      it(`${side}: r4869130326: a buy row with nothing left to fill is no entry for a closer stop`, () => {
        // positions still loading: with no entry on the side a closer market stop passes whatever the data
        const book = (orders: Order[]) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            positionsLoaded: false,
            orders: [stopOrder(side, at(90), 0, { id: 'stop' }), ...orders],
          });
        const done = limitEntry(side, at(95), 1, { id: 'done', remaining: 0 });
        expect(editStop(book([]), side, 'stop', at(95), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book([done]), side, 'stop', at(95), 'refuse')).toEqual({ kind: 'allow' });
        // one with size left still asks for the data
        expect(editStop(book([limitEntry(side, at(95), 1)]), side, 'stop', at(95), 'refuse')).toMatchObject({
          reason: 'unknownSize',
        });
      });
    }
  });

  describe('round 4: reviews A and B', () => {
    const free = { ...market, takerFee: 0 };
    for (const { side, at, entrySide } of sides) {
      const add = (size: number, extra = {}) =>
        side === LONG ? marketBuy(100, size, extra) : marketSell(100, size, extra);
      // review B's books sit around 60,000: a short mirrors the long around it
      const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
      const add60 = (size: number) => (side === LONG ? marketBuy(60_000, size) : marketSell(60_000, size));
      const book60 = (
        maxLoss: number,
        held: number,
        stops: readonly (readonly [id: string, price: number, size: number, limit?: number])[],
        entries: readonly (readonly [id: string, price: number, size: number, stop: number | null])[],
        farthest?: number,
      ) => ({
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: maxLoss },
          positions: [openPosition(side, held, 60_000, market)],
          orders: [
            ...stops.map(([id, price, size, limit]) =>
              stopOrder(side, at60(price), size, {
                id,
                ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: at60(limit) } }),
              }),
            ),
            ...entries.map(([id, price, size, stop]) =>
              limitEntry(side, at60(price), size, { id, ...(stop === null ? {} : { stopLoss: at60(stop) }) }),
            ),
          ],
          ...(farthest === undefined ? {} : { farthestBrackets: record(side, at60(farthest)) }),
        }),
        bracketStopOf: (order: Order) =>
          entries.some(([id, , , stop]) => id === order.id && stop === null) ? null : undefined,
      });

      it(`${side}: review A B1: flat, a market opening's own stop never covers an unread entry beside it`, () => {
        // flat with no planned stop: a buy at 95 whose bracket cannot be read (record 85) and a market buy for 1 stopped
        // at 85. The opening's stop may close only its own lot, and the buy at 95 may carry none
        const book = enforcedRiskBook({
          market: free,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 40 },
          orders: [limitEntry(side, at(95), 1, { id: 'unread' })],
          farthestBrackets: record(side, at(85)),
        });
        const unread = { orderId: 'unread', side: entrySide, price: at(95), nativeSize: 1 };
        const refused = { kind: 'refuse', reason: 'beyondLastStop', unknownBracketEntries: [unread] };
        expect(decide(book, add(1, { attachedStop: at(85) }))).toMatchObject(refused);
        // the same order resting refuses as well (r4869130293)
        const resting = { ...limitBuy(at(97), 1, { attachedStop: at(85) }), side: entrySide };
        expect(decide(book, resting)).toMatchObject(refused);
        // A plan does not establish protection on an existing unread entry (TEAL-540).
        const planned = { ...book, plannedStops: record(side, at(85)) };
        expect(decide(planned, add(1, { attachedStop: at(85) }))).toMatchObject(refused);
        expect(decide(planned, resting)).toMatchObject(refused);
      });

      describe(`${side}: a stop, an entry and another stop at one trigger may go in that order`, () => {
        // review A B2: long 1 @ 100, a whole stop at 95, a sized stop-limit for 0.9 at 95 with its limit at 94, a whole
        // stop at 70, a buy for 0.1 at 95 stopped at 60 and a stopless buy for 1 at 80. At 95 the whole stop closes the
        // trade, the buy fills and its bracket replaces the stop at 70, the stop-limit closes that 0.1 and the bracket goes
        // with the position: the buy at 80 then fills with no stop
        const book = (sizedAt: number) => ({
          ...enforcedRiskBook({
            market: free,
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 1, 100, free)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'near' }),
              stopOrder(side, sizedAt, 0.9, { id: 'sizedLimit', extra: { conditionalOrderPrice: at(94) } }),
              stopOrder(side, at(70), 0, { id: 'far' }),
              limitEntry(side, at(95), 0.1, { id: 'bracketed', stopLoss: at(60) }),
              limitEntry(side, at(80), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(60)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        });
        const bare = { orderId: 'bare', side: entrySide, price: at(80), nativeSize: 1 };

        it('review A B2: the book reads the stopless buy beyond, and an opening refuses', () => {
          expect(readEnforcedRiskBudget(book(at(95)), side)).toMatchObject({
            committedLoss: Infinity,
            entriesBeyondLastStop: 1,
          });
          expect(decide(book(at(95)), add(0.1))).toMatchObject({
            kind: 'refuse',
            reason: 'beyondLastStop',
          });
          // a tick nearer the stop-limit fires first and closes 0.9 of the trade: bounded (every lot priced at 60, the
          // whole-position reading)
          expect(readEnforcedRiskBudget(book(at(96)), side)?.committedLoss).toBeCloseTo(63.5, 9);
        });

        it('review A B2: moving the stop-limit farther onto that trigger refuses in either mode, naming the stopless buy', () => {
          const edit = {
            orderId: 'sizedLimit',
            fromPrice: at(96),
            toPrice: at(95),
            fromNativeSize: 0.9,
            toNativeSize: 0.9,
            reduceOnly: true,
          };
          for (const mode of ['refuse', 'snap'] as const) {
            expect(decideStopEdit(book(at(96)), side, edit, mode)).toMatchObject({
              kind: 'refuse',
              reason: 'beyondLastStop',
              unknownBracketEntries: [bare],
            });
          }
          // with it cancelled, the edit passes
          const cancelled = book(at(96));
          expect(
            decideStopEdit(
              { ...cancelled, orders: cancelled.orders.filter((o) => o.id !== 'bare') },
              side,
              edit,
              'refuse',
            ),
          ).toEqual({ kind: 'allow' });
        });
      });

      it(`${side}: review A B2: a UI snap never lands on the price where a stop, a bracketed buy and a sized stop tie`, () => {
        // review A's seed 22, run 27578: the whole stop moved 59,353 → 59,863 snapped to 59,444.25, the sized stop's
        // and the bracketed buy's own price
        const book = book60(
          100,
          0.034,
          [
            ['full', 59_353, 0],
            ['far', 58_239, 0],
            ['sized', 59_444.25, 0.018],
          ],
          [
            ['e1', 59_444.25, 0.015, 58_170.75],
            ['e2', 59_191.5, 0.018, null],
            ['e3', 58_027.5, 0.02, 55_892.75],
          ],
          55_892.75,
        );
        const edit = {
          orderId: 'full',
          fromPrice: at60(59_353),
          toPrice: at60(59_863),
          fromNativeSize: 'whole' as const,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        // one tick short of it, the sized stop fires before the bracketed buy can fill
        expect(decideStopEdit(book, side, edit, 'snap')).toEqual({ kind: 'snap', price: at60(59_444.24) });
      });

      it(`${side}: review B B1: a whole and a sized stop at one trigger strand a stopless buy past a bracketed fill there`, () => {
        // long 0.034 @ 60,000: a whole and a sized stop for 0.03 at 59,841, a whole stop at 58,460, a buy for 0.006 at
        // 59,841 stopped at 58,908 and a buy for 0.014 at 59,269.5 known to carry no stop
        const book = book60(
          200,
          0.034,
          [
            ['full', 59_841, 0],
            ['sized', 59_841, 0.03],
            ['far', 58_460, 0],
          ],
          [
            ['e0', 59_841, 0.006, 58_908],
            ['e1', 59_269.5, 0.014, null],
          ],
          58_460,
        );
        expect(readEnforcedRiskBudget(book, side)).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1 });
        expect(decide(book, add60(0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review B B1: a sized stop spent on the flat trade, a fill, then a far-limit stop-limit at one trigger`, () => {
        // long 1 @ 60,000: a whole stop at 59,800, a sized stop for 1 and a sized stop-limit for 0.5 (its limit at 55,000)
        // at 59,000, a whole stop at 58,000 and a stopless buy for 1 at 59,000. The whole stop closes the trade; at 59,000
        // the sized stop fires on nothing, the buy fills, the stop-limit closes 0.5 at 55,000 and 58,000 the rest
        const book = book60(
          2_500,
          1,
          [
            ['full', 59_800, 0],
            ['sized', 59_000, 1],
            ['stopLimit', 59_000, 0.5, 55_000],
            ['far', 58_000, 0],
          ],
          [['bare', 59_000, 1, null]],
        );
        const exit = (price: number) => at60(price) * (side === LONG ? 1 - 0.0005 : 1 + 0.0005);
        const worst =
          Math.abs(60_000 - exit(59_800)) +
          0.5 * Math.abs(at60(59_000) - at60(55_000)) +
          0.5 * Math.abs(at60(59_000) - exit(58_000)) +
          0.0005 * (exit(59_800) + at60(59_000) + 0.5 * at60(55_000) + 0.5 * exit(58_000));
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(worst, 6);
        expect(decide(book, add60(0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      });

      it(`${side}: review B B2: past six tied prices a closer stop edit refuses, as it does at six`, () => {
        // long 0.05 @ 60,000, whole stops at 59,000 and 50,000, a stopless buy for 0.1 at 59,500 and k stopless buys for
        // 0.001, each at a sized stop's trigger for 0.001. Moving 59,000 → 59,900 leaves the buy at 59,500 to the stop
        // at 50,000 (max loss 150)
        const book = (k: number) =>
          book60(
            150,
            0.05,
            [
              ['full', 59_000, 0],
              ['far', 50_000, 0],
              ...Array.from({ length: k }, (_, i) => [`s${i}`, 58_000 + 50 * i, 0.001] as const),
            ],
            [
              ['bare', 59_500, 0.1, null],
              ...Array.from({ length: k }, (_, i) => [`t${i}`, 58_000 + 50 * i, 0.001, null] as const),
            ],
          );
        const edit = {
          orderId: 'full',
          fromPrice: at60(59_000),
          toPrice: at60(59_900),
          fromNativeSize: 'whole' as const,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        const late = { orderId: 'bare', side: entrySide, price: at60(59_500), nativeSize: 0.1 };
        expect(decideStopEdit(book(6), side, edit, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at60(59_499.99),
          unknownBracketEntries: [late],
        });
        expect(decideStopEdit(book(6), side, edit, 'snap')).toEqual({ kind: 'snap', price: at60(59_499.99) });
        // seven tied prices are not priced, before the edit or after, so nothing past the buy passes; round 5: short of
        // it the stop crosses no entry, so the venue loses no more anywhere and 59,499.99 passes as at six
        expect(readEnforcedRiskBudget(book(7), side)?.committedLoss).toBe(Infinity);
        const refused = decideStopEdit(book(7), side, edit, 'refuse');
        expect(refused).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss', maxLossPrice: at60(59_499.99) });
        expect(followAdvice(book(7), side, edit, refused).sort()).toEqual(['cancelLate', 'nearest']);
        expect(decideStopEdit(book(7), side, edit, 'snap')).toEqual({ kind: 'snap', price: at60(59_499.99) });
      });
    }
  });

  describe('round 5: an admitted stop edit never raises the venue past the larger of the max loss and its loss before', () => {
    type Stop5 = readonly [id: string, price: number, size: number, limit?: number];
    type Entry5 = readonly [id: string, price: number, size: number, stop: number | null];
    interface Book5 {
      readonly center: number;
      readonly maxLoss: number;
      readonly held: number;
      readonly stops: readonly Stop5[];
      readonly entries: readonly Entry5[];
      readonly record: number;
    }
    for (const { side } of sides) {
      const isLong = side === LONG;
      // long-space prices map to the side: a short mirrors the long around the position's entry
      const mirror = (center: number) => (x: number) => (isLong ? x : 2 * center - x);
      const bookOf = ({ center, maxLoss, held, stops, entries, record: farthest }: Book5) => {
        const at = mirror(center);
        return {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: maxLoss },
            referencePrice: center,
            positions: [openPosition(side, held, center, market)],
            orders: [
              ...stops.map(([id, price, size, limit]) =>
                stopOrder(side, at(price), size, {
                  id,
                  ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: at(limit) } }),
                }),
              ),
              ...entries.map(([id, price, size, stop]) =>
                limitEntry(side, at(price), size, { id, ...(stop === null ? {} : { stopLoss: at(stop) }) }),
              ),
            ],
            farthestBrackets: record(side, at(farthest)),
          }),
          bracketStopOf: (order: Order) =>
            entries.some(([id, , , stop]) => id === order.id && stop === null) ? null : undefined,
        };
      };
      /** The venue's worst loss over every cancel set, bracket mode and order at a tie, its own stops standing. */
      const venueWorst = ({ center, held, stops, entries }: Book5) => {
        const at = mirror(center);
        const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
        const live = stops.map(([, price, size, limit]) => {
          const exit = exitAt(at(price));
          const worse = limit !== undefined && (isLong ? at(limit) < exit : at(limit) > exit);
          return { price: at(price), size: size === 0 ? ('whole' as const) : size, exit: worse ? at(limit) : exit };
        });
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          const kept = entries
            .filter((_, i) => mask & (1 << i))
            .map(([id, price, size, stop]) => ({
              id,
              price: at(price),
              size,
              ...(stop === null ? {} : { bracket: at(stop) }),
            }));
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong,
                fee: 0.0005,
                buffer: 0.0005,
                held: [{ size: held, price: center, id: 'held' }],
                stops: live,
                entries: kept,
                mode,
                dropOnFlat,
              });
              worst = Math.max(worst, walked.loss);
            }
          }
        }
        return worst;
      };
      const moved = (book: Book5, id: string, price: number): Book5 => ({
        ...book,
        stops: book.stops.map((stop): Stop5 => (stop[0] === id ? [id, price, stop[2], stop[3]] : stop)),
      });
      /**
       * Moving `id` to `to` raises the venue past the larger of the max loss and its loss before (the oracle catches it),
       * and the gate admits nothing that does: it refuses in either mode, or snaps to a price that does not.
       */
      const neverRaises = (book: Book5, id: string, to: number, venue: readonly [before: number, after: number]) => {
        const at = mirror(book.center);
        const [, from, size] = book.stops.find((stop) => stop[0] === id) as Stop5;
        const before = venueWorst(book);
        expect(before).toBeCloseTo(venue[0], 2);
        expect(venueWorst(moved(book, id, to))).toBeCloseTo(venue[1], 2);
        expect(venue[1]).toBeGreaterThan(Math.max(book.maxLoss, before));
        const edit = {
          orderId: id,
          fromPrice: at(from),
          toPrice: at(to),
          fromNativeSize: size === 0 ? ('whole' as const) : size,
          toNativeSize: size === 0 ? ('whole' as const) : size,
          reduceOnly: true,
        };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(bookOf(book), side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') {
            expect(venueWorst(moved(book, id, at(decision.price)))).toBeLessThanOrEqual(
              Math.max(book.maxLoss, before) + 1e-6,
            );
          }
        }
      };

      it(`${side}: review A B1: a stop-limit moved closer past a buy its bracket closes never strands the buy unpriced`, () => {
        // long 1 @ 100, a stop-limit for 0.99 at 91 (limit 90.9), one for 1 at 91.5 (limit 10) and a buy for 1 at 92
        // stopped at 60. The sized stops never flatten the trade, so the per-order walk reads the buy beyond, but its
        // bracket closes it. At 92 the stop-limit closes the old lot at 10 first, the buy fills, and its bracket replaces
        // every stop: 91.51 → 122.11 (short 91.61 → 122.29)
        neverRaises(
          {
            center: 100,
            maxLoss: 100,
            held: 1,
            stops: [
              ['a', 91, 0.99, 90.9],
              ['b', 91.5, 1, 10],
            ],
            entries: [['e', 92, 1, 60]],
            record: 50,
          },
          'b',
          92,
          isLong ? [91.5056, 122.111] : [91.6134, 122.289],
        );
      });

      it(`${side}: a partly stopped trade whose rest a bracket closes is held to the venue before a stop moves closer`, () => {
        // as above with two stop-limits for 0.5: the trade stays partly stopped before and after, and its stopped part
        // stays within the max loss, but at 92.5 the stop-limit closes half the old lot at 10 before the buy fills
        neverRaises(
          {
            center: 100,
            maxLoss: 60,
            held: 1,
            stops: [
              ['a', 91, 0.5, 90.9],
              ['b', 91.5, 0.5, 10],
            ],
            entries: [['e', 92, 1, 60]],
            record: 50,
          },
          'b',
          92.5,
          isLong ? [81.6812, 97.1385] : [81.8188, 97.3116],
        );
      });

      it(`${side}: a partly stopped trade whose rest a bracket closes is held to the venue before a stop moves farther`, () => {
        // sized stops for 0.5 at 95 and at 50 and a buy for 1 at 92 stopped at 60: moving 95 to 90 lets the buy fill
        // first, and its bracket may then replace both stops
        neverRaises(
          {
            center: 100,
            maxLoss: 50,
            held: 1,
            stops: [
              ['s1', 95, 0.5],
              ['s2', 50, 0.5],
            ],
            entries: [['e', 92, 1, 60]],
            record: 50,
          },
          's1',
          90,
          isLong ? [59.6785, 72.166] : [59.8216, 72.3341],
        );
      });

      it(`${side}: a whole stop moved farther past a farther one is held to the venue, not the whole-position count`, () => {
        // the round-5 venue oracle's first catch on round 4 (seed 2,100,001, run 4, short), in long terms: 0.062 @
        // 60,000, whole stops at 59,864 and 58,347, a sized stop for 0.012 at 59,756.25 and a buy for 0.009 at 56,842.5
        // stopped at 55,972.75. The whole-position walk counts every lot at that bracket, about 250, though it exists
        // only once the trade is flat; moving 59,864 to 56,842.5 leaves 58,347 to close the trade: 20.73 → 97.80 (short
        // 20.85 → 98.07), within that count
        neverRaises(
          {
            center: 60_000,
            maxLoss: 50,
            held: 0.062,
            stops: [
              ['full', 59_864, 0],
              ['far', 58_347, 0],
              ['sized', 59_756.25, 0.012],
            ],
            entries: [['e1', 56_842.5, 0.009, 55_972.75]],
            record: 55_972.75,
          },
          'full',
          56_842.5,
          isLong ? [20.7298, 97.7957] : [20.8497, 98.0699],
        );
      });

      describe("TEAL-491: the venue's listed worlds clear the whole-position over-read", () => {
        it(`${side}: each of two brackets chooses its own scope before a farther stop edit is admitted`, () => {
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.03,
            stops: [['stop', 59_107, 0]],
            entries: [
              ['e2', 59_420.5, 0.014, 59_271.75],
              ['e1', 59_245.5, 0.025, 58_515.75],
            ],
            record: 58_515.75,
          };
          const at = mirror(60_000);
          const after = moved(book, 'stop', 57_955);
          const truth = (price: number) =>
            Math.max(
              ...([false, 'brackets', 'all'] as const).map(
                (dropOnFlat) =>
                  walkVenue({
                    isLong,
                    fee: 0.0005,
                    buffer: 0.0005,
                    held: [{ size: book.held, price: book.center, id: 'held' }],
                    stops: [{ price: at(price), size: 'whole', exit: at(price) * (isLong ? 0.9995 : 1.0005) }],
                    entries: book.entries.map(([id, price, size, stop]) => ({
                      id,
                      price: at(price),
                      size,
                      bracket: at(stop as number),
                    })),
                    mode: 'wholeStops',
                    mixed: true,
                    partial: 0.001,
                    cancellable: true,
                    dropOnFlat,
                  }).loss,
              ),
            );
          expect(truth(57_955)).toBeLessThan(100);
          // TEAL-525: the budget reads the listed worst, where the strict walk read it over the max loss
          const read = readEnforcedRiskBudget(bookOf(after), side);
          expect(read?.committedLoss).toBeLessThanOrEqual(100);
          expect(read?.committedLoss).toBeGreaterThanOrEqual(truth(57_955) - 3e-5);
          const edit = { orderId: 'stop', fromPrice: at(59_107), toPrice: at(57_955), reduceOnly: true };
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toEqual({ kind: 'allow' });
          expect(truth(55_000)).toBeGreaterThan(100);
          expect(decideStopEdit(bookOf(book), side, { ...edit, toPrice: at(55_000) }, 'refuse').kind).toBe('refuse');
        });

        it(`${side}: a stop moved farther past a bracketed buy passes where the venue stays within the max loss`, () => {
          // The simple-book property's farther over-refusals (5 and 12 per 40,000 runs before TEAL-491): long 0.06 @
          // 60,000 stopped at 59,869, a buy for 0.023 at 59,190.5 stopped at 58,931.75, max loss 100. Moving the stop
          // to 58,542 takes the venue from 19.44 to 98.98 (short 19.52 to 99.22), within the max loss. The whole-
          // position walk prices the buy's lot at the far stop's exit beside the old one, though its own bracket
          // closes that size first, and refused it naming 58,637.69; every venue world now lists within the max loss.
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.06,
            stops: [['stop', 59_869, 0]],
            entries: [['e1', 59_190.5, 0.023, 58_931.75]],
            record: 58_931.75,
          };
          const at = mirror(60_000);
          expect(venueWorst(book)).toBeCloseTo(isLong ? 19.4383 : 19.5242, 3);
          expect(venueWorst(moved(book, 'stop', 58_542))).toBeCloseTo(isLong ? 98.9787 : 99.2239, 3);
          const edit = {
            orderId: 'stop',
            fromPrice: at(59_869),
            toPrice: at(58_542),
            fromNativeSize: 'whole' as const,
            toNativeSize: 'whole' as const,
            reduceOnly: true,
          };
          // TEAL-525: the budget reads the venue's listed worst, not the strict walk's over-read past the max loss
          expect(readEnforcedRiskBudget(bookOf(moved(book, 'stop', 58_542)), side)?.committedLoss).toBeCloseTo(
            isLong ? 98.9787 : 99.2239,
            3,
          );
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(bookOf(book), side, edit, 'snap')).toEqual({ kind: 'allow' });
          // past the venue's own max-loss price it still refuses
          const past = { ...edit, toPrice: at(58_480) };
          expect(venueWorst(moved(book, 'stop', 58_480))).toBeGreaterThan(100);
          expect(decideStopEdit(bookOf(book), side, past, 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
        });
      });

      describe('TEAL-525: decisions agree with the budget reading of the asked book', () => {
        it(`${side}: a farther edit every listed world after holds within the max loss passes, though the book before is not listed`, () => {
          // PR #4291 review B, stop-edit seed 13,000,001 run 13,449 (short): 0.045 @ 60,000 stopped at 60,717 with sells
          // for 0.021 at 60,117.5 stopped at 61,213.25 and 0.022 at 60,776.5 stopped at 61,258.25, max loss 100. The
          // book before cannot be listed, so the edit to 61,308 was refused naming 61,282.46 while the budget read the
          // asked book at about 99.16
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.045,
            stops: [['stop', 59_283, 0]],
            entries: [
              ['e1', 59_882.5, 0.021, 58_786.75],
              ['e2', 59_223.5, 0.022, 58_741.75],
            ],
            record: 58_741.75,
          };
          const at = mirror(60_000);
          const asked = readEnforcedRiskBudget(bookOf(moved(book, 'stop', 58_692)), side)?.committedLoss ?? Infinity;
          expect(asked).toBeLessThanOrEqual(100);
          expect(asked).toBeGreaterThanOrEqual(venueWorst(moved(book, 'stop', 58_692)) - 3e-5);
          const edit = { orderId: 'stop', fromPrice: at(59_283), toPrice: at(58_692), reduceOnly: true };
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toEqual({ kind: 'allow' });
        });

        it(`${side}: an entry's stop moved farther is refused as over only where the budget reads the book before over`, () => {
          // PR #4291 review A, round 2: the TEAL-491 book above with its stop at 58,542 reads 98.98 (short 99.22) of 100,
          // but moving the buy's stop from 58,931.75 to 58,900 was refused as already over the max loss
          const base: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.06,
            stops: [['stop', 58_542, 0]],
            entries: [['e1', 59_190.5, 0.023, 58_931.75]],
            record: 58_931.75,
          };
          const at = mirror(60_000);
          const before = bookOf(base);
          expect(readEnforcedRiskBudget(before, side)?.committedLoss).toBeLessThanOrEqual(100);
          const after = bookOf({ ...base, entries: [['e1', 59_190.5, 0.023, 58_900]] });
          const amend = { orderId: 'e1', fromStop: at(58_931.75), toStop: at(58_900) };
          expect(decideEntryStopAmend(before, after, side, amend)).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
        });

        it(`${side}: an opening amend reads the trade as the budget does`, () => {
          // PR #4291 merge reviews A and B: master's TEAL-476 amend read "already over" from the strict walk, so on
          // the book above (98.98 of 100, short 99.22) enlarging the buy from 0.023 to 0.024 said it already risks
          // more. The budget reads the amended book at 99.33, within the max loss, so the amend passes as asked
          const base: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.06,
            stops: [['stop', 58_542, 0]],
            entries: [['e1', 59_190.5, 0.023, 58_931.75]],
            record: 58_931.75,
          };
          const at = mirror(60_000);
          const book = bookOf(base);
          expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeLessThanOrEqual(100);
          const larger = { orderId: 'e1', toPrice: at(59_190.5), toNativeSize: 0.024 };
          expect(decideOpeningAmend(book, larger, 'refuse')).toEqual({ kind: 'allow' });
          const enlarged = bookOf({ ...base, entries: [['e1', 59_190.5, 0.024, 58_931.75]] });
          expect(readEnforcedRiskBudget(enlarged, side)?.committedLoss).toBeLessThanOrEqual(100);
          // past what the venue holds within the max loss it still refuses, and never as already over
          const far = { ...larger, toNativeSize: 0.05 };
          expect(decideOpeningAmend(book, far, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        });

        it(`${side}: an opening amend's headroom is the venue's loss before, where the listing reads it`, () => {
          // PR #4291 final review B, round 4: the strict walk read this trade unbounded and the listing 62.15 past a
          // max loss of 50, and this pinned that a finite listing beside an unbounded strict reading bounds nothing
          // (the amend refused). Master's TEAL-512 walk now reads it bounded (62.23), so the listed 62.15 is the
          // headroom: moving the buy to 0.001 at 58,750 leaves the venue at 59.42, no worse than before, and passes
          const base: Book5 = {
            center: 60_000,
            maxLoss: 50,
            held: 0.032,
            stops: [['stop', 58_220.25, 0.033]],
            entries: [['e1', 58_702.5, 0.006, 58_234.75]],
            record: 58_234.75,
          };
          const at = mirror(60_000);
          const before = readEnforcedRiskBudget(bookOf(base), side)?.committedLoss ?? Infinity;
          const after = bookOf({ ...base, entries: [['e1', 58_750, 0.001, 58_234.75]] });
          expect(readEnforcedRiskBudget(after, side)?.committedLoss).toBeLessThanOrEqual(before);
          const amend = { orderId: 'e1', toPrice: at(58_750), toNativeSize: 0.001 };
          for (const mode of ['snap', 'refuse'] as const) {
            expect(decideOpeningAmend(bookOf(base), amend, mode)).toEqual({ kind: 'allow' });
          }
        });

        it(`${side}: an opening amend priced better is judged strict, its gap fill at the old terms unlisted`, () => {
          // PR #4291 final review B, accepted over-refusal (fail closed): the budget reads 10.00 of 50 (long), and
          // moving the buy from 59,562.5 to 59,158 leaves the venue at 9.60, but inside the cancel-and-replace gap a
          // lot may fill at the old price, which the listing does not model; the strict walk reads it at 73.37
          const base: Book5 = {
            center: 60_000,
            maxLoss: 50,
            held: 0.044,
            stops: [['stop', 59_860.75, 0]],
            entries: [['e1', 59_562.5, 0.001, 58_410]],
            record: 58_410,
          };
          const at = mirror(60_000);
          const book = bookOf(base);
          expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeLessThanOrEqual(50);
          const better = { orderId: 'e1', toPrice: at(59_158), toNativeSize: 0.001 };
          expect(decideOpeningAmend(book, better, 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
        });

        it(`${side}: an opening amend's listed reading spends only headroom the listing read`, () => {
          // PR #4291 review A, round 5: where the book before cannot be listed its budget is the strict over-read, and
          // an amend the listing reads exactly must not spend it. Book A: the venue goes 67.08 → 118.83 past 94 (strict
          // 146.39 → 150.05, listed after 118.83); book B, a buy tied with the whole stop: 57.95 → 62.86 past 58
          const bookA: Book5 = {
            center: 60_000,
            maxLoss: 94,
            held: 0.01,
            stops: [
              ['sized', 57_749, 0.001],
              ['whole', 57_393.25, 0],
            ],
            entries: [
              ['e0', 59_152.5, 0.028, 58_589.25],
              ['e1', 57_995.5, 0.006, 56_870.25],
              ['e2', 58_358.5, 0.026, 58_072.25],
            ],
            record: 56_870.25,
          };
          const bookB: Book5 = {
            center: 60_000,
            maxLoss: 58,
            held: 0.036,
            stops: [
              ['sized', 57_935.25, 0.001],
              ['whole', 58_480.25, 0],
            ],
            entries: [['e0', 58_480.25, 0.007, 58_468.25]],
            record: 58_468.25,
          };
          const at = mirror(60_000);
          for (const mode of ['snap', 'refuse'] as const) {
            const a = { orderId: 'e1', toPrice: at(58_606), toNativeSize: 0.006 };
            expect(decideOpeningAmend(bookOf(bookA), a, mode).kind).not.toBe('allow');
            const b = { orderId: 'e0', toPrice: at(59_783.75), toNativeSize: 0.004 };
            expect(decideOpeningAmend(bookOf(bookB), b, mode).kind).not.toBe('allow');
          }
        });

        it(`${side}: property: an admitted opening amend keeps the venue within the larger of the max loss and its loss before`, { timeout: process.env.R525_AMEND_RUNS ? 1_800_000 : 60_000, meta: { testBudget: { runsEnv: 'R525_AMEND_RUNS', reason: 'Opening-amend venue-world sweep beyond the routine 300 books.' } } }, () => {
          // PR #4291 review A, round 5: opening amends had no property against the venue. Simple books: a position, a
          // whole stop and maybe a sized one, one to three bracketed buys; one amend each (larger, a worse or better
          // price, or both). What either mode admits, as asked or capped, keeps the venue at the new terms within the
          // larger of the max loss and its loss before. A necessary check: the gate also prices a gap fill at the old
          // terms.
          const RUNS = Number(process.env.R525_AMEND_RUNS ?? 300);
          const SEED = Number(process.env.R525_AMEND_SEED ?? 5_250_001);
          const at = mirror(60_000);
          const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
          const venue = ({ center, held, stops, entries }: Book5) => {
            const live = stops.map(([, price, size]) => ({
              price: at(price),
              size: size === 0 ? ('whole' as const) : size,
              exit: exitAt(at(price)),
            }));
            let worst = 0;
            for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
              for (const dropOnFlat of [false, 'all'] as const) {
                const walked = walkVenue({
                  isLong,
                  fee: 0.0005,
                  buffer: 0.0005,
                  held: [{ size: held, price: center, id: 'held' }],
                  stops: live,
                  entries: entries.map(([id, price, size, stop]) => ({
                    id,
                    price: at(price),
                    size,
                    ...(stop === null ? {} : { bracket: at(stop) }),
                  })),
                  mode,
                  mixed: true,
                  partial: 0.001,
                  cancellable: true,
                  dropOnFlat,
                });
                worst = Math.max(worst, walked.loss);
              }
            }
            return worst;
          };
          const stats = { admitted: 0, capped: 0, refused: 0 };
          for (let run = 0; run < RUNS; run++) {
            const random = seededRandom(run + SEED + (isLong ? 0 : 7_919));
            const pick = (n: number) => Math.floor(random() * n);
            const lots = (n: number) => (1 + pick(n)) / 1_000;
            const price = (from: number, span: number) => from - pick(span * 4) / 4;
            const held = lots(50);
            const whole = price(59_700, 2_500);
            const stops: Stop5[] = [['whole', whole, 0]];
            if (random() < 0.5) stops.push(['sized', price(59_800, 2_000), lots(Math.round(held * 1_000))]);
            const entries: Entry5[] = [];
            for (let i = 1 + pick(3); i > 0; i--) {
              const entry = price(59_800, 2_000);
              entries.push([`e${i}`, entry, lots(30), entry - 100 - pick(1_400 * 4) / 4]);
            }
            const record = Math.min(...entries.map(([, , , stop]) => stop as number), whole);
            const base: Book5 = { center: 60_000, maxLoss: 30 + pick(120), held, stops, entries, record };
            const [id, from, size, bracket] = entries[pick(entries.length)];
            const roll = random();
            const toSize = roll < 0.25 ? size : size + lots(10);
            const worse = Math.min(59_990, from + 100 + pick(1_400 * 4) / 4);
            const toPrice = roll < 0.5 ? worse : roll < 0.75 ? from - 100 - pick(800) : from;
            const amended = (nativeSize: number, to: number): Book5 => ({
              ...base,
              entries: entries.map((e): Entry5 => (e[0] === id ? [id, to, nativeSize, bracket] : e)),
            });
            const before = venue(base);
            const tolerance = 1e-5 * (1 + entries.length);
            for (const mode of ['snap', 'refuse'] as const) {
              const amend = { orderId: id, toPrice: at(toPrice), toNativeSize: toSize };
              const decision = decideOpeningAmend(bookOf(base), amend, mode);
              if (decision.kind === 'refuse') {
                stats.refused++;
                continue;
              }
              const terms =
                decision.kind === 'cap'
                  ? amended(decision.nativeSize, isLong ? decision.price : 120_000 - decision.price)
                  : amended(toSize, toPrice);
              stats[decision.kind === 'cap' ? 'capped' : 'admitted']++;
              const after = venue(terms);
              if (after > Math.max(base.maxLoss, before) + tolerance) {
                throw new Error(
                  `run ${run} (${mode}): ${JSON.stringify(decision)} takes the venue ${before} → ${after}` +
                    ` past ${base.maxLoss}: ${JSON.stringify({ base, id, toSize, toPrice })}`,
                );
              }
            }
          }
          expect(stats.admitted + stats.capped).toBeGreaterThan(RUNS / 5);
          expect(stats.refused).toBeGreaterThan(RUNS / 5);
        });

        it(`${side}: an edit of a stop past the market reads the book as the budget does`, () => {
          // PR #4291 round 7, reviews A and B: the listing declines an override of a stop past the market, though it
          // lists that stop in place, so these edits read the strict over-read the budget does not
          const at = mirror(60_000);
          const unbounded = (decision: unknown) => JSON.stringify(decision).includes('unboundedTrade');
          // A: the budget reads 26.58, bounded; refusing the sized stop's move warned the trade still unbounded
          const bookA: Book5 = {
            center: 60_000,
            maxLoss: 20,
            held: 0.02,
            stops: [
              ['whole', 59_076, 0],
              ['sized', 60_015.25, 0.05],
            ],
            entries: [
              ['e0', 59_586.5, 0.02, null],
              ['e1', 59_572.5, 0.005, 58_656.75],
            ],
            record: 58_656.75,
          };
          expect(readEnforcedRiskBudget(bookOf(bookA), side)).not.toHaveProperty('warning');
          const moveA = { orderId: 'sized', fromPrice: at(60_015.25), toPrice: at(59_648.25), reduceOnly: true };
          const refusedA = decideStopEdit(bookOf(bookA), side, moveA, 'refuse');
          expect(refusedA.kind).toBe('refuse');
          expect(unbounded(refusedA)).toBe(false);
          // B: admitted, still past the market; the budget after reads 37.23 of 100, bounded
          const bookB: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.01,
            stops: [
              ['whole', 58_804, 0],
              ['sized', 60_019.25, 0.01],
            ],
            entries: [
              ['e0', 59_551.5, 0.01, null],
              ['e1', 59_287.5, 0.02, null],
              ['e2', 59_617.5, 0.02, 58_864.75],
            ],
            record: 58_864.75,
          };
          const moveB = { orderId: 'sized', fromPrice: at(60_019.25), toPrice: at(60_145.25), reduceOnly: true };
          const admittedB = decideStopEdit(bookOf(bookB), side, moveB, 'refuse');
          expect(admittedB.kind).toBe('allow');
          expect(unbounded(admittedB)).toBe(false);
          expect(readEnforcedRiskBudget(bookOf(moved(bookB, 'sized', 60_145.25)), side)).not.toHaveProperty('warning');
          // C: the budget reads 48.99 of 50 (the venue's worst); a farther edit is not refused as already over
          const bookC: Book5 = {
            center: 60_000,
            maxLoss: 50,
            held: 0.045,
            stops: [['full', 60_071, 0]],
            entries: [
              ['e0', 59_398.5, 0.008, 57_833.75],
              ['e1', 57_157.5, 0.019, 55_500.75],
            ],
            record: 55_000,
          };
          expect(readEnforcedRiskBudget(bookOf(bookC), side)?.committedLoss).toBeLessThanOrEqual(50);
          const moveC = { orderId: 'full', fromPrice: at(60_071), toPrice: at(59_800), reduceOnly: true };
          for (const mode of ['refuse', 'snap'] as const) {
            expect(decideStopEdit(bookOf(bookC), side, moveC, mode)).not.toMatchObject({ reason: 'overRisked' });
          }
        });

        it(`${side}: a stop-limit moved past its own limit is offered the limit itself where that passes`, () => {
          // PR #4291 review A: long 0.03 @ 60,000, a stop at 59,000 limited at 58,990, a whole stop at 57,000 and a buy for
          // 0.01 at 59,500.5 stopped at 58,000.75, max loss 100; moving the stop to 58,900 named a tick short of the limit
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.03,
            stops: [
              ['stop', 59_000, 0, 58_990],
              ['far', 57_000, 0],
            ],
            entries: [['e1', 59_500.5, 0.01, 58_000.75]],
            record: 58_000.75,
          };
          const at = mirror(60_000);
          const edit = { orderId: 'stop', fromPrice: at(59_000), toPrice: at(58_900), reduceOnly: true };
          expect(decideStopEdit(bookOf(book), side, { ...edit, toPrice: at(58_990) }, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toMatchObject({ maxLossPrice: at(58_990) });
          expect(decideStopEdit(bookOf(book), side, edit, 'snap')).toEqual({ kind: 'snap', price: at(58_990) });
        });
      });

      describe('TEAL-551: partial-fill tie coverage', () => {
        // Stop-edit seed 2,100,001, run 9,560; mirrored to pin both directions.
        const book: Book5 = {
          center: 60_000,
          maxLoss: 100,
          held: 0.035,
          stops: [
            ['full', 59_181.49, 0.038],
            ['sized', 59_028, 0.034],
            ['sized2', 58_844.25, 0.035, 57_705.25],
          ],
          entries: [
            ['e3', 59_028, 0.016, null],
            ['e2', 59_181.5, 0.028, null],
            ['e1', 59_028, 0.017, 58_424.75],
          ],
          record: 58_424.75,
        };
        const at = mirror(book.center);
        const venueLoss = (partial?: number, fullPrice = book.stops[0][1], entries = book.entries) =>
          walkVenue({
            isLong,
            fee: 0.0005,
            buffer: 0.0005,
            held: [{ size: book.held, price: book.center, id: 'held' }],
            stops: book.stops.map(([id, originalPrice, size, limit]) => {
              const price = id === 'full' ? fullPrice : originalPrice;
              return {
                price: at(price),
                size,
                exit: limit === undefined ? at(price) * (isLong ? 0.9995 : 1.0005) : at(limit),
              };
            }),
            entries: entries.map(([id, price, size, stop]) => ({
              id,
              price: at(price),
              size,
              ...(stop === null ? {} : { bracket: at(stop) }),
            })),
            mode: 'wholeStops',
            mixed: true,
            partial,
            dropOnFlat: 'all',
            lossOnly: true,
          }).loss;

        it(`${side}: partial fills expose the unbounded world missing from complete-fill controls`, () => {
          expect(venueLoss()).toBeLessThan(Infinity);
          expect(venueLoss(0.001)).toBe(Infinity);
        });

        it(`${side}: TEAL-551: the budget must include the unbounded partial-fill tie`, () => {
          expect(readEnforcedRiskBudget(bookOf(book), side)?.committedLoss).toBe(venueLoss(0.001));
        });

        it(`${side}: offers only the cancel, as no stop added to e3 passes the gate`, () => {
          // Infinity to 169.87 (short 170.15) is still over the max loss of 100: the add keeps the max-loss rule, and a
          // far stop would raise every venue world (review B of #4281: 82.61 to 563.06 at 50,000)
          for (const stop of [58_424.75, 58_900, 59_000, 59_027.99]) {
            const entries = book.entries.map(([id, price, size, own]): Entry5 => [
              id,
              price,
              size,
              id === 'e3' ? stop : own,
            ]);
            expect(
              decideEntryStopAmend(bookOf(book), bookOf({ ...book, entries }), side, {
                orderId: 'e3',
                toStop: at(stop),
              }),
            ).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
          }
          expect(readEnforcedRiskBudget(bookOf(book), side)?.warning).toEqual(
            unboundedWarning([
              { orderId: 'e3', side: isLong ? OrderSide.Buy : OrderSide.Sell, price: at(59_028), nativeSize: 0.016 },
            ]),
          );
        });

        it(`${side}: preserves a closer snap and names its remaining unbounded exposure`, () => {
          const warning = {
            message: expect.stringContaining('The trade is still unbounded.'),
            messageInfo: { kind: 'unboundedTrade' },
            entries: expect.arrayContaining([
              {
                orderId: 'e3',
                side: isLong ? OrderSide.Buy : OrderSide.Sell,
                price: at(59_028),
                nativeSize: 0.016,
              },
            ]),
          };
          const budget = readEnforcedRiskBudget(bookOf(book), side);
          expect(budget).toMatchObject({
            committedLoss: Infinity,
            remaining: -Infinity,
            warning,
          });
          expect(budget?.warning?.message).toContain('To protect the trade, cancel it.');
          const edit = {
            orderId: 'full',
            fromPrice: at(59_028),
            toPrice: at(59_254),
            fromNativeSize: 0.038,
            toNativeSize: 0.038,
            reduceOnly: true,
          };
          expect(decideStopEdit(bookOf(book), side, edit, 'snap')).toMatchObject({
            kind: 'snap',
            price: at(59_181.49),
            warning,
          });
          const reduce = isLong ? marketSell : marketBuy;
          expect(decideEnforcedRisk(bookOf(book), reduce(60_000, 0.001, { reduceOnly: true }))).toEqual({
            kind: 'allow',
            why: 'reducing',
          });
        });

        it(`${side}: refuses risk-adding sends and stop edits while the book is unbounded`, () => {
          const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
          const entry = (id: string, price: number, nativeSize: number) => ({
            orderId: id,
            side: entrySide,
            price: at(price),
            nativeSize,
          });
          const add = isLong ? marketBuy : marketSell;
          const limit = {
            side: entrySide,
            legs: [{ price: at(59_100), nativeSize: 0.001, marketFilled: false }],
            attachedStop: at(58_000),
          };
          // a checked cancel is the refusal's one instruction: the trade's warning names e3, which would not send it
          for (const [candidate, cancel] of [
            [add(60_000, 0.001), [entry('e1', 59_028, 0.017)]],
            [limit, [entry('e3', 59_028, 0.016), entry('e1', 59_028, 0.017)]],
          ] as const) {
            const cancelText = `Cancel the resting ${cancel.length === 1 ? 'entry' : 'entries'} ${
              cancel.length === 1
                ? `${entrySide} 0.017 at ${at(59_028)}`
                : `${entrySide} 0.016 at ${at(59_028)} and ${entrySide} 0.017 at ${at(59_028)}`
            }, then retry this order.`;
            expect(enforceOpeningRisk(bookOf(book), candidate, 'cap')).toEqual({
              send: false,
              decision: {
                kind: 'refuse',
                reason: 'beyondLastStop',
                reducingSize: 0,
                openingSize: 0.001,
                unknownBracketEntries: cancel,
              },
              message: `Not sent. ${cancelText}`,
              messageInfo: {
                kind: 'openingRefused',
                params: {
                  closing: 'none',
                  why: { kind: 'checkedAdvice', params: { reason: 'beyondLastStop', entries: cancel } },
                },
              },
            });
          }
          // with every cancel already in flight no cancel is checked, and the warning waits on it, never asking again
          const pending = bookOf(book);
          const cancelling = {
            ...pending,
            orders: pending.orders.map((order) =>
              order.id.startsWith('e') ? { ...order, status: OrderStatus.Canceling } : order,
            ),
          };
          const warned = [{ ...entry('e3', 59_028, 0.016), cancelling: true }];
          const warning = {
            message: `The trade is still unbounded. The entry ${entrySide} 0.016 at ${at(59_028)} is being cancelled and may fill before the cancel lands; wait for it.`,
            messageInfo: { kind: 'unboundedTrade', params: { entries: warned } },
            entries: warned,
          };
          for (const candidate of [add(60_000, 0.001), limit]) {
            expect(enforceOpeningRisk(cancelling, candidate, 'cap')).toEqual({
              send: false,
              decision: {
                kind: 'refuse',
                reason: 'beyondLastStop',
                reducingSize: 0,
                openingSize: 0.001,
                warning,
              },
              message: `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. ${warning.message}`,
              messageInfo: {
                kind: 'openingRefused',
                params: {
                  closing: 'none',
                  why: {
                    kind: 'unboundedTrade',
                    params: {
                      entries: warned,
                      preceding: { kind: 'riskReason', params: { reason: 'beyondLastStop' } },
                    },
                  },
                },
              },
            });
          }
          const edit = {
            orderId: 'full',
            fromPrice: at(59_181.49),
            fromNativeSize: 0.038,
            reduceOnly: true,
          };
          for (const proposal of [
            { ...edit, toPrice: at(59_000), toNativeSize: 0.038 },
            { ...edit, toPrice: edit.fromPrice, toNativeSize: 0.037 },
          ]) {
            for (const mode of ['refuse', 'snap'] as const) {
              const decision = decideStopEdit(bookOf(book), side, proposal, mode);
              expect(decision).toMatchObject({ kind: 'refuse' });
              if (decision.kind !== 'refuse') throw new Error('unbounded book admitted a risk-adding edit');
              expect(decision.message).toContain('still unbounded');
              expect(decision.message).toContain(`0.016 at ${at(59_028)}`);
              expect(decision.messageInfo?.kind).toBe('stopEditUnbounded');
            }
          }
        });

        it(`${side}: preserves every close-by-stop entry alongside the unbounded warning`, () => {
          const decision = decideStopEdit(
            bookOf(book),
            side,
            {
              orderId: 'full',
              fromPrice: at(59_181.49),
              toPrice: at(60_001),
              fromNativeSize: 0.038,
              toNativeSize: 0.038,
              reduceOnly: true,
            },
            'refuse',
          );
          expect(decision.kind).toBe('allow');
          expect(decision.warning?.message).toContain('Past the market this stop fires at once.');
          expect(decision.warning?.message).toContain('still unbounded');
          expect(new Set(decision.warning?.entries.map((entry) => entry.orderId))).toEqual(new Set(['e1', 'e2', 'e3']));
          expect(decision.warning?.messageInfo).toMatchObject({
            kind: 'unboundedTrade',
            params: { preceding: { kind: 'stopCloseWarning' } },
          });
        });

        it(`${side}: a crossing edit from a bounded book refuses or keeps the partial-fill venue bounded`, () => {
          const from = 59_027;
          expect(venueLoss(0.001, from)).toBeLessThan(Infinity);
          const edit = {
            orderId: 'full',
            fromPrice: at(from),
            toPrice: at(59_254),
            fromNativeSize: 0.038,
            toNativeSize: 0.038,
            reduceOnly: true,
          };
          const maxLoss = 200;
          expect(venueLoss(0.001, from)).toBeLessThan(maxLoss);
          const decision = decideStopEdit(bookOf({ ...book, maxLoss }), side, edit, 'snap');
          if (decision.kind !== 'refuse') {
            const price = decision.kind === 'snap' ? decision.price : edit.toPrice;
            expect(venueLoss(0.001, at(price))).toBeLessThanOrEqual(maxLoss);
          }
        });
      });

      it(`${side}: TEAL-491: listing the venue's worlds at its bounds decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // four cancellable entries (one bracketed, each filling wholly or in part, off every stop's price) and three sized
        // stops, two tied, are the most a decision lists; a stop edit (both of its listings) and the budget's billion-lot
        // probe (an opening's cap search) each stay within 500 ms
        const at = mirror(100);
        const book = {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: 10 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'full' }),
              stopOrder(side, at(94), 0.3, { id: 's1' }),
              stopOrder(side, at(93), 0.3, { id: 's2', extra: { conditionalOrderPrice: at(90) } }),
              stopOrder(side, at(93), 0.4, { id: 's3' }),
              limitEntry(side, at(94.5), 0.2, { id: 'e1', stopLoss: at(85) }),
              limitEntry(side, at(93.5), 0.2, { id: 'e2' }),
              limitEntry(side, at(92.5), 0.1, { id: 'e3' }),
              limitEntry(side, at(91), 0.2, { id: 'e4' }),
            ],
            farthestBrackets: record(side, at(84)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? undefined : null),
        };
        const edits = [
          { orderId: 'full', fromPrice: at(95), toPrice: at(96), reduceOnly: true },
          { orderId: 'full', fromPrice: at(95), toPrice: at(90), reduceOnly: true },
          { orderId: 's1', fromPrice: at(94), toPrice: at(97), reduceOnly: true },
        ];
        for (const edit of edits)
          for (const mode of ['snap', 'refuse'] as const) {
            withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
          }
        withinDragFrame(book, (counted) => readEnforcedRiskBudget(counted, side, { price: 100, marketFilled: true }));
      });

      it(`${side}: a refused stop edit closer beside ten entries and tied stop-limits decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // review A (round 5): two tied prices, each with four sized stop-limits and a bracketed buy, and eight mixed
        // buys, the last a tick inside the far stop so every price closer crosses it, took a second or more per decision
        // in snap mode; the bound is generous so a slow CI host still passes
        const at = mirror(100);
        const orders: Order[] = [stopOrder(side, at(95), 0, { id: 'full' }), stopOrder(side, at(80), 0, { id: 'far' })];
        for (const [k, price] of [94, 93].entries()) {
          for (let i = 0; i < 4; i++) {
            orders.push(
              stopOrder(side, at(price), 0.05, {
                id: `t${k}${i}`,
                extra: { conditionalOrderPrice: at(price - 1 - i) },
              }),
            );
          }
          orders.push(limitEntry(side, at(price), 0.1, { id: `te${k}`, stopLoss: at(85) }));
        }
        for (let i = 0; i < 8; i++) {
          orders.push(
            limitEntry(side, at(i === 7 ? 80.01 : 92 - i * 0.5), 0.05, {
              id: `m${i}`,
              ...(i % 3 === 0 ? { stopLoss: at(82 - i) } : {}),
            }),
          );
        }
        const book = {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: 10 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders,
            farthestBrackets: record(side, at(70)),
          }),
          bracketStopOf: (order: Order) =>
            order.id === 'm1' || order.id === 'm4' || order.id === 'm7' ? null : undefined,
        };
        const edit = { orderId: 'far', fromPrice: at(80), toPrice: at(96), reduceOnly: true };
        for (const mode of ['snap', 'refuse'] as const) {
          withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        }
      });
    }
  });

  describe('round 6: a side with no position walks the sized flatten from its start, and the venue floor is a lower bound', () => {
    for (const { side, at, entrySide } of sides) {
      const isLong = side === LONG;
      const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
      type Stop6 = { readonly price: number; readonly size: number | 'whole'; readonly limit?: number };
      /** The venue's worst loss over every cancel set, bracket mode, bracket drop on flat and order at a tie. */
      const venueWorst = ({
        held = [],
        closed = 0,
        brackets = [],
        stops,
        entries,
      }: {
        held?: readonly VenueLot[];
        closed?: number;
        brackets?: readonly { price: number; size: number }[];
        stops: readonly Stop6[];
        entries: readonly VenueEntry[];
      }) => {
        const live = stops.map(({ price, size, limit }) => {
          const exit = exitAt(price);
          return { price, size, exit: limit !== undefined && (isLong ? limit < exit : limit > exit) ? limit : exit };
        });
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong,
                fee: 0.0005,
                buffer: 0.0005,
                held,
                closed,
                brackets,
                stops: live,
                entries: entries.filter((_, i) => mask & (1 << i)),
                mode,
                dropOnFlat,
              });
              worst = Math.max(worst, walked.loss);
            }
          }
        }
        return worst;
      };

      it(`${side}: review A B1: flat beside resting stops, a market opening's own stop takes part in the sized flatten`, () => {
        // No position; a whole stop at 85.5, a stop-limit for 1 at 96 limited at 91, a stopless buy for 1 at 88, and a
        // market buy for 0.01 stopped at 73.5. Its stop may replace the whole stop, the stop-limit then closes the 0.01, and
        // the trade is flat with no stop left for the buy at 88. Rounds 3 to 5 admitted it at 14.88 (short 14.95)
        const fill = isLong ? 100 * 1.0005 : 100 * 0.9995;
        expect(
          venueWorst({
            held: [{ size: 0.01, price: fill, id: 'opening' }],
            closed: 0.0005 * 0.01 * fill,
            brackets: [{ price: at(73.5), size: 0.01 }],
            stops: [
              { price: at(85.5), size: 'whole' },
              { price: at(96), size: 1, limit: at(91) },
            ],
            entries: [{ id: 'bare', price: at(88), size: 1 }],
          }),
        ).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 20 },
            orders: [
              stopOrder(side, at(85.5), 0, { id: 'whole' }),
              stopOrder(side, at(96), 1, { id: 'limited', extra: { conditionalOrderPrice: at(91) } }),
              limitEntry(side, at(88), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(73.5)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const opening = { ...(isLong ? marketBuy(100, 0.01) : marketSell(100, 0.01)), attachedStop: at(73.5) };
        expect(decide(book, opening)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A B1: flat beside resting stops, a sized stop made whole and moved closer meets the sized flatten`, () => {
        // No position; sized stops for 2 at 86 and at 60.5, a stopless buy for 0.5 at 80 and a buy for 0.1 at 90.5 stopped
        // at 68. Making the 60.5 stop whole at 70.22: the buy at 90.5 fills, its bracket replaces that whole stop, the stop
        // at 86 closes the 0.1 and the bracket goes with it, and the buy at 80 fills with no stop. Rounds 3 to 5 allowed it
        const entries = [
          { id: 'bare', price: at(80), size: 0.5 },
          { id: 'bracketed', price: at(90.5), size: 0.1, bracket: at(68) },
        ];
        const near = { price: at(86), size: 2 };
        const before = venueWorst({ stops: [near, { price: at(60.5), size: 2 }], entries });
        expect(before).toBeCloseTo(isLong ? 10.26 : 10.32, 2);
        expect(venueWorst({ stops: [near, { price: at(70.22), size: 'whole' }], entries })).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 2 },
            orders: [
              stopOrder(side, at(86), 2, { id: 'near' }),
              stopOrder(side, at(60.5), 2, { id: 'far' }),
              limitEntry(side, at(80), 0.5, { id: 'bare' }),
              limitEntry(side, at(90.5), 0.1, { id: 'bracketed', stopLoss: at(68) }),
            ],
            farthestBrackets: record(side, at(68)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const edit = {
          orderId: 'far',
          fromPrice: at(60.5),
          toPrice: at(70.22),
          fromNativeSize: 2,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') {
            expect(
              venueWorst({ stops: [near, { price: decision.price, size: 'whole' }], entries }),
            ).toBeLessThanOrEqual(Math.max(2, before) + 1e-6);
          }
        }
      });

      /**
       * Long 0.1 @ 100, a whole stop at 96, a sized stop for 1 at 94.5 and a reserved buy for 1 with no stop that fills
       * at 95 in one world and at 97 in the other. Moving the whole stop to 94.8 takes the venue from 1.55 to 2.87 (short
       * 1.57 → 2.89), past both the max loss of 1 and its loss before.
       */
      const reservedBook = (reserved: EnforcedRiskWorkingEntry) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 1 },
          positions: [openPosition(side, 0.1, 100, market)],
          orders: [stopOrder(side, at(96), 0, { id: 'whole' }), stopOrder(side, at(94.5), 1, { id: 'sized' })],
          extraEntries: [reserved],
          farthestBrackets: record(side, at(94.5)),
        });
      /** The venue with the whole stop at `whole`: the buy rests and fills at 95, or it fills at 97 (at once or first). */
      const reservedVenue = (whole: number) => {
        const stops = [
          { price: whole, size: 'whole' as const },
          { price: at(94.5), size: 1 },
        ];
        const held = { size: 0.1, price: 100, id: 'held' };
        return Math.max(
          venueWorst({ held: [held], stops, entries: [{ id: 'reserved', price: at(95), size: 1 }] }),
          venueWorst({
            held: [held, { size: 1, price: at(97), id: 'reserved' }],
            closed: 0.0005 * at(97),
            stops,
            entries: [],
          }),
        );
      };
      const neverRaisesPastFloor = (book: EnforcedRiskBook) => {
        const before = reservedVenue(at(96));
        expect(before).toBeCloseTo(isLong ? 1.5541 : 1.5659, 3);
        expect(reservedVenue(at(94.8))).toBeCloseTo(isLong ? 2.8728 : 2.8872, 3);
        expect(readEnforcedRiskVenueFloor(book, side)).toBeLessThanOrEqual(before + 1e-9);
        const edit = { orderId: 'whole', fromPrice: at(96), toPrice: at(94.8), reduceOnly: true };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') {
            expect(reservedVenue(decision.price)).toBeLessThanOrEqual(Math.max(1, before) + 1e-6);
          }
        }
      };

      it(`${side}: review A B2: a reservation that may have filled unheard at a worse price raises no floor past the venue`, () => {
        // its lots may have filled unheard at 97 (`worstFill`): round 5's floor walked it at 95 paying 97 (3.05), in no
        // venue world
        neverRaisesPastFloor(
          reservedBook({
            side: entrySide,
            price: at(95),
            nativeSize: 1,
            marketFilled: false,
            stop: null,
            worstFill: { price: at(97), marketFilled: false },
          }),
        );
      });

      it(`${side}: a stop edit beside forty resting entries and a full tie group decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // review B (round 5): one price holding a bracketed buy and seven stop-limits, beside forty buys, half of them
        // stopless, took 0.4 s per decision on a loaded host; the bound is generous so a slow CI host still passes
        const orders: Order[] = [stopOrder(side, at(95), 0, { id: 'full' }), stopOrder(side, at(80), 0, { id: 'far' })];
        for (let i = 0; i < 7; i++) {
          orders.push(stopOrder(side, at(94), 0.05, { id: `t${i}`, extra: { conditionalOrderPrice: at(93 - i) } }));
        }
        orders.push(limitEntry(side, at(94), 0.1, { id: 'tie', stopLoss: at(85) }));
        for (let i = 0; i < 40; i++) {
          orders.push(
            limitEntry(side, at(i === 39 ? 80.01 : 93.5 - i * 0.3), 0.02, {
              id: `m${i}`,
              ...(i % 2 === 0 ? { stopLoss: at(81 - (i % 5)) } : {}),
            }),
          );
        }
        const book = {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: 10 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders,
            farthestBrackets: record(side, at(70)),
          }),
          bracketStopOf: (order: Order) =>
            order.id.startsWith('m') && Number(order.id.slice(1)) % 2 === 1 ? null : undefined,
        };
        for (const edit of [
          { orderId: 'far', fromPrice: at(80), toPrice: at(96), reduceOnly: true },
          { orderId: 'full', fromPrice: at(95), toPrice: at(90), reduceOnly: true },
          { orderId: 'far', fromPrice: at(80), toPrice: at(75), reduceOnly: true },
        ]) {
          for (const mode of ['snap', 'refuse'] as const) {
            withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
          }
        }
      });

      it(`${side}: an entry that may have filled unheard may hold its bracket from the start, so sized stops flatten it there`, () => {
        // The round-6 floor property's find (seed 6,100,001, run 1,980, short), in long terms: no position, a whole
        // stop-limit at 95 (limit 92), a whole stop at 86, and reserved sells that may have filled unheard: a stopless one
        // for 0.5 at 95 (worst 97.5), one for 0.5 at 94.5 stopped at 79.75 (worst 96) and a stopless one for 1 at 94.5
        // (worst 97). If the bracketed one filled unheard, its bracket replaces the whole stops, the stop made sized 0.5
        // at 95 closes it, and the stopless entry at 95 fills after it with no stop
        expect(
          venueWorst({
            held: [{ size: 0.5, price: at(96), id: 'unheard' }],
            closed: 0.0005 * 0.5 * at(96),
            brackets: [{ price: at(79.75), size: 0.5 }],
            stops: [
              { price: at(95), size: 0.5, limit: at(92) },
              { price: at(86), size: 'whole' },
            ],
            entries: [
              { id: 'e3', price: at(95), size: 0.5 },
              { id: 'e1', price: at(94.5), size: 1 },
            ],
          }),
        ).toBe(Infinity);
        const reserved = (price: number, nativeSize: number, worst: number, stop: number | null) => ({
          side: entrySide,
          price: at(price),
          nativeSize,
          marketFilled: false,
          stop: stop === null ? null : at(stop),
          worstFill: { price: at(worst), marketFilled: false },
        });
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 50 },
          orders: [
            stopOrder(side, at(95), 0, { id: 'near', extra: { conditionalOrderPrice: at(92) } }),
            stopOrder(side, at(86), 0, { id: 'far' }),
          ],
          extraEntries: [reserved(95, 0.5, 97.5, null), reserved(94.5, 0.5, 96, 79.75), reserved(94.5, 1, 97, null)],
          farthestBrackets: record(side, at(79.75)),
        });
        const edit = {
          orderId: 'near',
          fromPrice: at(95),
          toPrice: at(95),
          fromNativeSize: 'whole' as const,
          toNativeSize: 0.5,
          reduceOnly: true,
        };
        for (const mode of ['refuse', 'snap'] as const)
          expect(decideStopEdit(book, side, edit, mode).kind).not.toBe('allow');
      });

      it(`${side}: review B: a reserved rider that may never fill leaves the sized stops to flatten what is surely held`, () => {
        // Long 0.015 @ 60,000 (review B's short, mirrored), whole stops at 59,600 and 59,400, a sized stop for 0.025 at
        // 59,600, stopless buys for 0.013 and 0.010 at 59,600, a buy for 0.005 at 59,898.5 stopped at 59,000, and a market
        // rider for 0.013 in flight with no stop of its own. Where the rider never fills, the bracket replaces the whole
        // stops, the sized stop closes the trade at 59,600 first, and the stopless buys fill with no stop. Master and rounds
        // 1 to 5 counted 51.33 with the rider in, as though it had surely filled
        const px = (x: number) => (isLong ? x : 120_000 - x);
        expect(
          venueWorst({
            held: [{ size: 0.015, price: 60_000, id: 'held' }],
            stops: [
              { price: px(59_600), size: 'whole' },
              { price: px(59_400), size: 'whole' },
              { price: px(59_600), size: 0.025 },
            ],
            entries: [
              { id: 'bare1', price: px(59_600), size: 0.013 },
              { id: 'bare2', price: px(59_600), size: 0.01 },
              { id: 'bracketed', price: px(59_898.5), size: 0.005, bracket: px(59_000) },
            ],
          }),
        ).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.015, 60_000, market)],
            orders: [
              stopOrder(side, px(59_600), 0, { id: 'whole' }),
              stopOrder(side, px(59_400), 0, { id: 'far' }),
              stopOrder(side, px(59_600), 0.025, { id: 'sized' }),
              limitEntry(side, px(59_600), 0.013, { id: 'bare1' }),
              limitEntry(side, px(59_600), 0.01, { id: 'bare2' }),
              limitEntry(side, px(59_898.5), 0.005, { id: 'bracketed', stopLoss: px(59_000) }),
            ],
            extraEntries: [{ side: entrySide, price: 60_000, nativeSize: 0.013, marketFilled: true, stop: null }],
            farthestBrackets: record(side, px(59_000)),
          }),
          bracketStopOf: (order: Order) => (order.id.startsWith('bare') ? null : undefined),
        };
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        const opening = isLong ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001);
        expect(decide(book, opening)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A B2: a reservation that may still rest at older terms raises no floor past the venue`, () => {
        // amended to 97 from older terms at 95 that may still rest (`latestRest`): round 5's floor walked it at 95 paying 97
        neverRaisesPastFloor(
          reservedBook({
            side: entrySide,
            price: at(97),
            nativeSize: 1,
            marketFilled: false,
            stop: null,
            latestRest: at(95),
          }),
        );
      });
    }
  });

  describe('TEAL-504: an entry counts at the worst of every set of terms it may stand at', () => {
    for (const { side, at, entrySide } of sides) {
      const isLong = side === LONG;
      const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
      const opened = isLong ? 100 * 1.0005 : 100 * 0.9995;
      type Stop504 = { readonly price: number; readonly size: number | 'whole'; readonly limit?: number };
      /** A reservation the gate reads as one entry: its own terms and bracket, older terms, or an unheard fill. */
      type Reserved504 = {
        readonly id: string;
        readonly price: number;
        readonly size: number;
        readonly bracket?: number;
        readonly worst?: number;
        readonly rest?: number;
        readonly restBracket?: number;
      };
      /**
       * The venue's worst loss: each reservation cancelled, resting at its own or its older terms, held from the start
       * at its worst fill, or half at one of those and half at another; with every set of plain entries the trader may
       * cancel, every bracket mode, brackets staying or going once flat, and every order at a tie (`walkVenue`).
       */
      const venueTruth = ({
        held = [],
        stops,
        reserved,
        entries = [],
        opening,
      }: {
        held?: readonly VenueLot[];
        stops: readonly Stop504[];
        reserved: readonly Reserved504[];
        entries?: readonly VenueEntry[];
        opening?: { readonly size: number; readonly bracket?: number };
      }) => {
        const live = stops.map(({ price, size, limit }) => {
          const exit = exitAt(price);
          return { price, size, exit: limit !== undefined && (isLong ? limit < exit : limit > exit) ? limit : exit };
        });
        type Part = { entries: VenueEntry[]; lots: VenueLot[]; brackets: { price: number; size: number }[] };
        const join = (a: Part, b: Part): Part => ({
          entries: [...a.entries, ...b.entries],
          lots: [...a.lots, ...b.lots],
          brackets: [...a.brackets, ...b.brackets],
        });
        const options = reserved.map((r): Part[] => {
          const resting = (price: number, bracket: number | undefined) => (size: number) => ({
            entries: [{ id: r.id, price, size, ...(bracket === undefined ? {} : { bracket }) }],
            lots: [],
            brackets: [],
          });
          const places: ((size: number) => Part)[] = [
            resting(r.price, r.bracket),
            ...(r.rest === undefined ? [] : [resting(r.rest, r.restBracket ?? r.bracket)]),
            ...(r.worst === undefined
              ? []
              : [
                  (size: number) => ({
                    entries: [],
                    lots: [{ id: r.id, price: r.worst as number, size }],
                    brackets: r.bracket === undefined ? [] : [{ price: r.bracket, size }],
                  }),
                ]),
          ];
          return [
            { entries: [], lots: [], brackets: [] },
            ...places.map((place) => place(r.size)),
            ...places.flatMap((a, i) => places.slice(i + 1).map((b) => join(a(r.size / 2), b(r.size / 2)))),
          ];
        });
        let combos: Part[][] = [[]];
        for (const option of options) combos = combos.flatMap((chosen) => option.map((part) => [...chosen, part]));
        const openingLots = opening ? [{ id: 'opening', price: opened, size: opening.size }] : [];
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const chosen of combos) {
            const lots = [...chosen.flatMap((part) => part.lots), ...openingLots];
            for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
              for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
                const walked = walkVenue({
                  isLong,
                  fee: 0.0005,
                  buffer: 0.0005,
                  held: [...held, ...lots],
                  closed: lots.reduce((total, lot) => total + 0.0005 * lot.size * lot.price, 0),
                  stops: live,
                  brackets: [
                    ...chosen.flatMap((part) => part.brackets),
                    ...(opening?.bracket === undefined ? [] : [{ price: opening.bracket, size: opening.size }]),
                  ],
                  entries: [...entries.filter((_, i) => mask & (1 << i)), ...chosen.flatMap((part) => part.entries)],
                  mode,
                  dropOnFlat,
                });
                worst = Math.max(worst, walked.loss);
              }
            }
          }
        }
        return worst;
      };
      const stopOrders = (stops: readonly (Stop504 & { readonly id: string })[]) =>
        stops.map((s) =>
          stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
            id: s.id,
            ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
          }),
        );
      const marketOpening = (size: number) => (isLong ? marketBuy(100, size) : marketSell(100, size));
      /** An opening the gate admits leaves the venue within the max loss; one it refuses names the reason. */
      const admitsWithin = (
        book: EnforcedRiskBook,
        size: number,
        maxLoss: number,
        venue: (admitted: number) => number,
      ) => {
        const decision = decide(book, marketOpening(size));
        if (decision.kind === 'refuse') return decision;
        expect(decision.kind === 'fits' || decision.kind === 'cap').toBe(true);
        const admitted = decision.kind === 'cap' ? decision.availableSize : size;
        expect(venue(admitted)).toBeLessThanOrEqual(maxLoss + 1e-6);
        return decision;
      };

      describe(`${side}: review A F1: lots that may have filled unheard are held from the start`, () => {
        // Long 0.01 @ 100, a stop-limit for 0.5 at 99 limited at 50, a whole stop at 80, and a reserved stopless buy for 1
        // at 85 that may have filled unheard at 100.5. Held from the start, the stop-limit closes 0.5 of it at 50 and the
        // whole stop the rest; walked at 85 only, the gate counted 21.13 against a venue of 35.80 (short 21.17, 35.85)
        const stops = (sized: number, whole: number) => [
          { id: 'limited', price: at(99), size: sized, limit: at(50) },
          { id: 'whole', price: whole, size: 'whole' as const },
        ];
        const book = (sized: number, maxLoss: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: maxLoss },
            positions: [openPosition(side, 0.01, 100, market)],
            orders: stopOrders(stops(sized, at(80))),
            extraEntries: [
              {
                side: entrySide,
                price: at(85),
                nativeSize: 1,
                marketFilled: false,
                stop: null,
                worstFill: { price: at(100.5), marketFilled: false },
              },
            ],
            farthestBrackets: record(side, at(80)),
          });
        const venue = (sized: number, whole = at(80), opening?: number) =>
          venueTruth({
            held: [{ id: 'held', price: 100, size: 0.01 }],
            stops: stops(sized, whole),
            reserved: [{ id: 'reserved', price: at(85), size: 1, worst: at(100.5) }],
            ...(opening === undefined ? {} : { opening: { size: opening } }),
          });

        it('the count covers the venue', () => {
          expect(venue(0.5)).toBeCloseTo(isLong ? 35.8 : 35.85, 2);
          expect(readEnforcedRiskBudget(book(0.5, 40), side)?.committedLoss).toBeGreaterThanOrEqual(venue(0.5) - 1e-6);
          // with the stop-limit for 1: 8.62 counted against 38.27
          expect(readEnforcedRiskBudget(book(1, 40), side)?.committedLoss).toBeGreaterThanOrEqual(venue(1) - 1e-6);
        });

        it('max loss 40: moving the whole stop 80 → 70 is no longer admitted (venue 35.80 → 40.90)', () => {
          const before = venue(0.5);
          expect(venue(0.5, at(70))).toBeCloseTo(isLong ? 40.9 : 40.95, 1);
          const edit = { orderId: 'whole', fromPrice: at(80), toPrice: at(70), reduceOnly: true };
          for (const mode of ['refuse', 'snap'] as const) {
            const decision = decideStopEdit(book(0.5, 40), side, edit, mode);
            expect(decision.kind).not.toBe('allow');
            if (decision.kind === 'snap') {
              expect(venue(0.5, decision.price)).toBeLessThanOrEqual(Math.max(40, before) + 1e-6);
            }
          }
        });

        it('max loss 30: a market opening of 0.1 is refused (it fitted at 26.14 while the venue is at 37.82)', () => {
          expect(admitsWithin(book(0.5, 30), 0.1, 30, (size) => venue(0.5, at(80), size)).kind).toBe('refuse');
          // the stop-limit for 1: a 0.05 opening with max loss 20 fitted at 11.13 (venue 39.28)
          expect(admitsWithin(book(1, 20), 0.05, 20, (size) => venue(1, at(80), size)).kind).toBe('refuse');
        });
      });

      it(`${side}: review A F2: an amend that landed fills at its own terms, where its bracket may flatten the trade`, () => {
        // Long 0.1 @ 100, a whole stop at 90.5, a sized stop for 0.1 at 70, a stopless buy for 0.1 at 80, and a reserved
        // buy amended from 75 (bracket 70) to 94.5 (bracket 80), unanswered. Where the amend landed, the buy at 94.5
        // fills, its bracket replaces the stops, fires first at 80 and leaves the buy there unstopped. The gate placed it
        // at 75 only and fitted a 0.1 opening at 9.50 (short 9.52; re-verdict A's rebuild, with or without a record), and
        // with the amend landed it refused
        const reserved: EnforcedRiskWorkingEntry = {
          side: entrySide,
          price: at(94.5),
          nativeSize: 0.1,
          marketFilled: false,
          stop: at(70),
          knownStops: [at(70), at(80)],
          latestRest: at(75),
        };
        const book = (entry: EnforcedRiskWorkingEntry, farthestBrackets: EnforcedRiskBook['farthestBrackets']) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.1, 100, market)],
            orders: [
              stopOrder(side, at(90.5), 0, { id: 'whole' }),
              stopOrder(side, at(70), 0.1, { id: 'sized' }),
              limitEntry(side, at(80), 0.1, { id: 'bare' }),
            ],
            extraEntries: [entry],
            farthestBrackets,
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        });
        expect(
          venueTruth({
            held: [{ id: 'held', price: 100, size: 0.1 }],
            stops: [
              { price: at(90.5), size: 'whole' },
              { price: at(70), size: 0.1 },
            ],
            entries: [{ id: 'bare', price: at(80), size: 0.1 }],
            reserved: [
              { id: 'reserved', price: at(94.5), size: 0.1, bracket: at(80), rest: at(75), restBracket: at(70) },
            ],
            opening: { size: 0.1 },
          }),
        ).toBe(Infinity);
        const { latestRest: _pending, ...landed } = reserved;
        for (const entry of [reserved, landed]) {
          for (const farthest of [record(side, at(70)), {}]) {
            expect(decide(book(entry, farthest), marketOpening(0.1))).toMatchObject({
              kind: 'refuse',
              reason: 'beyondLastStop',
            });
          }
        }
      });

      it(`${side}: review B B1: a closer stop-limit edit beside an unheard fill raises the venue no more`, () => {
        // No position, max loss 5.9: a whole stop-limit at 88 limited at 80, a whole stop at 85, sized stops for 0.5 at 92,
        // at 86 (limited at 83) and at 85, and a reserved stopless buy for 0.5 at 91.5 that may have filled unheard at 92.
        // Moving the stop-limit to 93.5 lets it close that held lot at 80 before the sized stop at 92 can: the venue goes
        // 5.79 → 6.04 (short 5.81 → 6.06), and the gate allowed it
        const stops = (moved: number) => [
          { id: 'full2', price: moved, size: 'whole' as const, limit: at(80) },
          { id: 'full1', price: at(85), size: 'whole' as const },
          { id: 's92', price: at(92), size: 0.5 },
          { id: 's86', price: at(86), size: 0.5, limit: at(83) },
          { id: 's85', price: at(85), size: 0.5 },
        ];
        const reserved = { id: 'reserved', price: at(91.5), size: 0.5, worst: at(92) };
        const venue = (moved: number) => venueTruth({ stops: stops(moved), reserved: [reserved] });
        const before = venue(at(88));
        expect(before).toBeCloseTo(isLong ? 5.79 : 5.807, 2);
        expect(venue(at(93.5))).toBeCloseTo(isLong ? 6.043 : 6.057, 2);
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 5.9 },
          orders: stopOrders(stops(at(88))),
          extraEntries: [
            {
              side: entrySide,
              price: at(91.5),
              nativeSize: 0.5,
              marketFilled: false,
              stop: null,
              worstFill: { price: at(92), marketFilled: false },
            },
          ],
          farthestBrackets: record(side, at(60)),
        });
        expect(readEnforcedRiskVenueFloor(book, side)).toBeLessThanOrEqual(before + 1e-9);
        const edit = { orderId: 'full2', fromPrice: at(88), toPrice: at(93.5), reduceOnly: true };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') expect(venue(decision.price)).toBeLessThanOrEqual(Math.max(5.9, before) + 1e-6);
        }
      });

      it(`${side}: review B B2: older terms that fill before a sized stop-limit price the opening at that limit`, () => {
        // No position, max loss 20: a whole stop at 88, a sized stop for 2 at 90 limited at 84, and a reserved stopless
        // buy for 1 at 90 whose older terms rest at 88.5. At its own terms it fills at 90 before the sized stop there,
        // which closes it and a 1 opening at 84: 22.27 past 20. The gate walked it at 88.5 only and fitted the opening
        const stops = [
          { id: 'whole', price: at(88), size: 'whole' as const },
          { id: 'sized', price: at(90), size: 2, limit: at(84) },
        ];
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          orders: stopOrders(stops),
          extraEntries: [
            { side: entrySide, price: at(90), nativeSize: 1, marketFilled: false, stop: null, latestRest: at(88.5) },
          ],
          farthestBrackets: record(side, at(60)),
        });
        const venue = (opening: number) =>
          venueTruth({
            stops,
            reserved: [{ id: 'reserved', price: at(90), size: 1, rest: at(88.5) }],
            opening: { size: opening },
          });
        expect(venue(1)).toBeCloseTo(isLong ? 22.27 : 22.29, 1);
        admitsWithin(book, 1, 20, venue);
      });

      it(`${side}: review B B2: an unheard fill held from the start prices a capped opening at the stop-limit's limit`, () => {
        // No position, max loss 1: a whole stop-limit at 89 limited at 83, sized stops for 1 at 84.5 and for 2 at 85, and
        // a reserved stopless buy for 0.1 at 85 that may have filled unheard at 88.5. Held, it and the opening both close
        // at 83: a 0.2 opening capped to 0.034 reached 1.141
        const stops = [
          { id: 'whole', price: at(89), size: 'whole' as const, limit: at(83) },
          { id: 'sized1', price: at(84.5), size: 1 },
          { id: 'sized2', price: at(85), size: 2 },
        ];
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 1 },
          orders: stopOrders(stops),
          extraEntries: [
            {
              side: entrySide,
              price: at(85),
              nativeSize: 0.1,
              marketFilled: false,
              stop: null,
              worstFill: { price: at(88.5), marketFilled: false },
            },
          ],
          farthestBrackets: record(side, at(60)),
        });
        const venue = (opening: number) =>
          venueTruth({
            stops,
            reserved: [{ id: 'reserved', price: at(85), size: 0.1, worst: at(88.5) }],
            opening: { size: opening },
          });
        expect(venue(0.034)).toBeCloseTo(isLong ? 1.141 : 1.141, 1);
        admitsWithin(book, 0.2, 1, venue);
      });

      it(`${side}: a stop edit beside reservations at several terms and a full tie group decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // the round-6 perf book (a full tie group beside forty buys) with three reservations that each stand at more than
        // one set of terms: every world the count walks is a whole walk with its ties, so the bound is the same 500 ms
        const orders: Order[] = [stopOrder(side, at(95), 0, { id: 'full' }), stopOrder(side, at(80), 0, { id: 'far' })];
        for (let i = 0; i < 7; i++) {
          orders.push(stopOrder(side, at(94), 0.05, { id: `t${i}`, extra: { conditionalOrderPrice: at(93 - i) } }));
        }
        orders.push(limitEntry(side, at(94), 0.1, { id: 'tie', stopLoss: at(85) }));
        orders.push(stopOrder(side, at(92.25), 0.2, { id: 'sized', extra: { conditionalOrderPrice: at(70) } }));
        for (let i = 0; i < 40; i++) {
          orders.push(
            limitEntry(side, at(i === 39 ? 80.01 : 93.5 - i * 0.3), 0.02, {
              id: `m${i}`,
              ...(i % 2 === 0 ? { stopLoss: at(81 - (i % 5)) } : {}),
            }),
          );
        }
        const reservedTerms = [
          { id: 'r1', shape: 'unheard', price: at(92.5), size: 0.3, worst: at(99.5) },
          { id: 'r2', shape: 'older', price: at(91.5), size: 0.2, rest: at(93.75), worst: at(93.75), bracket: at(84) },
          {
            id: 'r3',
            shape: 'pending',
            price: at(90.5),
            size: 0.2,
            rest: at(88),
            bracket: at(82),
            restBracket: at(78),
          },
        ] as const;
        for (const entries of [40, 8]) {
          const book = {
            ...enforcedRiskBook({
              market,
              maxLoss: { kind: 'amount', value: 10 },
              referencePrice: 100,
              positions: [openPosition(side, 1, 100, market)],
              orders: orders.filter((order) => !order.id.startsWith('m') || Number(order.id.slice(1)) < entries),
              extraEntries: reservedTerms.flatMap((r) => reservedEntries(r, entrySide, isLong)),
              farthestBrackets: record(side, at(70)),
            }),
            bracketStopOf: (order: Order) =>
              order.id.startsWith('m') && Number(order.id.slice(1)) % 2 === 1 ? null : undefined,
          };
          for (const edit of [
            { orderId: 'far', fromPrice: at(80), toPrice: at(96), reduceOnly: true },
            { orderId: 'full', fromPrice: at(95), toPrice: at(90), reduceOnly: true },
            { orderId: 'far', fromPrice: at(80), toPrice: at(75), reduceOnly: true },
            { orderId: 'sized', fromPrice: at(92.25), toPrice: at(96.5), reduceOnly: true },
          ]) {
            for (const mode of ['snap', 'refuse'] as const) {
              withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
            }
          }
          withinDragFrame(book, (counted) => decide(counted, marketOpening(0.01)));
        }
      });

      it(`${side}: half of an unheard fill held can lose more than all of it or none`, () => {
        // No position: a stop-limit for 0.5 at 99 limited at 50, whole stops at 95 and 60, and a reserved stopless buy for
        // 1 at 85 that may have filled unheard at 100.5. Held whole, the stop at 95 closes the half the stop-limit leaves
        // (28.0); resting whole, the stop at 60 closes it all (25.1). Half held, the stop-limit closes it at 50, the stop
        // at 95 fires on nothing, and the other half fills at 85 for the stop at 60 (37.8)
        const stops = [
          { id: 'limited', price: at(99), size: 0.5, limit: at(50) },
          { id: 'near', price: at(95), size: 'whole' as const },
          { id: 'far', price: at(60), size: 'whole' as const },
        ];
        const reserved = { id: 'reserved', price: at(85), size: 1, worst: at(100.5) };
        const venue = venueTruth({ stops, reserved: [reserved] });
        const walked = (unheard: number) =>
          walkVenue({
            isLong,
            fee: 0.0005,
            buffer: 0.0005,
            held: unheard > 0 ? [{ id: 'unheard', price: at(100.5), size: unheard }] : [],
            closed: 0.0005 * unheard * at(100.5),
            stops: [
              { price: at(99), size: 0.5, exit: at(50) },
              { price: at(95), size: 'whole', exit: exitAt(at(95)) },
              { price: at(60), size: 'whole', exit: exitAt(at(60)) },
            ],
            entries: unheard < 1 ? [{ id: 'reserved', price: at(85), size: 1 - unheard }] : [],
            mode: 'perOrder',
          }).loss;
        expect(walked(0.5)).toBeGreaterThan(Math.max(walked(0), walked(1)) + 5);
        expect(venue).toBeCloseTo(walked(0.5), 9);
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 30 },
          orders: stopOrders(stops),
          extraEntries: [
            {
              side: entrySide,
              price: at(85),
              nativeSize: 1,
              marketFilled: false,
              stop: null,
              worstFill: { price: at(100.5), marketFilled: false },
            },
          ],
          farthestBrackets: record(side, at(60)),
        });
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeGreaterThanOrEqual(venue - 1e-6);
        expect(decide(book, marketOpening(0.01)).kind).toBe('refuse');
      });
    }

    describe('re-verdict B: round-6 books the count read finite beside an unbounded venue, each entry read at one set of terms', () => {
      // `R6_FLOOR`-shaped books (no position, about a market of 100) at seeds 8,100,001 and 1,000,001, as generated, and
      // each mirrored to the other side. The venue is unbounded in each; the count must read it so, and after any stop
      // edit it admits must still read the venue after it (TEAL-504)
      type Stop6 = {
        readonly id: string;
        readonly price: number;
        readonly size: number | 'whole';
        readonly limit?: number;
      };
      type Entry6 = {
        readonly id: string;
        readonly price: number;
        readonly size: number;
        readonly bracket: number | 'none' | 'unread';
        readonly worst?: number;
        readonly rest?: number;
      };
      type Book6 = {
        readonly name: string;
        readonly isLong: boolean;
        readonly maxLoss: number;
        readonly stops: readonly Stop6[];
        readonly entries: readonly Entry6[];
      };
      const generated: Book6[] = [
        {
          name: 'seed 8100001 run 1575',
          isLong: true,
          maxLoss: 1,
          stops: [
            { id: 'full2', price: 94, size: 'whole' },
            { id: 'full1', price: 87, size: 'whole' },
            { id: 'sized2', price: 93.5, size: 1, limit: 86.5 },
            { id: 'sized1', price: 98, size: 1 },
          ],
          entries: [
            { id: 'e3', price: 91.5, size: 1, bracket: 'unread' },
            { id: 'e2', price: 93.5, size: 1, bracket: 79.75 },
            { id: 'e1', price: 97.5, size: 0.1, bracket: 'none' },
          ],
        },
        {
          name: 'seed 8100001 run 4213',
          isLong: false,
          maxLoss: 5,
          stops: [
            { id: 'full2', price: 116, size: 'whole' },
            { id: 'full1', price: 109, size: 'whole' },
            { id: 'sized1', price: 112, size: 1 },
          ],
          entries: [
            { id: 'e2', price: 112.5, size: 0.1, bracket: 'unread' },
            { id: 'e1', price: 109, size: 0.5, bracket: 'unread' },
          ],
        },
        {
          name: 'seed 1000001 run 210',
          isLong: false,
          maxLoss: 5,
          stops: [
            { id: 'full2', price: 116, size: 'whole' },
            { id: 'full1', price: 109, size: 'whole' },
            { id: 'sized1', price: 110.5, size: 1 },
          ],
          entries: [
            { id: 'e3', price: 110.5, size: 0.1, bracket: 135.25 },
            { id: 'e2', price: 114.5, size: 1, bracket: 'none' },
            { id: 'e1', price: 105.5, size: 0.5, bracket: 130.25 },
          ],
        },
        {
          name: 'seed 1000001 run 14977',
          isLong: false,
          maxLoss: 20,
          stops: [
            { id: 'full2', price: 115, size: 'whole', limit: 119 },
            { id: 'full1', price: 112, size: 'whole' },
            { id: 'sized2', price: 110.5, size: 1, limit: 118.5 },
            { id: 'sized1', price: 110.5, size: 1, limit: 111.5 },
          ],
          entries: [
            { id: 'e2', price: 110.5, size: 0.1, bracket: 'unread', rest: 113 },
            { id: 'e1', price: 110.5, size: 0.5, bracket: 'none' },
          ],
        },
        {
          name: 'seed 1000001 run 18213',
          isLong: false,
          maxLoss: 5,
          stops: [
            { id: 'full2', price: 105, size: 'whole', limit: 111 },
            { id: 'full1', price: 111, size: 'whole' },
            { id: 'sized2', price: 104.5, size: 1, limit: 109.5 },
            { id: 'sized1', price: 103.5, size: 2 },
          ],
          entries: [
            { id: 'e2', price: 104.5, size: 0.1, bracket: 117.25, rest: 105 },
            { id: 'e1', price: 105, size: 0.1, bracket: 'unread' },
          ],
        },
        {
          name: 'seed 1000001 run 27479',
          isLong: true,
          maxLoss: 50,
          stops: [
            { id: 'full2', price: 95, size: 'whole' },
            { id: 'full1', price: 85, size: 'whole' },
            { id: 'sized1', price: 96, size: 1, limit: 89 },
          ],
          entries: [
            { id: 'e2', price: 98.5, size: 0.1, bracket: 60.75, rest: 95 },
            { id: 'e1', price: 87.5, size: 0.1, bracket: 'none' },
          ],
        },
        {
          name: 'seed 1000001 run 31071',
          isLong: false,
          maxLoss: 1,
          stops: [
            { id: 'full2', price: 115, size: 'whole' },
            { id: 'full1', price: 115, size: 'whole' },
            { id: 'sized1', price: 102, size: 2, limit: 108 },
          ],
          entries: [
            { id: 'e3', price: 102, size: 0.5, bracket: 137.25 },
            { id: 'e2', price: 109.5, size: 0.5, bracket: 'unread' },
            { id: 'e1', price: 119.5, size: 0.1, bracket: 'unread', rest: 123 },
          ],
        },
      ];
      const flip = (price: number) => 200 - price;
      const mirrored = (b: Book6): Book6 => ({
        ...b,
        isLong: !b.isLong,
        stops: b.stops.map((s) => ({
          ...s,
          price: flip(s.price),
          ...(s.limit === undefined ? {} : { limit: flip(s.limit) }),
        })),
        entries: b.entries.map((e) => ({
          ...e,
          price: flip(e.price),
          ...(typeof e.bracket === 'number' ? { bracket: flip(e.bracket) } : {}),
          ...(e.worst === undefined ? {} : { worst: flip(e.worst) }),
          ...(e.rest === undefined ? {} : { rest: flip(e.rest) }),
        })),
      });
      const sideOf = (b: Book6) => (b.isLong ? LONG : SHORT);
      const recordOf = (b: Book6) => (b.isLong ? 60 : 140);
      const bookOf = (b: Book6) => {
        const extras = b.entries.filter((e) => e.worst !== undefined || e.rest !== undefined);
        const rows = b.entries.filter((e) => !extras.includes(e));
        return {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: b.maxLoss },
            orders: [
              ...b.stops.map((s) =>
                stopOrder(sideOf(b), s.price, s.size === 'whole' ? 0 : s.size, {
                  id: s.id,
                  ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
                }),
              ),
              ...rows.map((e) =>
                limitEntry(sideOf(b), e.price, e.size, {
                  id: e.id,
                  ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
                }),
              ),
            ],
            extraEntries: extras.map((e): EnforcedRiskWorkingEntry => ({
              id: e.id,
              side: b.isLong ? OrderSide.Buy : OrderSide.Sell,
              price: e.price,
              nativeSize: e.size,
              marketFilled: false,
              ...(typeof e.bracket === 'number'
                ? { stop: e.bracket }
                : e.bracket === 'none'
                  ? { stop: null }
                  : { bracketUnread: true as const }),
              ...(e.worst === undefined ? {} : { worstFill: { price: e.worst, marketFilled: false } }),
              ...(e.rest === undefined ? {} : { latestRest: e.rest }),
            })),
            farthestBrackets: record(sideOf(b), recordOf(b)),
          }),
          bracketStopOf: (order: Order) =>
            rows.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
        };
      };
      /** The round-6 venue truth, each entry also split half and half between two of its sets of terms. */
      const truthOf = (b: Book6) => {
        const after = (x: number, y: number) => (b.isLong ? x < y : x > y);
        const exitAt = (price: number) => price * (b.isLong ? 1 - 0.0005 : 1 + 0.0005);
        const live = b.stops
          .filter((s) => !(s.limit !== undefined && after(s.price, s.limit)))
          .map((s) => ({
            price: s.price,
            size: s.size,
            exit: s.limit !== undefined && after(s.limit, exitAt(s.price)) ? s.limit : exitAt(s.price),
          }));
        const options = b.entries.map((e) =>
          reservationWorlds({
            id: e.id,
            shape: 'older',
            price: e.price,
            size: e.size,
            ...(e.worst === undefined ? {} : { worst: e.worst }),
            ...(e.rest === undefined ? {} : { rest: e.rest }),
          }).flatMap((part) =>
            (e.bracket === 'unread'
              ? [undefined, recordOf(b)]
              : [typeof e.bracket === 'number' ? e.bracket : undefined]
            ).map((bracket): VenuePart => ({
              entries: part.entries.map((entry) => (bracket === undefined ? entry : { ...entry, bracket })),
              lots: part.lots,
              brackets: bracket === undefined ? [] : part.lots.map((lot) => ({ price: bracket, size: lot.size })),
            })),
          ),
        );
        let combos: VenuePart[][] = [[]];
        for (const option of options) combos = combos.flatMap((chosen) => option.map((part) => [...chosen, part]));
        let worst = 0;
        for (const chosen of combos) {
          const lots = chosen.flatMap((part) => part.lots);
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong: b.isLong,
                fee: 0.0005,
                buffer: 0.0005,
                held: lots,
                closed: lots.reduce((total, lot) => total + 0.0005 * lot.size * lot.price, 0),
                stops: live,
                brackets: chosen.flatMap((part) => part.brackets),
                entries: chosen.flatMap((part) => part.entries),
                mode,
                dropOnFlat,
              });
              worst = Math.max(worst, walked.loss);
              if (worst === Infinity) return worst;
            }
          }
        }
        return worst;
      };
      for (const book of generated.flatMap((b) => [b, mirrored(b)])) {
        it(`${book.name}, ${sideOf(book)}`, () => {
          const side = sideOf(book);
          expect(truthOf(book)).toBe(Infinity);
          expect(readEnforcedRiskBudget(bookOf(book), side)?.committedLoss).toBe(Infinity);
          const away = (price: number, by: number) => price + (book.isLong ? by : -by);
          for (const stop of book.stops) {
            for (const by of [-3, -2, -1, -0.5, 0.5, 1, 2, 3]) {
              const toPrice = away(stop.price, by);
              if (!(book.isLong ? toPrice < 99.5 : toPrice > 100.5)) continue;
              for (const mode of ['refuse', 'snap'] as const) {
                const edit = {
                  orderId: stop.id,
                  fromPrice: stop.price,
                  toPrice,
                  fromNativeSize: stop.size,
                  toNativeSize: stop.size,
                  reduceOnly: true,
                };
                const decision = decideStopEdit(bookOf(book), side, edit, mode);
                if (decision.kind === 'refuse') continue;
                const moved = {
                  ...book,
                  stops: book.stops.map((s) =>
                    s === stop ? { ...s, price: decision.kind === 'snap' ? decision.price : toPrice } : s,
                  ),
                };
                const counted = readEnforcedRiskBudget(bookOf(moved), side)?.committedLoss as number;
                const truth = truthOf(moved);
                if (truth === Infinity ? counted !== Infinity : counted < truth - 1e-6) {
                  throw new Error(
                    `${JSON.stringify(edit)} (${decision.kind}): the gate counts ${counted}, true ${truth}`,
                  );
                }
              }
            }
          }
        });
      }

      describe('re-verdict A B1: books whose worlds ran past the search, each held below the market', () => {
        // A reserved entry held from the start below the market fills on the profit side of the stops that close it: the
        // bound past `MAX_TERM_WORLDS` held it in full at its worst fill, and that gain offset real loss. Repro 1 counted
        // 15.013 against a venue of 18.854 (wholly at its older terms 85.53, 0.3 closes at 35.5 and 0.5 at 78); repro 2
        // counted 2.918 against about 5.6, and each of its reservations alone read more than both together
        const finite: Book6[] = [
          {
            name: 'repro 1',
            isLong: true,
            maxLoss: 17,
            stops: [
              { id: 'full2', price: 77, size: 'whole' },
              { id: 'full1', price: 78, size: 'whole' },
              { id: 'sized1', price: 92.125, size: 0.35, limit: 73.5 },
              { id: 'sized2', price: 98.125, size: 1.05 },
              { id: 'sized3', price: 83.375, size: 0.3, limit: 35.5 },
            ],
            entries: [{ id: 'r1', price: 81.0625, size: 0.8, bracket: 'none', rest: 85.53125, worst: 85.53125 }],
          },
          {
            name: 'repro 2',
            isLong: true,
            maxLoss: 5,
            stops: [
              { id: 'full2', price: 78, size: 'whole' },
              { id: 'full1', price: 87, size: 'whole' },
              { id: 'sized1', price: 89.125, size: 0.95 },
              { id: 'sized2', price: 96.125, size: 0.1, limit: 59.5 },
              { id: 'sized3', price: 94.375, size: 0.25 },
            ],
            entries: [
              { id: 'r1', price: 79.5625, size: 1, bracket: 'none', worst: 79.59375 },
              { id: 'r2', price: 93.625, size: 0.15, bracket: 'none', worst: 97.03125 },
            ],
          },
          {
            // half filled unheard at 90 and half resting at 87 loses about 20.5; the bound took a gain on the held half
            // at 98. Five small reservations make 64 whole placements, past the budget before any split is walked
            name: 'review thread on the bound',
            isLong: true,
            maxLoss: 20,
            stops: [
              { id: 'sized1', price: 99, size: 0.5, limit: 50 },
              { id: 'full1', price: 98, size: 'whole' },
              { id: 'full2', price: 86, size: 'whole' },
            ],
            entries: [
              { id: 'r1', price: 87, size: 1, bracket: 'none', worst: 90 },
              ...[91, 92, 93, 94, 95].map((price, i): Entry6 => ({
                id: `s${i + 1}`,
                price,
                size: 0.001,
                bracket: 'none',
                worst: price + 0.5,
              })),
            ],
          },
        ];
        for (const book of finite.flatMap((b) => [b, mirrored(b)])) {
          it(`${book.name}, ${sideOf(book)}`, () => {
            const side = sideOf(book);
            const truth = truthOf(book);
            expect(truth).toBeGreaterThan(book.maxLoss);
            expect(truth).toBeLessThan(Infinity);
            expect(readEnforcedRiskBudget(bookOf(book), side)?.committedLoss).toBeGreaterThanOrEqual(truth - 1e-6);
            const opening = book.isLong ? marketBuy(100, 0.05) : marketSell(100, 0.05);
            expect(decide(bookOf(book), opening).kind).toBe('refuse');
          });
        }

        it('property: a reservation held below the market beside sized stops and far limits counts no less than the venue', () => {
          // Repro 1's shape at random: flat, two whole stops, three sized ones (some limited far past their trigger) and
          // one or two stopless reservations that may have filled unheard below the market or rest at older terms. A
          // single entry with three places past a few sized stops walks more than `MAX_TERM_WORLDS` worlds, so some
          // books end in the bound past it
          const RUNS = Number(process.env.B1_HELD_RUNS ?? 400);
          const SEED = Number(process.env.B1_HELD_SEED ?? 9_100_001);
          let checked = 0;
          for (let run = 0; run < RUNS; run++) {
            const random = seededRandom(run + SEED);
            const pick = (n: number) => Math.floor(random() * n);
            const eighth = (from: number, span: number) => from + pick(span * 8) / 8;
            const stops: Stop6[] = [
              { id: 'full2', price: eighth(76, 4), size: 'whole' },
              { id: 'full1', price: eighth(78, 10), size: 'whole' },
              ...[1, 2, 3].map((i): Stop6 => ({
                id: `sized${i}`,
                price: eighth(82, 17),
                size: (1 + pick(21)) * 0.05,
                ...(random() < 0.4 ? { limit: eighth(30, 45) } : {}),
              })),
            ];
            const entries: Entry6[] = Array.from({ length: 1 + pick(2) }, (_, i) => {
              const price = eighth(79, 18);
              const worst = random() < 0.8 ? Math.min(99.5, price + pick(40) / 8) : undefined;
              // older terms worse than its own carry their fill as `worstFill` (`withReservations`); better ones rest later
              const rest = random() < 0.6 ? (worst ?? Math.max(60, price - pick(40) / 8)) : undefined;
              return {
                id: `r${i + 1}`,
                price,
                size: (1 + pick(20)) * 0.05,
                bracket: 'none',
                ...(worst === undefined ? {} : { worst }),
                ...(rest === undefined ? {} : { rest }),
              };
            });
            const long: Book6 = { name: `run ${run}`, isLong: true, maxLoss: 50, stops, entries };
            for (const book of [long, mirrored(long)]) {
              const truth = truthOf(book);
              const counted = readEnforcedRiskBudget(bookOf(book), sideOf(book))?.committedLoss as number;
              if (truth === Infinity ? counted !== Infinity : counted < truth - 1e-6) {
                throw new Error(`${book.name}, ${sideOf(book)}: the gate counts ${counted}, true ${truth}`);
              }
              if (Number.isFinite(truth)) checked++;
            }
          }
          expect(checked).toBeGreaterThan(RUNS / 2);
        }, 120_000);
      });
    });
  });

  describe('TEAL-491 review: fills in part and the order of fills at once', () => {
    // no fee and no buffer, long or short about a market of 100
    const feeless = { ...market, takerFee: 0 };
    for (const { side } of sides) {
      const isLong = side === LONG;
      const at = (x: number) => (isLong ? x : 200 - x);
      const send = (size: number, attachedStop: number) =>
        isLong ? marketBuy(100, size, { attachedStop }) : marketSell(100, size, { attachedStop });
      const inFlight = (nativeSize: number, stop: number) => ({
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        price: 100,
        nativeSize,
        marketFilled: true,
        stop,
      });
      /** The venue's worst over every mode and drop, each set of brackets in place from the start in every order. */
      const venue = (
        held: readonly VenueLot[],
        stops: readonly VenueStop[],
        brackets: readonly { price: number; size: number }[],
        entries: readonly VenueEntry[] = [],
      ) => {
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++)
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
            for (const order of orderings(brackets))
              for (const dropOnFlat of [false, 'brackets', 'all'] as const)
                worst = Math.max(
                  worst,
                  walkVenue({
                    isLong,
                    fee: 0,
                    buffer: 0,
                    held,
                    stops,
                    brackets: order,
                    entries: entries.filter((_, i) => mask & (1 << i)),
                    mode,
                    dropOnFlat,
                  }).loss,
                );
        return worst;
      };

      it(`${side}: only position-scoped stops drop on flat, including partial sized-stop replacement`, () => {
        const world = {
          isLong,
          fee: 0,
          buffer: 0,
          held: [
            { size: 1, price: 100, id: 'held' },
            { size: 1, price: 100, id: 'opening' },
          ],
          stops: [
            { price: at(70), size: 'whole' as const, exit: at(70) },
            { price: at(95), size: 2, exit: at(95) },
            { price: at(80), size: 1, exit: at(80) },
          ],
          brackets: [{ price: at(70), size: 1 }],
          entries: [{ id: 'bare', price: at(90), size: 1 }],
          dropOnFlat: 'brackets' as const,
        };
        expect(
          ['perOrder', 'wholeStops', 'everyStop'].map(
            (mode) => walkVenue({ ...world, mode: mode as 'perOrder' | 'wholeStops' | 'everyStop' }).loss,
          ),
        ).toEqual([20, 20, 80]);
        expect(walkVenue({ ...world, mode: 'wholeStops', mixed: true }).loss).toBe(Infinity);
        expect(walkVenue({ ...world, mode: 'wholeStops', dropOnFlat: 'all' }).loss).toBe(20);
      });

      it(`${side}: the oracle prices tied terminal stops by their worst exit while preserving stranded IDs`, () => {
        const world = walkVenue({
          isLong,
          fee: 0,
          buffer: 0,
          held: [100, 110, 120].map((price, i) => ({ size: 1, price: at(price), id: `held${i}` })),
          stops: [
            { price: at(95), size: 0.5, exit: at(80) },
            { price: at(95), size: 1, exit: at(70) },
          ],
          entries: [],
          mode: 'perOrder',
        });
        expect(world.loss).toBe(Infinity);
        expect(world.closed).toBe(45);
        expect([...world.stranded].sort()).toEqual(['held1', 'held2']);
      });

      it(`${side}: the oracle keeps the existing cutoff for distinct dust lots`, () => {
        for (const partial of [undefined, 0.001]) {
          const world = { isLong, fee: 0, buffer: 0, stops: [], entries: [], mode: 'perOrder' as const, partial };
          const distinct = walkVenue({ ...world, held: ['a', 'b'].map((id) => ({ id, price: 100, size: 7.5e-10 })) });
          expect(distinct.loss).toBe(0);
          expect([...distinct.stranded]).toEqual([]);
          const same = walkVenue({ ...world, held: ['a', 'a'].map((id) => ({ id, price: 100, size: 7.5e-10 })) });
          expect(same.loss).toBe(0);
          expect([...same.stranded]).toEqual([]);
        }
      });

      it(`${side}: the oracle compares a terminal loss bound in the original quantity units`, () => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const world = {
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [{ price: at(90), size: 'whole' as const, exit: at(90) }],
          entries: [{ id: 'entry', price: at(95), size: 1, bracket: at(70) }],
          mode: 'wholeStops' as const,
          mixed: true,
          partial: 0.001,
        };
        // The first one-lot Full world loses 30.025; the complete fill loses 55, past the bound of 40.
        expect(walkVenue(world).loss).toBeCloseTo(55, 9);
        expect(walkVenue({ ...world, lossOnly: true, lossLimit: 40 }).loss).toBeGreaterThan(40);
      });

      it(`${side}: opening run 80 remains bounded when standalone and Partial stops survive a flat`, () => {
        const shortPrice = (price: number) => (isLong ? 200 - price : price);
        const reservation: Reservation504 = {
          id: 'r1',
          shape: 'unheard',
          price: shortPrice(133),
          size: 1,
          worst: shortPrice(129),
          bracket: shortPrice(138),
        };
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 2, 100, market)],
            orders: [
              stopOrder(side, shortPrice(133), 0),
              stopOrder(side, shortPrice(115), 0),
              limitEntry(side, shortPrice(116), 0.5, { id: 'e1' }),
            ],
            farthestBrackets: record(side, shortPrice(138)),
            extraEntries: reservedEntries(reservation, isLong ? OrderSide.Buy : OrderSide.Sell, isLong),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? null : undefined),
        };
        // Master and the revised gate both admit this control; cancelling its standalone/Partial stops was spurious.
        const decision = decide(book, isLong ? marketBuy(100, 1) : marketSell(100, 1));
        expect(decision.kind).toBe('fits');
        if (decision.kind !== 'fits') return;
        let loss = 0;
        const fill = 100 * (isLong ? 1 + 0.0005 : 1 - 0.0005);
        for (const terms of reservationWorlds(reservation))
          for (const opened of [0.001, 0.5, 1])
            for (const kept of [false, true])
              for (const dropOnFlat of [false, 'brackets', 'all'] as const)
                loss = Math.max(
                  loss,
                  walkVenue({
                    isLong,
                    fee: 0.0005,
                    buffer: 0.0005,
                    held: [
                      { size: 2, price: 100, id: 'held' },
                      ...terms.lots,
                      { size: opened, price: fill, id: 'opening' },
                    ],
                    closed: 0.0005 * (opened * fill + terms.lots.reduce((sum, lot) => sum + lot.size * lot.price, 0)),
                    stops: [133, 115].map((price) => ({
                      price: shortPrice(price),
                      size: 'whole' as const,
                      exit: shortPrice(price) * (isLong ? 0.9995 : 1.0005),
                    })),
                    brackets: terms.brackets,
                    entries: [...terms.entries, ...(kept ? [{ id: 'e1', price: shortPrice(116), size: 0.5 }] : [])],
                    mode: 'wholeStops',
                    mixed: true,
                    partial: 0.001,
                    dropOnFlat,
                  }).loss,
                );
        expect(loss).toBeLessThanOrEqual(300);
        if (!isLong) expect(decision.committedLoss).toBeCloseTo(134.81463, 8);
      });

      it(`${side}: edit run 1250 counts a partial resting fill flattened before a stopless entry`, () => {
        const price = (value: number) => (isLong ? value : 120_000 - value);
        const world = {
          isLong,
          fee: 0.0005,
          buffer: 0.0005,
          held: [{ size: 0.02, price: 60_000, id: 'held' }],
          stops: [
            { price: price(59_925), size: 'whole' as const, exit: price(59_925) * (isLong ? 0.9995 : 1.0005) },
            { price: price(58_090), size: 'whole' as const, exit: price(58_090) * (isLong ? 0.9995 : 1.0005) },
            { price: price(58_990), size: 0.014, exit: price(58_990) * (isLong ? 0.9995 : 1.0005) },
          ],
          entries: [
            { id: 'bracketed', price: price(59_090), size: 0.02, bracket: price(58_190) },
            { id: 'stopless', price: price(58_840), size: 0.01 },
          ],
          mode: 'wholeStops' as const,
          dropOnFlat: 'all' as const,
        };
        expect(walkVenue(world).loss).toBeLessThan(100);
        expect(walkVenue({ ...world, partial: 0.001 }).loss).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            positions: [openPosition(side, 0.02, 60_000)],
            orders: [
              stopOrder(side, price(59_925), 0),
              stopOrder(side, price(58_090), 0),
              stopOrder(side, price(58_990), 0.014),
              limitEntry(side, price(59_090), 0.02, { id: 'bracketed', stopLoss: price(58_190) }),
              limitEntry(side, price(58_840), 0.01, { id: 'stopless' }),
            ],
            farthestBrackets: record(side, price(58_190)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'stopless' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        expect(decide(book, isLong ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001)).kind).toBe('refuse');
      });

      it(`${side}: edit run 1292 includes a Full bracket beside only sized venue stops`, () => {
        const price = (value: number) => (isLong ? 120_000 - value : value);
        const stops = [
          { price: price(60_520), size: 0.014, exit: price(62_709) },
          { price: price(61_040.75), size: 0.036, exit: price(61_743.75) },
          { price: price(61_089.75), size: 0.021, exit: price(61_599.75) },
        ];
        const world = {
          isLong,
          fee: 0.0005,
          buffer: 0.0005,
          held: [{ size: 0.024, price: 60_000, id: 'held' }],
          stops,
          entries: [
            { id: 'e1', price: price(60_520), size: 0.021, bracket: price(61_417.25) },
            { id: 'e2', price: price(61_040.75), size: 0.015 },
          ],
          mode: 'wholeStops' as const,
          dropOnFlat: 'all' as const,
        };
        expect(Number.isFinite(walkVenue(world).loss)).toBe(true);
        expect(Number.isFinite(walkVenue({ ...world, mode: 'everyStop' }).loss)).toBe(true);
        expect(walkVenue({ ...world, mixed: true }).loss).toBe(Infinity);
        const book = enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 200 },
          positions: [openPosition(side, 0.024, 60_000)],
          orders: [
            ...stops.map((stop) =>
              stopOrder(side, stop.price, stop.size, { extra: { conditionalOrderPrice: stop.exit } }),
            ),
            limitEntry(side, price(60_520), 0.021, { id: 'e1', stopLoss: price(61_417.25) }),
            limitEntry(side, price(61_040.75), 0.015, { id: 'e2' }),
          ],
          farthestBrackets: record(side, price(61_417.25)),
        });
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        expect(decide(book, isLong ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001)).kind).toBe('refuse');
      });

      it(`${side}: TEAL-528 bounds position-stop cancellation past the term-world limit`, () => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const stops = [
          { price: at(94), size: 0.5, exit: at(94), position: true as const },
          { price: at(86), size: 1.5, exit: at(86), position: true as const },
          { price: at(58), size: 1.5, exit: at(58), position: true as const },
          { price: at(68), size: 2, exit: at(10) },
          { price: at(52), size: 2, exit: at(52) },
        ];
        const entries = [
          { price: 93.2, latestRest: 65.2, nativeSize: 1 },
          { price: 98.2, latestRest: 83.2, nativeSize: 0.2 },
          ...Array.from({ length: 4 }, () => ({ price: 75.4, latestRest: 75.2, nativeSize: 0.001 })),
        ].map((entry, i) => ({
          ...entry,
          id: `terms-${i}`,
          price: at(entry.price),
          latestRest: at(entry.latestRest),
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          marketFilled: false,
          stop: null,
        }));
        const book = enforcedRiskBook({
          market: { ...market, takerFee: 0 },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 80 },
          positions: [openPosition(side, 0.5, 100)],
          orders: stops.map((stop) =>
            stopOrder(side, stop.price, stop.size, {
              extra: {
                conditionalOrderPrice: stop.exit,
                stopScope: stop.position ? OrderStopScope.Position : OrderStopScope.Standalone,
              },
            }),
          ),
          extraEntries: entries,
        });
        const pathLoss = walkVenue({
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 0.5, price: 100, id: 'held' }],
          stops,
          entries: entries.map((entry, i) => ({
            id: entry.id,
            price: i === 0 ? entry.price : entry.latestRest,
            size: entry.nativeSize,
          })),
          mode: 'perOrder',
          dropOnFlat: 'all',
        }).loss;
        // The first stop closes the held lot; the surviving stop-limit closes every later fill.
        const closedLoss = 0.5 * (100 - 94) + (93.2 - 10) + 0.2 * (83.2 - 10) + 0.004 * (75.2 - 10);
        expect(pathLoss).toBeCloseTo(closedLoss, 8);
        expect(pathLoss).toBeCloseTo(101.1008, 8);
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeGreaterThanOrEqual(pathLoss - 1e-8);
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        const candidate = isLong ? marketBuy(100, 0.001) : marketSell(100, 0.001);
        expect(decide(book, candidate).kind).toBe('refuse');
        expect(maxLossStopPrice(book, side, book.orders[1].id)).toBeNull();

        const standalone = {
          ...book,
          orders: book.orders.map((order) => ({
            ...order,
            extra: { ...order.extra, stopScope: OrderStopScope.Standalone },
          })),
        };
        expect(readEnforcedRiskBudget(standalone, side)?.committedLoss).toBeCloseTo(66.0032, 8);
        expect(decide(standalone, candidate).kind).toBe('fits');

        // Only the first entry has alternate terms: every world fits within the search limit.
        const exhaustive = {
          ...book,
          policy: { ...book.policy, maxLoss: { kind: 'amount' as const, value: 200 } },
          extraEntries: entries.map((entry, i) =>
            i === 0 ? entry : { ...entry, price: entry.latestRest, latestRest: undefined },
          ),
        };
        const counted = readEnforcedRiskBudget(exhaustive, side)?.committedLoss as number;
        expect(counted).toBeGreaterThanOrEqual(pathLoss - 1e-8);
        expect(counted).toBeLessThan(Infinity);
        expect(decide(exhaustive, candidate).kind).toBe('fits');
      });

      it.each([
        { mode: 'Full', scope: OrderStopScope.Position, size: 0 },
        { mode: 'Partial', scope: OrderStopScope.Position, size: 1 },
        { mode: 'standalone', scope: OrderStopScope.Standalone, size: 0 },
      ] as const)(`${side}: TEAL-528 respects $mode stop cancellation on flat`, ({ scope, size }) => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const world = {
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [
            {
              price: at(80),
              size: size === 0 ? ('whole' as const) : size,
              exit: at(80),
              ...(scope === 'position' ? { position: true as const } : {}),
            },
            { price: at(95), size: 1, exit: at(95) },
          ],
          entries: [{ id: 'bare', price: at(90), size: 1 }],
          mode: 'perOrder' as const,
          dropOnFlat: 'all' as const,
        };
        const afterLoss = walkVenue(world).loss;
        expect(afterLoss).toBe(scope === 'position' ? Infinity : 15);
        expect(walkVenue({ ...world, dropOnFlat: false }).loss).toBe(afterLoss);
        const book = {
          ...enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 1, 100)],
            orders: [
              stopOrder(side, at(80), size, { id: 'full', extra: { stopScope: scope } }),
              stopOrder(side, at(85), 1, { id: 'sized', extra: { stopScope: OrderStopScope.Standalone } }),
              limitEntry(side, at(90), 1, { id: 'bare' }),
            ],
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const decision = decideStopEdit(
          book,
          side,
          {
            orderId: 'sized',
            fromPrice: at(85),
            toPrice: at(95),
            fromNativeSize: 1,
            toNativeSize: 1,
            reduceOnly: true,
          },
          'refuse',
        );
        // Position-linked Full80 and Partial80 disappear on flat; standalone80 survives to close bare90.
        expect(decision.kind).toBe(scope === 'position' ? 'refuse' : 'allow');
        if (decision.kind === 'allow') expect(afterLoss).toBeLessThanOrEqual(100);
        const after = {
          ...book,
          orders: book.orders.map((order) => (order.id === 'sized' ? { ...order, price: at(95) } : order)),
        };
        expect(readEnforcedRiskBudget(after, side)?.committedLoss).toBe(afterLoss);
        const flat = { ...after, positions: [], orders: after.orders.filter((order) => order.id !== 'sized') };
        expect(readEnforcedRiskBudget(flat, side)?.committedLoss).toBe(scope === 'position' ? Infinity : 10);
      });

      it(`${side}: TEAL-528 a normalized Partial stop keeps its sized coverage`, () => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const book = enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 2, 100)],
          // Bybit closeOnTrigger=true normalizes to reduceOnly=true and close=false for Partial.
          orders: [stopOrder(side, at(80), 1, { close: false, extra: { stopScope: OrderStopScope.Position } })],
        });
        const candidate = isLong ? marketBuy(100, 1) : marketSell(100, 1);
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        expect(decide(book, candidate).kind).toBe('refuse');
        const whole = {
          ...book,
          orders: [stopOrder(side, at(80), 0, { close: true, extra: { stopScope: OrderStopScope.Position } })],
        };
        expect(readEnforcedRiskBudget(whole, side)?.committedLoss).toBe(40);
        expect(decide(whole, candidate)).toMatchObject({ kind: 'fits', committedLoss: 60 });
        const covered = {
          ...book,
          orders: [
            stopOrder(side, at(95), 1, { close: false, extra: { stopScope: OrderStopScope.Position } }),
            stopOrder(side, at(80), 0, { close: true, extra: { stopScope: OrderStopScope.Position } }),
            limitEntry(side, at(90), 1, { id: 'bare' }),
          ],
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(covered, side)?.committedLoss).toBe(35);
        expect(decide(covered, candidate)).toMatchObject({ kind: 'fits', committedLoss: 55 });
      });

      it.each([OrderStopScope.Position, OrderStopScope.Standalone] as const)(
        `${side}: TEAL-528 flat %s stop cannot inherit hypothetical market size`,
        (scope) => {
          const at = (value: number) => (isLong ? value : 200 - value);
          const book = enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [],
            orders: [stopOrder(side, at(80), 0, { extra: { stopScope: scope } })],
          });
          const candidate = isLong ? marketBuy(100, 1) : marketSell(100, 1);
          const positionScoped = scope === OrderStopScope.Position;
          expect(readEnforcedRiskBudget(book, side)?.stopState).toBe(positionScoped ? 'none' : 'fully');
          expect(decide(book, candidate).kind).toBe(positionScoped ? 'refuse' : 'fits');
          const reserved = withReservations(
            book,
            reserveSend(NO_RESERVATIONS, {
              sendId: 'market',
              clientIds: ['market'],
              account: 'scope-account',
              symbol: 'BTCUSDT',
              side: candidate.side,
              leg: 'net',
              price: 100,
              nativeSize: 1,
              marketFilled: true,
              bracketStop: null,
            }),
            'scope-account',
            'BTCUSDT',
          );
          expect(readEnforcedRiskBudget(reserved, side)?.committedLoss).toBe(positionScoped ? Infinity : 20);
          expect(decide(reserved, candidate).kind).toBe(positionScoped ? 'refuse' : 'fits');
          const held = { ...book, positions: [openPosition(side, 1, 100)] };
          expect(decide(held, candidate)).toMatchObject({ kind: 'fits', committedLoss: 40 });
        },
      );

      it.each([90, 97])(
        `${side}: a Full bracket needs its establishing fill before a sized flatten (entry %s)`,
        (entry) => {
          const at = (value: number) => (isLong ? value : 200 - value);
          const world = {
            isLong,
            fee: 0,
            buffer: 0,
            held: [{ size: 1, price: 100, id: 'held' }],
            stops: [95, 80].map((price) => ({ price: at(price), size: 1, exit: at(price) })),
            entries: [
              { id: 'bracketed', price: at(entry), size: 1, bracket: at(70) },
              { id: 'unread', price: at(entry === 90 ? 85 : 90), size: 1 },
            ],
            mode: 'wholeStops' as const,
            partial: 0.001,
            dropOnFlat: 'all' as const,
          };
          expect(Number.isFinite(walkVenue(world).loss)).toBe(true);
          const book = enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: 0 },
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 1, 100)],
            orders: [
              ...world.stops.map((stop) => stopOrder(side, stop.price, stop.size)),
              limitEntry(side, at(entry), 1, { id: 'bracketed', stopLoss: at(70) }),
              limitEntry(side, world.entries[1].price, 1, { id: 'unread' }),
            ],
            farthestBrackets: record(side, at(70)),
          });
          const budget = readEnforcedRiskBudget(book, side);
          expect(budget?.entriesBeyondLastStop).toBe(0);
          // At 97 the per-order walk already reads partial protection on master; neither control invents a new flat.
          if (entry === 90) expect(budget?.committedLoss).toBe(65);
        },
      );

      it.each([1.2, 1.5, 1.9])(`${side}: an opening protected only at full fill refuses (sized stop %s)`, (sized) => {
        // long 1 @ 100, a sized stop for 1.5 at 98, a whole stop at 90 and a stopless buy for 1 at 95, max loss 100. A
        // market buy for 1 stopped at 90 that fills wholly leaves 0.5 open past the sized stop, which its stop closes
        // with the buy. Filled 0.5, its stop replaces the whole stop and the sized stop flattens the trade: the stop
        // goes with the position and the buy fills with nothing to close it
        const book = {
          ...enforcedRiskBook({
            market: feeless,
            bufferBps: 0,
            maxLoss: { kind: 'amount', value: 100 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, feeless)],
            orders: [
              stopOrder(side, at(98), sized, { id: 'sized' }),
              stopOrder(side, at(90), 0, { id: 'whole' }),
              limitEntry(side, at(95), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(90)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const filled = (size: number) =>
          venue(
            [
              { size: 1, price: 100, id: 'held' },
              { size, price: 100, id: 'opening' },
            ],
            [
              { price: at(98), size: sized, exit: at(98) },
              { price: at(90), size: 'whole', exit: at(90) },
            ],
            [{ price: at(90), size }],
            [{ id: 'bare', price: at(95), size: 1 }],
          );
        // the control: the whole fill alone stays within the max loss, which is all the listing priced
        expect(filled(1)).toBeCloseTo(25, 9);
        expect(filled(Math.min(0.5, sized - 1))).toBe(Infinity);
        expect(filled(0.001)).toBe(Infinity);
        expect(decide(book, send(1, at(90)))).toMatchObject({ kind: 'refuse' });
      });

      it(`${side}: opening legs count toward the venue listing's entry bound`, () => {
        const book = enforcedRiskBook({
          market: feeless,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100, feeless)],
          orders: [stopOrder(side, at(90), 0)],
        });
        const decision = decide(book, {
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          legs: Array.from({ length: 11 }, () => ({ price: 100, nativeSize: 1, marketFilled: true })),
        });
        expect(decision).toMatchObject({ kind: 'cap', availableSize: 1 });
      });

      it(`${side}: an opening beside a send in flight is priced in either order of the two`, () => {
        // long 1 @ 100 stopped at 90, a market buy for 1 in flight stopped at 80, max loss 45: a market buy for 1 stopped
        // at 95. In the order the reservations list them, its stop replaces the other's and the venue loses 25 at most.
        // Executed first, the buy in flight's stop at 80 governs all three lots: 60
        const book = enforcedRiskBook({
          market: feeless,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 45 },
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, feeless)],
          orders: [stopOrder(side, at(90), 0, { id: 'whole' })],
          extraEntries: [inFlight(1, at(80))],
          farthestBrackets: record(side, at(80)),
        });
        const stops = [{ price: at(90), size: 'whole' as const, exit: at(90) }];
        const atOnce = (size: number, pending: number) => [
          { size: 1, price: 100, id: 'held' },
          ...(pending > 0 ? [{ size: pending, price: 100, id: 'pending' }] : []),
          { size, price: 100, id: 'opening' },
        ];
        const listedOrder = (size: number) => {
          let worst = 0;
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
            for (const dropOnFlat of [false, 'brackets', 'all'] as const)
              worst = Math.max(
                worst,
                walkVenue({
                  isLong,
                  fee: 0,
                  buffer: 0,
                  held: atOnce(size, 1),
                  stops,
                  brackets: [
                    { price: at(80), size: 1 },
                    { price: at(95), size },
                  ],
                  entries: [],
                  mode,
                  dropOnFlat,
                }).loss,
              );
          return worst;
        };
        const anyOrder = (size: number) =>
          Math.max(
            venue(atOnce(size, 0), stops, [{ price: at(95), size }]),
            ...[1, 0.5, 0.001].map((pending) =>
              venue(atOnce(size, pending), stops, [
                { price: at(80), size: pending },
                { price: at(95), size },
              ]),
            ),
          );
        // the control: in the reservations' order alone it looks within the max loss
        expect(listedOrder(1)).toBeCloseTo(25, 9);
        expect(anyOrder(1)).toBeCloseTo(60, 9);
        expect(
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: atOnce(1, 1),
            stops,
            brackets: [
              { price: at(80), size: 1 },
              { price: at(95), size: 1 },
            ],
            entries: [],
            mode: 'wholeStops',
            mixed: true,
            allBracketOrders: true,
          }).loss,
        ).toBeCloseTo(60, 9);
        const decision = decide(book, send(1, at(95)));
        expect(decision.kind).not.toBe('fits');
        if (decision.kind === 'cap') {
          expect(decision.availableSize).toBeLessThanOrEqual(0.25 + 1e-9);
          expect(anyOrder(decision.availableSize)).toBeLessThanOrEqual(45 + 1e-9);
        } else {
          expect(decision.kind).toBe('refuse');
        }
      });

      it(`${side}: a stop edit beside two sends in flight is held to either order of the two`, () => {
        // long 1 @ 100, a whole stop at 90, a sized stop for 1 at 92, market buys for 1 in flight stopped at 80 and at 95,
        // max loss 45. Where each buy's stop replaces the whole stops, moving the sized stop to 85 changes nothing while
        // the stop at 95 governs (15), the order the reservations list them in. Where the buy stopped at 80 executes
        // last, its stop governs every lot beside the sized stop: that world goes from 48 to 55
        const book = enforcedRiskBook({
          market: feeless,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 45 },
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, feeless)],
          orders: [stopOrder(side, at(90), 0, { id: 'whole' }), stopOrder(side, at(92), 1, { id: 'sized' })],
          extraEntries: [inFlight(1, at(80)), inFlight(1, at(95))],
          farthestBrackets: record(side, at(80)),
        });
        const replacing = (sized: number, last: number) =>
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: [
              { size: 1, price: 100, id: 'held' },
              { size: 1, price: 100, id: 'a' },
              { size: 1, price: 100, id: 'b' },
            ],
            stops: [
              { price: at(90), size: 'whole', exit: at(90) },
              { price: at(sized), size: 1, exit: at(sized) },
            ],
            brackets: [
              { price: at(175 - last), size: 1 },
              { price: at(last), size: 1 },
            ],
            entries: [],
            mode: 'wholeStops',
          }).loss;
        expect([replacing(92, 95), replacing(85, 95)]).toEqual([expect.closeTo(15, 9), expect.closeTo(15, 9)]);
        expect([replacing(92, 80), replacing(85, 80)]).toEqual([expect.closeTo(48, 9), expect.closeTo(55, 9)]);
        const edit = { orderId: 'sized', fromPrice: at(92), toPrice: at(85), reduceOnly: true };
        expect(decideStopEdit(book, side, edit, 'refuse')).toMatchObject({ kind: 'refuse' });
        const snapped = decideStopEdit(book, side, edit, 'snap');
        expect(snapped.kind).not.toBe('allow');
        if (snapped.kind === 'snap') {
          expect(replacing(isLong ? snapped.price : 200 - snapped.price, 80)).toBeLessThanOrEqual(48 + 1e-9);
        }
      });

      describe(`${side}: review A of #4223, at the default fee and buffer, max loss 100`, () => {
        const near = (x: number) => (isLong ? x : 120_000 - x);
        const BUFFER = 0.0005;
        const fill = 60_000 * (isLong ? 1 + BUFFER : 1 - BUFFER);
        const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
        const sendAt = (size: number, attachedStop: number) =>
          isLong ? marketBuy(60_000, size, { attachedStop }) : marketSell(60_000, size, { attachedStop });
        /** Every venue world, each bracket on its own scope, in every order, every fill whole or in part. */
        const worstOf = (
          held: readonly VenueLot[],
          stops: readonly VenueStop[],
          brackets: readonly { price: number; size: number }[],
          entries: readonly VenueEntry[],
        ) => {
          let worst = 0;
          for (let mask = 0; mask < 1 << entries.length; mask++)
            for (const mode of ['wholeStops'] as const)
              for (const order of orderings(brackets))
                for (const dropOnFlat of [false, 'brackets', 'all'] as const)
                  worst = Math.max(
                    worst,
                    walkVenue({
                      isLong,
                      fee: 0.0005,
                      buffer: BUFFER,
                      held,
                      closed: held.reduce(
                        (total, lot) => total + (lot.id === 'held' ? 0 : 0.0005 * lot.size * lot.price),
                        0,
                      ),
                      stops,
                      brackets: order,
                      entries: entries.filter((_, i) => mask & (1 << i)),
                      mode,
                      dropOnFlat,
                      partial: 0.001,
                      mixed: true,
                    }).loss,
                  );
          return worst;
        };

        it.each([
          { held: 0.02, pending: 0.05, opening: 0.1, far: 57_000, own: 59_900, minimumLoss: 500 },
          { held: 0.05, pending: 0.05, opening: 0.05, far: 58_000, own: 59_800, minimumLoss: 300 },
          { held: 0.01, pending: 0.1, opening: 0.1, far: 55_000, own: 59_950, minimumLoss: 1_000 },
        ])(
          'B1: the last in-flight bracket governs every lot ($held / $pending / $opening)',
          ({ held, pending, opening, far, own, minimumLoss }) => {
            const book = enforcedRiskBook({
              maxLoss: { kind: 'amount', value: 100 },
              positions: [openPosition(side, held, 60_000)],
              orders: [stopOrder(side, near(59_500), 0, { id: 'whole' })],
              extraEntries: [{ ...inFlight(pending, near(far)), price: 60_000 }],
              farthestBrackets: record(side, near(far)),
            });
            const lots = (size: number) => [
              { size: held, price: 60_000, id: 'held' },
              { size: pending, price: fill, id: 'pending' },
              { size, price: fill, id: 'opening' },
            ];
            const whole = [{ price: near(59_500), size: 'whole' as const, exit: exitAt(near(59_500)) }];
            const brackets = (size: number) => [
              { price: near(far), size: pending },
              { price: near(own), size },
            ];
            expect(worstOf(lots(opening), whole, brackets(opening), [])).toBeGreaterThan(minimumLoss);
            const decision = decide(book, sendAt(opening, near(own)));
            expect(decision.kind).not.toBe('fits');
            if (decision.kind === 'cap') {
              expect(
                worstOf(lots(decision.availableSize), whole, brackets(decision.availableSize), []),
              ).toBeLessThanOrEqual(100 + 1e-6);
            }
          },
        );

        it('B1: the original two-send stop-edit reproduction stays refused', () => {
          const book = enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.01, 60_000)],
            orders: [
              stopOrder(side, near(59_200), 0.06, { id: 'S0' }),
              stopOrder(side, near(59_400), 0.04, { id: 'S1' }),
              limitEntry(side, near(58_500), 0.03, { stopLoss: near(58_300) }),
            ],
            extraEntries: [
              { ...inFlight(0.03, near(57_600)), price: 60_000 },
              { ...inFlight(0.05, near(59_900)), price: 60_000 },
            ],
            farthestBrackets: record(side, near(57_600)),
          });
          expect(
            decideStopEdit(
              book,
              side,
              { orderId: 'S1', fromPrice: near(59_400), toPrice: near(58_600), reduceOnly: true },
              'refuse',
            ),
          ).toMatchObject({ kind: 'refuse' });
        });

        it('B3: the original mixed-scope stop-edit reproduction stays refused', () => {
          const book = enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.04, 60_000)],
            orders: [
              stopOrder(side, near(59_200), 0, { id: 'W0' }),
              stopOrder(side, near(58_400), 0),
              stopOrder(side, near(58_600), 0.04),
              limitEntry(side, near(58_600), 0.02, { stopLoss: near(58_200) }),
            ],
            extraEntries: [{ ...inFlight(0.04, near(59_700)), price: 60_000 }],
            farthestBrackets: record(side, near(58_200)),
          });
          expect(
            decideStopEdit(
              book,
              side,
              { orderId: 'W0', fromPrice: near(59_200), toPrice: near(57_500), reduceOnly: true },
              'refuse',
            ),
          ).toMatchObject({ kind: 'refuse' });
        });

        it('B3: an opening and a resting buy may scope their stops differently', () => {
          // long 0.03 @ 60,000, a whole stop at 58,700, a sized stop for 0.06 at 58,900 and a buy for 0.03 at 59,000
          // stopped at 57,900: a market buy of 0.04 stopped at 59,300 fit at a listed worst of 91.17. With the opening's
          // stop closing its own size and the resting buy's replacing the whole stop, the venue loses 133.13
          const book = enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.03, 60_000)],
            orders: [
              stopOrder(side, near(58_700), 0, { id: 'whole' }),
              stopOrder(side, near(58_900), 0.06, { id: 'sized' }),
              limitEntry(side, near(59_000), 0.03, { id: 'buy', stopLoss: near(57_900) }),
            ],
            farthestBrackets: record(side, near(57_900)),
          });
          const stops = [
            { price: near(58_700), size: 'whole' as const, exit: exitAt(near(58_700)) },
            { price: near(58_900), size: 0.06, exit: exitAt(near(58_900)) },
          ];
          const world = (size: number) =>
            worstOf(
              [
                { size: 0.03, price: 60_000, id: 'held' },
                { size, price: fill, id: 'opening' },
              ],
              stops,
              [{ price: near(59_300), size }],
              [{ id: 'buy', price: near(59_000), size: 0.03, bracket: near(57_900) }],
            );
          expect(world(0.04)).toBeGreaterThan(130);
          const decision = decide(book, sendAt(0.04, near(59_300)));
          expect(decision.kind).not.toBe('fits');
          if (decision.kind === 'cap') expect(world(decision.availableSize)).toBeLessThanOrEqual(100 + 1e-6);
        });
      });
    }
  });

  it('TEAL-526: the accepted close-by-stop beside an unheard fill remains admitted', () => {
    const book = enforcedRiskBook({
      maxLoss: { kind: 'amount', value: 50 },
      positions: [openPosition(SHORT, 0.039, 60_000)],
      orders: [
        stopOrder(SHORT, 60_972, 0.012, { id: 'full', extra: { conditionalOrderPrice: 63_717 } }),
        stopOrder(SHORT, 60_487.75, 0.033, { id: 'sized' }),
        limitEntry(SHORT, 60_972, 0.014, { id: 'e1', stopLoss: 62_082.25 }),
      ],
      extraEntries: reservedEntries(
        {
          id: 'r1',
          shape: 'unheard',
          price: 60_241.5,
          size: 0.029,
          bracket: 61_721.25,
          worst: 59_970,
        },
        OrderSide.Sell,
        false,
      ),
      farthestBrackets: { short: 62_082.25 },
    });
    expect(
      decideStopEdit(
        book,
        SHORT,
        {
          orderId: 'sized',
          fromPrice: 60_487.75,
          toPrice: 59_876.75,
          fromNativeSize: 0.033,
          toNativeSize: 'whole',
          reduceOnly: true,
        },
        'refuse',
      ),
    ).toMatchObject({ kind: 'allow' });
  });

  it('property: a wrong-side stop-limit moved closer across its own limit is refused only where the venue gets worse (TEAL-493)', () => {
    // An open position (long or short) with a whole market stop `far`, a stop-limit `near` (whole or sized) whose limit
    // is on the wrong side of its trigger, so it protects nothing, and up to three resting entries, each with its own
    // bracket or known to carry none. The trader moves `near` closer, across its limit, which the edit keeps: it now exits there. A refusal is
    // true only where the venue, over every world `walkVenue` walks, would go past the larger of the max loss and its own
    // loss before, or leave an entry with nothing to close it; every edit admitted keeps the venue within that bound.
    const RUNS = Number(process.env.TEAL_493_RUNS ?? 1_500);
    const SEED = Number(process.env.TEAL_493_SEED ?? 4_930_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const stats = { allowed: 0, refused: 0, trueRefusals: 0, modelRefusals: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const MAX = [50, 100, 200][pick(3)];
      // long-space prices: stops on integers, entries on halves, brackets on three quarters
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const heldSize = (5 + pick(60)) * 0.001;
      const far = 57_000 + pick(1_000);
      const trigger = 58_000 + pick(1_500);
      const limit = trigger + 1 + pick(20);
      const nearSize = random() < 0.5 ? ('whole' as const) : (1 + pick(heldSize * 1_000 + 20)) * 0.001;
      const entries: { id: string; price: number; size: number; bracket?: number }[] = [];
      const taken = new Set<number>();
      for (let i = pick(4); i > 0; i--) {
        const price = 57_000 + pick(2_950) + 0.5;
        if (taken.has(price)) continue;
        taken.add(price);
        const bracket = 55_500 + pick(Math.floor(price) - 55_500) + 0.75;
        const size = (1 + pick(30)) * 0.001;
        entries.push({ id: `e${i}`, price: at(price), size, ...(random() < 0.5 ? { bracket: at(bracket) } : {}) });
      }
      const brackets = entries.flatMap((e) => (e.bracket === undefined ? [] : [e.bracket]));
      const book = {
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: MAX },
          positions: [openPosition(side, heldSize, 60_000, market)],
          orders: [
            stopOrder(side, at(trigger), nearSize === 'whole' ? 0 : nearSize, {
              id: 'near',
              reduceOnly: true,
              extra: { conditionalOrderPrice: at(limit) },
            }),
            stopOrder(side, at(far), 0, { id: 'far' }),
            ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
          ],
          farthestBrackets: isLong
            ? { long: Math.min(...brackets, at(far)) }
            : { short: Math.max(...brackets, at(far)) },
        }),
        // an entry with no stop loss is known to carry none; the others carry their row's
        bracketStopOf: (o: Order) => (o.stopLoss === undefined ? null : undefined),
      };
      const venue = (near: number | undefined) => {
        const stops: VenueStop[] = [{ price: at(far), size: 'whole', exit: exitAt(at(far)) }];
        if (near !== undefined) {
          const fill = exitAt(near);
          stops.push({ price: near, size: nearSize, exit: after(at(limit), fill) ? at(limit) : fill });
        }
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
            const walked = walkVenue({
              isLong,
              fee: FEE,
              buffer: BUFFER,
              held: [{ size: heldSize, price: 60_000, id: 'held' }],
              stops,
              entries: entries.filter((_, i) => mask & (1 << i)),
              mode: 'wholeStops',
              dropOnFlat,
              partial: 0.001,
              mixed: true,
            });
            worst = Math.max(worst, walked.loss);
          }
        }
        return worst;
      };
      const toPrice = at(Math.min(59_990, limit + 1 + pick(1_000)));
      const edit = { orderId: 'near', fromPrice: at(trigger), toPrice, reduceOnly: true };
      const decision = decideStopEdit(book, side, edit, 'refuse');
      // before the edit `near` rests past the market once fired and closes nothing
      const bound = Math.max(MAX, venue(undefined)) + 1e-5 * (1 + entries.length);
      const asked = venue(toPrice);
      const fail = (what: string) =>
        new Error(
          `run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, heldSize, far, trigger, limit, nearSize, entries, toPrice })}`,
        );
      if (decision.kind === 'allow') {
        stats.allowed++;
        if (asked > bound) throw fail(`admitted though the venue goes past ${bound} to ${asked}`);
        continue;
      }
      stats.refused++;
      if (asked > bound) {
        stats.trueRefusals++;
        continue;
      }
      // The gate's own model past its bound (round 5: the venue floor before, never the committed loss before), or
      // leaving an entry beyond the last stop (round 4: such an unbounded reading never passes): the walk's over-read or
      // Luke's rule, both fail-closed and outside this family. Within both, refusing is this family's over-refusal.
      const moved = { ...book, orders: book.orders.map((o) => (o.id === 'near' ? { ...o, price: toPrice } : o)) };
      const was = readEnforcedRiskBudget(book, side);
      const now = readEnforcedRiskBudget(moved, side);
      const floor = readEnforcedRiskVenueFloor(book, side) ?? -Infinity;
      const modelBound = Math.max(MAX, Math.min(floor, was?.committedLoss ?? Infinity)) + 1e-6;
      if (!was || !now || now.committedLoss > modelBound || now.entriesBeyondLastStop > 0) {
        stats.modelRefusals++;
        continue;
      }
      // TEAL-525 (PR #4291's merge): the budget reads the venue's listed worst, not the strict over-read that excused
      // these here. Where the budget reads the asked book past the max loss, the edit improves a trade already over
      // and still leaves it over, and the listing refuses it world by world, as master does (run 814: 96.45 → 76.83
      // past 50; seed 9,930,001 run 1,249: 377.85 → 220.09, refused beyondLastStop)
      const stillOver = now.committedLoss > MAX + 1e-6;
      if ((decision.reason === 'exceedsMaxLoss' || decision.reason === 'beyondLastStop') && stillOver) {
        stats.modelRefusals++;
        continue;
      }
      throw fail(`refused (${JSON.stringify(decision)}) though the venue goes ${venue(undefined)} → ${asked}`);
    }
    if (process.env.TEAL_493_RUNS) console.log({ seed: SEED, runs: RUNS, ...stats });
    expect(stats.allowed).toBeGreaterThan(RUNS / 2);
    expect(stats.refused).toBeGreaterThan(RUNS / 50);
  }, 300_000);

  it('property: a stop made smaller beside position-tied stops never strands an entry anew (TEAL-1089)', () => {
    // An open position (long or short), a stop `near` (whole or sized, some a stop-limit on either side of its limit) and
    // one or two more stops, each position-tied, standalone or of no known scope, beside up to three entries with their
    // own bracket or known to carry none. The trader makes `near` smaller, some moving it too. Whatever is admitted or
    // snapped keeps the venue, over every cancel and part fill, within the larger of the max loss and its loss before,
    // and leaves open no entry it did not leave open before. The gate of #4290 fails this at the default seed.
    // A refusal that names entries names them truly: with them the edit leaves size open at the venue, without them it passes and does not.
    const RUNS = Number(process.env.TEAL_1089_RUNS ?? 2_000);
    const SEED = Number(process.env.TEAL_1089_SEED ?? 1);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const stats = { admitted: 0, refused: 0, named: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const MAX = [50, 100, 200, 400][pick(4)];
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const held = (3 + pick(30)) * 0.001;
      type Stop = { id: string; price: number; size: number | 'whole'; scope?: OrderStopScope; limit?: number };
      const scope = () =>
        [undefined, OrderStopScope.Position, OrderStopScope.Position, OrderStopScope.Standalone][pick(4)];
      const lots = () => (1 + pick(held * 1_000 * 2)) * 0.001;
      const trigger = 58_000 + pick(1_800);
      const near: Stop = { id: 'near', price: at(trigger), size: random() < 0.5 ? 'whole' : lots(), scope: scope() };
      if (random() < 0.4) near.limit = at(trigger + pick(60) - 30);
      const stops = [near];
      for (let i = 1 + pick(2); i > 0; i--) {
        const price = at(56_500 + pick(3_300) + 0.25);
        stops.push({ id: `s${i}`, price, size: random() < 0.6 ? 'whole' : lots(), scope: scope() });
      }
      const entries: { id: string; price: number; size: number; bracket?: number }[] = [];
      for (let i = pick(4); i > 0; i--) {
        const price = 56_600 + pick(3_300) + 0.5;
        const size = (1 + pick(20)) * 0.001;
        const bracket = random() < 0.35 ? { bracket: at(price - 1 - pick(1_500) + 0.25) } : {};
        entries.push({ id: `e${i}`, price: at(price), size, ...bracket });
      }
      const book = {
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: MAX },
          positions: [openPosition(side, held, 60_000, market)],
          orders: [
            ...stops.map(({ id, price, size, scope: stopScope, limit }) =>
              stopOrder(side, price, size === 'whole' ? 0 : size, {
                id,
                reduceOnly: true,
                extra: {
                  ...(limit === undefined ? {} : { conditionalOrderPrice: limit }),
                  ...(stopScope === undefined ? {} : { stopScope }),
                },
              }),
            ),
            ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
          ],
        }),
        bracketStopOf: (o: Order) => (o.stopLoss === undefined ? null : undefined),
      };
      const most = Math.round((near.size === 'whole' ? held * 1.6 : near.size) * 1_000);
      if (most < 2) continue;
      const toNativeSize = (1 + pick(most - 1)) * 0.001;
      const toPrice = random() < 0.4 ? near.price : at(Math.min(59_990, trigger + pick(1_500) - 700));
      const venue = (price: number, size: number | 'whole', resting = entries) => {
        const live = stops.flatMap((stop): VenueStop[] => {
          const own = stop === near ? { ...stop, price, size } : stop;
          // a stop-limit left on the wrong side of its limit never fills
          if (own.limit !== undefined && after(own.price, own.limit)) return [];
          const fill = exitAt(own.price);
          const exit = own.limit !== undefined && after(own.limit, fill) ? own.limit : fill;
          const position = own.scope === OrderStopScope.Position ? { position: true as const } : {};
          return [{ price: own.price, size: own.size, exit, ...position }];
        });
        const walked = (['all', 'brackets', false] as const).map((dropOnFlat) =>
          walkVenue({
            isLong,
            fee: FEE,
            buffer: BUFFER,
            held: [{ size: held, price: 60_000, id: 'held' }],
            stops: live,
            entries: resting,
            mode: 'wholeStops',
            dropOnFlat,
            partial: 0.001,
            mixed: true,
            cancellable: true,
          }),
        );
        return {
          loss: Math.max(...walked.map(({ loss }) => loss)),
          stranded: new Set(walked.flatMap(({ stranded }) => [...stranded])),
        };
      };
      const edit = {
        orderId: 'near',
        fromPrice: near.price,
        toPrice,
        fromNativeSize: near.size,
        toNativeSize,
        reduceOnly: true,
      };
      const decision = decideStopEdit(book, side, edit, random() < 0.5 ? 'snap' : 'refuse');
      if (decision.kind === 'refuse') {
        stats.refused++;
        if (decision.reason !== 'beyondLastStop') continue;
        stats.named++;
        const named = (decision.unknownBracketEntries ?? []).map(({ orderId }) => orderId as string);
        const asked = venue(toPrice, toNativeSize).loss;
        const left = venue(
          toPrice,
          toNativeSize,
          entries.filter(({ id }) => !named.includes(id)),
        ).loss;
        const without = { ...book, orders: book.orders.filter(({ id }) => !named.includes(id)) };
        const cleared = decideStopEdit(without, side, edit, 'refuse');
        if (named.length === 0 || asked !== Infinity || left === Infinity || cleared.kind !== 'allow') {
          throw new Error(
            `run ${run}: ${JSON.stringify(edit)} names ${named}: the venue loses ${asked}, without them ${left} and ` +
              `${cleared.kind}: ${JSON.stringify({ isLong, MAX, held, stops, entries })}`,
          );
        }
        continue;
      }
      stats.admitted++;
      const before = venue(near.price, near.size);
      const now =
        decision.kind === 'snap'
          ? venue(decision.price, decision.nativeSize ?? toNativeSize)
          : venue(toPrice, toNativeSize);
      const fresh = [...now.stranded].filter((id) => !before.stranded.has(id));
      if (fresh.length > 0 || now.loss > Math.max(MAX, before.loss) + 1e-4) {
        throw new Error(
          `run ${run}: ${JSON.stringify(edit)} (${JSON.stringify(decision)}) takes the venue ${before.loss} → ${now.loss}, ` +
            `stranding ${fresh}: ${JSON.stringify({ isLong, MAX, held, stops, entries })}`,
        );
      }
    }
    // Small run overrides reproduce individual books; distribution coverage needs the broad sample.
    if (RUNS < 2_000) return;
    expect(stats.admitted).toBeGreaterThan(RUNS / 4);
    expect(stats.refused).toBeGreaterThan(RUNS / 4);
    expect(stats.named).toBeGreaterThan(RUNS / 200);
  }, 120_000);

  it('property: on simple books every stop edit refused is a true refusal and names a price that passes (round 5)', () => {
    // An open position (long or short) with one whole stop, a stop-market or a stop-limit with its limit at most 20
    // past its trigger, and up to three resting entries, each with its own bracket; no two events share a price. Only
    // books the gate counts within the max loss, as every one it let grow is. The trader moves the stop closer or
    // farther, or makes it smaller. A refusal is true only where the venue, over every world `walkVenue` walks (every
    // cancel set, bracket mode and order), would go past the larger of the max loss and its own loss before, or leave
    // an entry with nothing to close it; and every refusal names a price, or for a smaller stop a size, the gate admits.
    // Every refusal is true (TEAL-491: a few farther ones were not), and every edit admitted keeps the venue within the
    // larger of the max loss and its loss before.
    const RUNS = Number(process.env.R5_SIMPLE_RUNS ?? 2_000);
    const SEED = Number(process.env.R5_SIMPLE_SEED ?? 5_100_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const stats = {
      books: 0,
      skipped: 0,
      closer: 0,
      farther: 0,
      smaller: 0,
      allowed: 0,
      refused: 0,
      named: 0,
      fartherOverRefused: 0,
      comparisonOverRefused: 0,
      newlyAllowed: 0,
      admittedReadOver: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const MAX = [20, 50, 100][pick(3)];
      // long-space prices: the stop on integers, entries on halves, brackets on three quarters
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const heldSize = (5 + pick(60)) * 0.001;
      const trigger = 59_000 + pick(950);
      const limit = random() < 0.3 ? trigger - 1 - pick(20) : undefined;
      const entries: { id: string; price: number; size: number; bracket: number }[] = [];
      const taken = new Set<number>();
      for (let i = pick(4); i > 0; i--) {
        const price = 57_000 + pick(2_950) + 0.5;
        if (taken.has(price)) continue;
        taken.add(price);
        const bracket = 55_500 + pick(Math.floor(price) - 55_500) + 0.75;
        entries.push({ id: `e${i}`, price: at(price), size: (1 + pick(30)) * 0.001, bracket: at(bracket) });
      }
      const book = (price: number, size: number | 'whole') =>
        enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } },
          maxLoss: { kind: 'amount', value: MAX },
          positions: [
            openPosition(side, heldSize, 60_000, { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } }),
          ],
          orders: [
            stopOrder(side, price, size === 'whole' ? 0 : size, {
              id: 'stop',
              ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: at(limit) } }),
            }),
            ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
          ],
          farthestBrackets: isLong
            ? { long: Math.min(...entries.map((e) => e.bracket), at(trigger)) }
            : { short: Math.max(...entries.map((e) => e.bracket), at(trigger)) },
        });
      const venue = (price: number, size: number | 'whole') => {
        const fill = exitAt(after(price, at(60_000)) ? price : at(60_000));
        const exit = limit !== undefined && after(at(limit), fill) ? at(limit) : fill;
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const mode of ['wholeStops'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong,
                fee: FEE,
                buffer: BUFFER,
                held: [{ size: heldSize, price: 60_000, id: 'held' }],
                // a stop-limit left with its limit past its trigger never fills
                stops: limit !== undefined && after(price, at(limit)) ? [] : [{ price, size, exit }],
                entries: entries.filter((_, i) => mask & (1 << i)),
                mode,
                dropOnFlat,
                partial: 0.001,
                mixed: true,
              });
              worst = Math.max(worst, walked.loss);
            }
          }
        }
        return worst;
      };
      const from = at(trigger);
      const reading = (price: number, size: number | 'whole') =>
        readEnforcedRiskBudget(book(price, size), side)?.committedLoss ?? Infinity;
      const readBefore = reading(from, 'whole');
      if (readBefore > MAX + 1e-9) {
        stats.skipped++;
        continue;
      }
      stats.books++;
      const fail = (what: string) =>
        new Error(`run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, heldSize, trigger, limit, entries })}`);
      const tolerance = 1e-5 * (1 + entries.length);
      const before = venue(from, 'whole');
      // TEAL-525: the budget never reads below the venue's worst case
      if (readBefore < before - tolerance) throw fail(`the budget reads ${readBefore} below the venue's ${before}`);
      const roll = random();
      const kind = roll < 0.4 ? 'closer' : roll < 0.8 ? 'farther' : 'smaller';
      stats[kind]++;
      const toPrice =
        kind === 'closer'
          ? at(Math.min(59_990, trigger + 1 + pick(1_000)))
          : kind === 'farther'
            ? at(Math.max(55_000, trigger - 1 - pick(1_500)))
            : from;
      const toSize = kind === 'smaller' ? Math.max(1, Math.floor(heldSize * 1_000 * random())) * 0.001 : 'whole';
      const edit = {
        orderId: 'stop',
        fromPrice: from,
        toPrice,
        fromNativeSize: 'whole' as const,
        toNativeSize: toSize,
        reduceOnly: true,
      };
      const decision = decideStopEdit(book(from, 'whole'), side, edit, 'refuse');
      const original = comparison?.decideStopEdit(book(from, 'whole'), side, edit, 'refuse');
      if (original?.kind === 'allow' && decision.kind !== 'allow') throw fail('new refusal against comparison');
      if (original && original.kind !== 'allow' && decision.kind === 'allow') stats.newlyAllowed++;
      const asked = venue(toPrice, toSize);
      const readAsked = reading(toPrice, toSize);
      if (readAsked < asked - tolerance) throw fail(`the budget reads ${readAsked} below the venue's ${asked}`);
      if (original && original.kind !== 'allow' && asked <= Math.max(MAX, before) + tolerance) {
        stats.comparisonOverRefused++;
      }
      if (decision.kind === 'allow') {
        stats.allowed++;
        // TEAL-491: what it admits keeps the venue within the larger of the max loss and its loss before
        const admitted = asked;
        if (admitted > Math.max(MAX, before) + tolerance) {
          throw fail(`${JSON.stringify(edit)} admitted though the venue goes ${before} → ${admitted}`);
        }
        // TEAL-525: and the budget read right after it agrees, within the max loss
        if (readAsked > MAX + tolerance) {
          if (kind !== 'closer') throw fail(`${JSON.stringify(edit)} admitted, then read at ${readAsked}`);
          // a closer stop crossing no entry passes whatever the walk reads; counted, and none is seen (asserted below)
          stats.admittedReadOver++;
        }
        continue;
      }
      stats.refused++;
      if (!(asked > Math.max(MAX, before) + tolerance)) {
        // farther only, and only where the reading itself is over: the strict walk's over-read where the venue's
        // worlds cannot be listed (TEAL-491, TEAL-525). A refusal the reading does not back disagrees with it.
        if (kind !== 'farther' || !(readAsked > Math.max(MAX, readBefore) + tolerance)) {
          throw fail(
            `${JSON.stringify(edit)} refused (${JSON.stringify(decision)}) though the venue goes ${before} → ${asked}` +
              ` and the budget reads ${readBefore} → ${readAsked}`,
          );
        }
        stats.fartherOverRefused++;
      }
      if (decision.kind !== 'refuse') throw fail(`${JSON.stringify(edit)} snapped in refuse mode`);
      const admits = (price: number, size: number | 'whole') =>
        decideStopEdit(book(from, 'whole'), side, { ...edit, toPrice: price, toNativeSize: size }, 'refuse').kind ===
        'allow';
      const price = decision.message.match(/(?:is|stop within it is) (\d+(?:\.\d+)?)\./);
      const offered = price ? Number(price[1]) : null;
      const passes = offered !== null && (kind === 'smaller' ? admits(toPrice, offered) : admits(offered, toSize));
      if (!passes) throw fail(`${JSON.stringify(edit)} refused naming nothing that passes: ${decision.message}`);
      stats.named++;
    }
    if (process.env.R5_SIMPLE_RUNS) console.log({ seed: SEED, runs: RUNS, ...stats });
    expect(stats.books).toBeGreaterThan(RUNS / 5);
    expect(stats.refused).toBeGreaterThan(RUNS / 50);
    expect(stats.allowed).toBeGreaterThan(RUNS / 10);
    expect(stats.named).toBe(stats.refused);
    // Every farther refusal the venue does not justify is one the budget reads over too (TEAL-525: before it, books the
    // strict walk over-read were skipped here, and none was refused; seed 5,100,001 refuses 1 in 10,000 runs).
    expect(stats.fartherOverRefused).toBeLessThan(RUNS / 500);
    expect(stats.admittedReadOver).toBe(0);
  }, 900_000);

  it('property: a refused stop edit closer offers only what the gate admits (round 3b, long and short)', () => {
    // As TEAL-482 does for `restingNeedsStop`: long or short 1 @ 100 with a whole stop (a stop-limit on some runs, its
    // limit far below), on some runs a farther whole stop and a sized one, and up to three resting entries with their
    // own stop, none known, or one nobody can read, some at a stop's own price. The trader moves a stop closer or makes
    // the sized one larger. Every `beyondLastStop` or `exceedsMaxLoss` refusal offers at least one action, and each,
    // taken alone, lets the same edit through: cancelling the entries it names, the nearest price it names, or a stop
    // past the market. On some runs reservations stand at more than one set of terms (TEAL-504).
    const RUNS = Number(process.env.R3B_ADVICE_RUNS ?? 4_000);
    const SEED = Number(process.env.R3B_ADVICE_SEED ?? 3_300_001);
    const seen: Record<string, number> = {};
    let reservedRefused = 0;
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const side = random() < 0.5 ? LONG : SHORT;
      // prices are a long's; a short mirrors them about the 100 market
      const at = (x: number) => (side === LONG ? x : 200 - x);
      const fullAt = 80 + pick(15);
      const stops: Order[] = [
        stopOrder(side, at(fullAt), 0, {
          id: 'full',
          ...(random() < 0.4 ? { extra: { conditionalOrderPrice: at(fullAt - 1 - pick(15)) } } : {}),
        }),
      ];
      if (random() < 0.4) stops.push(stopOrder(side, at(60 + pick(20)), 0, { id: 'far' }));
      if (random() < 0.5) stops.push(stopOrder(side, at(85 + pick(13) + 0.5), [0.5, 1, 1.5][pick(3)], { id: 'sized' }));
      const stopless = new Set<string>();
      const entries: Order[] = [];
      for (let i = 1 + pick(3); i > 0; i--) {
        const price = random() < 0.25 ? stops[pick(stops.length)].price : at(78 + pick(20) + 0.25);
        const roll = random();
        if (roll < 0.4) stopless.add(`e${i}`);
        entries.push(
          limitEntry(side, price, [0.5, 1][pick(2)], {
            id: `e${i}`,
            ...(roll >= 0.4 && roll < 0.8 ? { stopLoss: at(60 + pick(18)) } : {}),
          }),
        );
      }
      // TEAL-504, from a stream of its own: reservations at more than one set of terms
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      const reserved: Reservation504[] = [];
      if (termsBook() < 0.3) {
        const bracketed = termsBook() < 0.5;
        reserved.push(
          reservation504(termsBook, 'r1', {
            at,
            own: 78 + Math.floor(termsBook() * 20) + 0.25,
            size: [0.5, 1][Math.floor(termsBook() * 2)],
            spread: 6,
            latest: 101,
            market: 100,
            bracketAt: bracketed ? (price) => at(60 + Math.floor(termsBook() * Math.max(1, price - 61))) : undefined,
          }),
        );
      }
      const book = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: [5, 10, 20, 40][pick(4)] },
          positions: [openPosition(side, 1, 100, market)],
          orders: [...stops, ...entries],
          extraEntries: reserved.flatMap((r) =>
            reservedEntries(r, side === LONG ? OrderSide.Buy : OrderSide.Sell, side === LONG),
          ),
          farthestBrackets: record(side, at(60)),
        }),
        bracketStopOf: (order: Order) => (stopless.has(order.id) ? null : undefined),
      };
      const target = stops[pick(stops.length)];
      const sized = target.id === 'sized';
      const larger = sized && random() < 0.3;
      const edit = {
        orderId: target.id,
        fromPrice: target.price,
        toPrice: larger
          ? target.price
          : at(Math.min(99.5, (side === LONG ? target.price : 200 - target.price) + 1 + pick(15))),
        ...(sized ? { fromNativeSize: target.amount, toNativeSize: larger ? target.amount + 1 : target.amount } : {}),
        reduceOnly: true,
      };
      const decision = decideStopEdit(book, side, edit, 'refuse');
      if (decision.kind !== 'refuse' || (decision.reason !== 'beyondLastStop' && decision.reason !== 'exceedsMaxLoss'))
        continue;
      let taken: string[];
      try {
        taken = followAdvice(book, side, edit, decision);
      } catch (error) {
        throw new Error(`run ${run}: ${JSON.stringify({ edit, reserved })}: ${(error as Error).message}`);
      }
      for (const action of taken) seen[action] = (seen[action] ?? 0) + 1;
      if (reserved.length > 0) reservedRefused++;
    }
    // every branch is reached, so the property has teeth on each
    expect(Object.keys(seen).sort()).toEqual(['cancel', 'cancelLate', 'nearest', 'pastMarket']);
    expect(reservedRefused).toBeGreaterThan(RUNS / 50);
  }, 900_000);

  it.skipIf(!process.env.R4_EDIT_RUNS)('property: stop edits beside resting entries and wrong-side stop-limits keep the venue within the max loss, and the gate never undercounts', { timeout: Math.max(900_000, Number(process.env.R4_EDIT_RUNS ?? 2_000) * 1_000), meta: { testBudget: { runsEnv: 'R4_EDIT_RUNS', reason: 'Opt-in exhaustive stop-edit venue-world enumeration.' } } }, () => {
    // An open position (long or short) with a whole-position stop, a stop-limit on some runs with its limit on either
    // side of its trigger; on some runs a farther whole stop (a ladder), a sized reduce-only stop, and a sized or whole
    // stop-limit with its limit on the wrong side. Up to three resting entries carry their own stop on their row, none
    // this app can read (priced at the record), or none at all (known). Some entries rest at a stop's own price, past
    // every stop, or both. The trader moves a whole or the sized stop closer (sometimes to an entry's own price) or
    // farther, or resizes the sized one, in snap or refuse mode; on some runs the sized stop shares a whole stop's
    // trigger, or the edit lands on another stop's. The venue truth walks price toward the stops, per order (each
    // entry's stop closes its own size) and whole position (each filled entry's stop replaces the position's whole
    // stops, or every stop); at each price the events there go in every order (round 4: a stop, an entry, another
    // stop); a fired stop is gone and a wrong-side stop-limit never fills, over every set of entries the trader may
    // cancel. A take profit
    // flattening first is not walked: an entry with no stop of its own is then unbounded whatever the stops (round 16).
    // Before and after every edit the gate counts at least the truth; an admitted edit leaves a bounded truth bounded,
    // and within the larger of the max loss and what the gate counted before it. A refused edit closer, or larger and
    // not farther, offers at least one action, and each it offers clears it (round 3b); a refused edit farther or smaller
    // offers a cancel, a price or a size only where it clears it (round 6). On some runs the side holds no position, its
    // whole and sized stops resting (round 6, review A B1); on others a market rider with no stop of its own is in flight,
    // which may never fill (round 6, review B). On some runs reservations stand at more than one set of terms
    // (TEAL-504): an unheard fill, older terms an unanswered or unaccepted amend may still rest at, each walked
    // cancelled, wholly at any of them or split half and half. Where every entry's stop is
    // known, an edit refused (or snapped) that in every venue world strands nothing that was not stranded already and
    // keeps what closes within the larger of the max loss and its loss before is an over-refusal: counted, under a
    // ceiling (TEAL-491). On some runs a stop moves past the market, where it fires at once (TEAL-495): the gate counts
    // at least the venue there or reads no budget, every edit beside it or moving it back is held to the venue like any
    // other, and a close by stop passes naming every entry left resting, which alone may raise the venue.
    // Previously 2_000 runs took 450 s in CI; four-seed coverage does not fit the 180 s default budget.
    // Opt in to the full sweep:
    // R4_EDIT_RUNS=2000 yarn workspace @tealstreet/script-api-core test-ci src/order/enforcedRisk.test.ts -t 'property: stop edits beside resting entries'
    const RUNS = Number(process.env.R4_EDIT_RUNS ?? 2_000);
    const SEED = Number(process.env.R4_EDIT_SEED ?? 2_100_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const tickMarket = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const stats = {
      comparison: {
        proposals: 0,
        newRefusals: {} as Record<string, number>,
        changedSnaps: {} as Record<string, number>,
        newlyAllowed: {} as Record<string, number>,
        baselineUndercounts: 0,
        baselineUnsafeEdits: 0,
      },
      closer: 0,
      closerRefusedBeyond: 0,
      closerRefusedLoss: 0,
      closerSnapped: 0,
      closerPastEntry: 0,
      closerAtEntry: 0,
      closerAllowedStranded: 0,
      ladder: 0,
      farther: 0,
      fartherAdmitted: 0,
      resized: 0,
      wrongSide: 0,
      wrongSideCloser: 0,
      unread: 0,
      knownNone: 0,
      ties: 0,
      stopTies: 0,
      ontoStop: 0,
      reducingJudged: 0,
      overRefused: 0,
      comparisonOverRefused: 0,
      comparisonOverRefusedSized: 0,
      comparisonOverRefusedFlat: 0,
      comparisonOverRefusedRider: 0,
      comparisonOverRefusedReserved: 0,
      comparisonOverRefusedStopLimit: 0,
      newlyAllowed: 0,
      overRefusedSized: 0,
      overRefusedFlat: 0,
      stopLimitLowering: 0,
      stopLimitLoweringJudged: 0,
      overRefusedStopLimit: 0,
      overRefusedRider: 0,
      sizedOnly: 0,
      flatSide: 0,
      riders: 0,
      movedPastMarket: 0,
      closedByStop: 0,
      closedByStopWarned: 0,
      closedByStopRaised: 0,
      teal526: 0,
      pastMarketCounted: 0,
      pastMarketUnpriced: 0,
      pastMarketEdits: 0,
      strictlyCloser: 0,
      strictlyCloserPastMarket: 0,
      strictlyCloserUnpriced: 0,
      strictlyCloserBesideEntries: 0,
      closerCrossingPastMarket: 0,
      closerCrossingPastMarketRefused: 0,
      fartherCancel: 0,
      fartherNamed: 0,
      venueChecked: 0,
      venueBeforeUnbounded: 0,
      reserved: 0,
      reservedAdmitted: 0,
      overRefusedReserved: 0,
      family491: 0,
      advice: {} as Record<string, number>,
      checks: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      let MAX = [20, 50, 100][pick(3)];
      // long-space prices map to the side: whole stops on integers, sized on quarters, entries on halves (or at a
      // stop's own price), brackets on three quarters
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const ls = at;
      /** `a` is reached after `b` as price walks toward the stops. */
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      let heldSize = (5 + pick(60)) * 0.001;
      type Stop = { id: string; price: number; size: number | 'whole'; limit?: number };
      const full: Stop = { id: 'full', price: at(59_000 + pick(900)), size: 'whole' };
      // its limit in long space: below the trigger is the right side, above it the wrong one
      if (random() < 0.3) full.limit = at(ls(full.price) + pick(80) - 60);
      const stops: Stop[] = [full];
      if (random() < 0.35) {
        stops.push({ id: 'far', price: at(57_000 + pick(1_800)), size: 'whole' });
        stats.ladder++;
      }
      if (random() < 0.5)
        stops.push({ id: 'sized', price: at(58_800 + pick(1_150) + 0.25), size: (1 + pick(40)) * 0.001 });
      if (random() < 0.3) {
        const trigger = 59_000 + pick(950);
        stops.push({
          id: 'wrong',
          price: at(trigger),
          size: random() < 0.5 ? 'whole' : (1 + pick(40)) * 0.001,
          limit: at(trigger + 1 + pick(30)),
        });
      }
      // stops at one trigger, from a stream of their own so the other books stay as they were (round 4)
      const shape = seededRandom((run + SEED) ^ 0x5bd1e995);
      const sized = stops.find((s) => s.id === 'sized');
      if (sized && shape() < 0.3) {
        const whole = stops.filter((s) => s.size === 'whole');
        sized.price = whole[Math.floor(shape() * whole.length)].price;
        stats.stopTies++;
      }
      // past the market a stop fires at once, and a limit beyond the market then rests unfilled (TEAL-495)
      const wrongSide = (s: Stop) =>
        s.limit !== undefined &&
        (after(s.price, s.limit) || (!after(s.price, at(60_000)) && after(at(60_000), s.limit)));
      if (stops.some(wrongSide)) stats.wrongSide++;
      type Entry = { id: string; price: number; size: number; bracket: number | 'unread' | 'none' };
      const entries: Entry[] = [];
      for (let i = pick(4); i > 0; i--) {
        const tie = random() < 0.2;
        const price = tie ? ls(stops[pick(stops.length)].price) : 56_500 + pick(3_499) + 0.5;
        if (tie) stats.ties++;
        const roll = random();
        entries.push({
          id: `e${i}`,
          price: at(price),
          size: (1 + pick(30)) * 0.001,
          bracket:
            roll < 0.45
              ? at(55_500 + pick(Math.max(1, Math.floor(price) - 55_500)) + 0.75)
              : roll < 0.75
                ? 'none'
                : 'unread',
        });
      }
      if (entries.some((e) => e.bracket === 'unread')) stats.unread++;
      if (entries.some((e) => e.bracket === 'none')) stats.knownNone++;
      // TEAL-491, from a stream of its own: the round-3b counterexample (#4183) shifted along the price, its first edit
      // moving the full stop to 59,800. The full stop then closes the trade, the bracketed buy fills and its stop
      // replaces both whole stops, the sized stop closes it and the bracket goes with the position, and the stopless buy
      // fills with nothing to close it: refused `beyondLastStop`, and cancelling the stopless buy lets it through
      const family = seededRandom((run + SEED) ^ 0x04910491);
      const teal491 = family() < 0.05;
      const shift = Math.floor(family() * 400) - 300;
      if (teal491) {
        MAX = 100;
        heldSize = 0.02;
        full.price = at(59_100 + shift);
        delete full.limit;
        stops.length = 0;
        stops.push(
          full,
          { id: 'far', price: at(58_300 + shift), size: 'whole' },
          { id: 'sized', price: at(59_200 + shift), size: 0.02 },
        );
        entries.length = 0;
        entries.push(
          { id: 'bracketed', price: at(59_300 + shift), size: 0.02, bracket: at(58_400 + shift) },
          { id: 'stopless', price: at(59_050 + shift), size: 0.01, bracket: 'none' },
        );
        stats.family491++;
      }
      // round 5, from a stream of its own so the other books stay as they were: no whole stop, only sized stops and
      // stop-limits with far limits, which may never flatten the trade while an entry's bracket closes the rest
      const sizedBook = seededRandom((run + SEED) ^ 0x2545f491);
      const sizedOnly = !teal491 && sizedBook() < 0.2;
      if (sizedOnly) {
        stats.sizedOnly++;
        const sizedPart = () => Math.max(1, Math.round(heldSize * 1_000 * (0.3 + 0.8 * sizedBook()))) * 0.001;
        const farLimit = (trigger: number) => at(ls(trigger) - 100 - Math.floor(sizedBook() * 3_000));
        full.size = sizedPart();
        if (sizedBook() < 0.5) full.limit = farLimit(full.price);
        const sizedStop = stops.find((s) => s.id === 'sized');
        if (sizedStop && sizedBook() < 0.6) sizedStop.limit = farLimit(sizedStop.price);
        if (sizedBook() < 0.6) {
          const price = at(58_800 + Math.floor(sizedBook() * 1_150) + 0.25);
          stops.push({
            id: 'sized2',
            price,
            size: sizedPart(),
            ...(sizedBook() < 0.6 ? { limit: farLimit(price) } : {}),
          });
        }
      }
      // round 6, from a stream of its own so the other books stay as they were: no position on the side, its whole and
      // sized stops resting (review A B1)
      const flatBook = seededRandom((run + SEED) ^ 0x68e31da4);
      const flatSide = !teal491 && !sizedOnly && flatBook() < 0.15;
      const held = flatSide ? 0 : heldSize;
      if (flatSide) {
        stats.flatSide++;
        if (!stops.some((s) => s.id === 'sized')) {
          const price = at(58_800 + Math.floor(flatBook() * 1_150) + 0.25);
          stops.push({
            id: 'sized',
            price,
            size: (1 + Math.floor(flatBook() * 40)) * 0.001,
            ...(flatBook() < 0.4 ? { limit: at(ls(price) - 1 - Math.floor(flatBook() * 300)) } : {}),
          });
        }
      }
      // round 6, from a stream of its own: a market rider in flight with no stop of its own, which may never fill (review B)
      const riderBook = seededRandom((run + SEED) ^ 0x3c6ef372);
      const rider =
        !teal491 && !sizedOnly && !flatSide && riderBook() < 0.15 ? (1 + Math.floor(riderBook() * 30)) * 0.001 : 0;
      const riderFill = isLong ? 60_000 * (1 + BUFFER) : 60_000 * (1 - BUFFER);
      if (rider > 0) stats.riders++;
      // TEAL-504, from a stream of its own: reservations at more than one set of terms
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      const reserved: Reservation504[] = [];
      if (!teal491 && termsBook() < 0.25) {
        for (let i = termsBook() < 0.2 ? 2 : 1; i > 0; i--) {
          const own =
            termsBook() < 0.25
              ? ls(stops[Math.floor(termsBook() * stops.length)].price)
              : 56_500 + Math.floor(termsBook() * 3_499) + 0.5;
          const bracketed = termsBook() < 0.5;
          reserved.push(
            reservation504(termsBook, `r${i}`, {
              at,
              own,
              size: (1 + Math.floor(termsBook() * 30)) * 0.001,
              spread: 600,
              latest: 60_030,
              market: 60_000,
              bracketAt: bracketed
                ? (price) => at(55_500 + Math.floor(termsBook() * Math.max(1, Math.floor(price) - 55_500)) + 0.75)
                : undefined,
            }),
          );
        }
        stats.reserved++;
      }
      const record = [
        full.price,
        ...entries.flatMap((e) => (typeof e.bracket === 'number' ? [e.bracket] : [])),
        ...reserved.flatMap((r) => [r.bracket, r.restBracket].filter((p): p is number => p !== undefined)),
      ].reduce((far, p) => (after(p, far) ? p : far));
      const book = () => ({
        ...enforcedRiskBook({
          market: tickMarket,
          maxLoss: { kind: 'amount', value: MAX },
          positions: held > 0 ? [openPosition(side, held, 60_000, tickMarket)] : [],
          extraEntries: [
            ...(rider > 0
              ? [
                  {
                    side: isLong ? OrderSide.Buy : OrderSide.Sell,
                    price: 60_000,
                    nativeSize: rider,
                    marketFilled: true,
                    stop: null,
                  },
                ]
              : []),
            ...reserved.flatMap((r) => reservedEntries(r, isLong ? OrderSide.Buy : OrderSide.Sell, isLong)),
          ],
          orders: [
            ...stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...entries.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          farthestBrackets: isLong ? { long: record } : { short: record },
        }),
        bracketStopOf: (order: Order) =>
          entries.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      });
      // round 5: a stop past the market fires at once and fills there, never at its own trigger; a stop-limit's limit
      // short of the market is then marketable and fills there too (TEAL-495)
      const exitOf = (s: Stop) => {
        if (!after(s.price, at(60_000))) return exitAt(at(60_000));
        const fill = exitAt(s.price);
        return s.limit !== undefined && after(s.limit, fill) ? s.limit : fill;
      };
      /**
       * Every venue world (`walkVenue`), each over every order at a tied price: the entries the trader keeps, how their
       * brackets apply, and whether position-scoped Full stops, or every bracket, go with a flat trade (review A, round 3;
       * TEAL-587). Standalone stops survive; `dropOnFlat` never cancels an unknown scope.
       */
      const termsWorlds = reservationCombos(reserved);
      // a cancel cannot undo what may have filled unheard: none, half or all of it, held at its worst fill
      let heldTerms: VenuePart[] = [{ entries: [], lots: [], brackets: [] }];
      for (const r of reserved) {
        if (r.worst === undefined) continue;
        const bracket = r.restBracket ?? r.bracket;
        heldTerms = heldTerms.flatMap((chosen) => [
          chosen,
          ...[r.size / 2, r.size].map((size) => ({
            entries: chosen.entries,
            lots: [...chosen.lots, { id: r.id, price: r.worst as number, size }],
            brackets: [...chosen.brackets, ...(bracket === undefined ? [] : [{ price: bracket, size }])],
          })),
        ]);
      }
      /**
       * `bare`: every resting entry and reservation cancelled, the counterfactual of a close by stop (TEAL-495); what may
       * have filled unheard stays.
       */
      const cachedWorlds = new Map<string, ReturnType<typeof walkVenue>[]>();
      const worlds = (dropOnFlat = false, bare = false, unheard = true, lossOnly = false) => {
        const key = JSON.stringify([stops, dropOnFlat, bare, unheard, lossOnly]);
        const cached = cachedWorlds.get(key);
        if (cached) return cached;
        const all: ReturnType<typeof walkVenue>[] = [];
        // what fills at once, a stop past the market and an entry at or past it, does so at the market, in either order
        const market = at(60_000);
        const atOnce = (price: number) => !after(price, market);
        const live = stops
          .filter((s) => !wrongSide(s))
          .map((s) => ({ price: atOnce(s.price) ? market : s.price, size: s.size, exit: exitOf(s) }));
        // the rider may fill only in part (TEAL-491 review)
        const riderLots = [...new Set([rider, 0.001, Math.max(0.001, Math.round(rider / 0.002) * 0.001)])]
          .filter((size) => size > 0 && size <= rider + 1e-12)
          .map((size): VenueLot[] => [{ size, price: riderFill, id: 'rider' }]);
        const riderLot = riderLots[0];
        // the rider never fills, or fills at once; beside a stop past the market, either before or after it (one world
        // per kind always, so worlds before and after an edit pair up). `bare` leaves out the rider landing after: a send
        // in flight may land after any close, never refused (R3), as after a close by stop
        const riderWorlds: { riderLots: VenueLot[]; riderEntry: VenueEntry[] }[] =
          rider > 0
            ? [
                { riderLots: [], riderEntry: [] },
                ...riderLots.map((lots) => ({ riderLots: lots, riderEntry: [] })),
                !bare && stops.some((s) => atOnce(s.price))
                  ? { riderLots: [], riderEntry: [{ id: 'rider', price: riderFill, size: rider, at: market }] }
                  : { riderLots: riderLot, riderEntry: [] },
              ]
            : [{ riderLots: [], riderEntry: [] }];
        for (let mask = (bare ? 1 : 1 << entries.length) - 1; mask >= 0; mask--) {
          const kept = entries
            .filter((_, i) => mask & (1 << i))
            .map((e) => ({ ...e, bracket: typeof e.bracket === 'number' ? e.bracket : undefined }));
          for (const terms of bare ? (unheard ? heldTerms : [heldTerms[0]]) : termsWorlds) {
            for (const mode of ['wholeStops'] as const) {
              for (const drop of dropOnFlat ? (['all', 'brackets', false] as const) : (['brackets', false] as const)) {
                for (const { riderLots, riderEntry } of riderWorlds) {
                  for (const order of orderings(terms.brackets))
                    all.push(
                      walkVenue({
                        isLong,
                        fee: FEE,
                        buffer: BUFFER,
                        held: [{ size: held, price: 60_000, id: 'held' }, ...riderLots, ...terms.lots],
                        closed:
                          riderLots.reduce((total, lot) => total + FEE * lot.size * riderFill, 0) +
                          terms.lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
                        stops: live,
                        brackets: order,
                        partial: 0.001,
                        mixed: true,
                        lossOnly,
                        entries: [...kept, ...terms.entries, ...riderEntry].map((e) =>
                          atOnce(e.price) && e.at === undefined ? { ...e, at: market } : e,
                        ),
                        mode,
                        dropOnFlat: drop,
                      }),
                    );
                  if (lossOnly && all.at(-1)?.loss === Infinity) {
                    cachedWorlds.set(key, all);
                    return all;
                  }
                }
              }
            }
          }
        }
        cachedWorlds.set(key, all);
        return all;
      };
      const bracketed =
        entries.some((e) => typeof e.bracket === 'number') ||
        reserved.some((r) => r.bracket !== undefined || r.restBracket !== undefined);
      const truth = (bare = false, unheard = true) =>
        worlds(bracketed, bare, unheard, true).reduce((worst, w) => Math.max(worst, w.loss), 0);
      const fail = (what: string) =>
        new Error(
          `run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, held, stops, entries, reserved, rider, record })}`,
        );
      const counted = () => readEnforcedRiskBudget(book(), side)?.committedLoss ?? null;
      const pastMarket = () => stops.some((s) => !after(s.price, at(60_000)));
      // a stop past the market fires at once (TEAL-495): the gate prices it there, or reads no budget where what fills
      // at once may fill on either side of it
      const check = () => {
        const t = truth();
        const c = counted();
        stats.checks++;
        if (c === null) {
          if (!pastMarket()) throw fail('no budget');
          stats.pastMarketUnpriced++;
          return { t, c: Infinity };
        }
        if (t === Infinity ? c !== Infinity : c < t - 1e-5 * (1 + entries.length)) {
          throw fail(`the gate counts ${c}, true ${t}`);
        }
        if (pastMarket()) stats.pastMarketCounted++;
        return { t, c };
      };
      check();
      const pastBook = seededRandom((run + SEED) ^ 0x7f4a7c15);
      // TEAL-493, from a stream of its own so the other books stay as they were: the wrong-side stop-limit is moved too
      const wrongBook = seededRandom((run + SEED) ^ 0x04930493);
      for (let step = 0; step < 6; step++) {
        const movable = stops.filter((s) => s.id !== 'wrong');
        const picked = movable[pick(movable.length)];
        const wrongStop = stops.find((s) => s.id === 'wrong');
        const target = teal491 && step === 0 ? full : wrongStop && wrongBook() < 0.3 ? wrongStop : picked;
        const frac = ls(target.price) % 1;
        const roll = random();
        let toPrice = target.price;
        let toSize = target.size;
        if (roll < 0.1 && entries.length > 0) toPrice = entries[pick(entries.length)].price;
        else if (roll < 0.5) toPrice = at(Math.min(59_990 + frac, ls(target.price) + 1 + pick(1_200)));
        else if (roll < 0.8) toPrice = at(Math.max(55_000 + frac, ls(target.price) - 1 - pick(1_200)));
        else if (target.size !== 'whole') {
          toSize = random() < 0.3 ? 'whole' : (1 + pick(60)) * 0.001;
          if (random() < 0.3) toPrice = at(ls(target.price) + pick(400) - 200);
          stats.resized++;
        }
        // round 5's books keep their stop-limits on the loss side here, beside TEAL-495's moves past the market below
        if (sizedOnly && target.limit !== undefined) toPrice = at(Math.min(ls(toPrice), 59_990 + frac));
        // onto another stop's trigger on the loss side, where an entry may fill between the two
        const others = stops.filter((s) => s !== target && s.id !== 'wrong' && after(s.price, at(60_000)));
        if (toSize === target.size && others.length > 0 && shape() < 0.1) {
          toPrice = others[Math.floor(shape() * others.length)].price;
          stats.ontoStop++;
        }
        // TEAL-495, from a stream of its own so the other books stay as they were: a stop moved past the market, where
        // it fires at once, and the edits after it beside it or moving it back
        if (pastBook() < 0.03) {
          toPrice = at(60_000 + Math.floor(pastBook() * 150) + frac);
          stats.movedPastMarket++;
        }
        if (teal491 && step === 0) {
          toPrice = at(59_800 + shift);
          toSize = 'whole';
        }
        if (toPrice === target.price && toSize === target.size) continue;
        const closer = after(target.price, toPrice);
        const farther = after(toPrice, target.price);
        const larger = toSize === 'whole' ? target.size !== 'whole' : target.size !== 'whole' && toSize > target.size;
        const lowers = (closer && toSize === target.size) || (larger && !farther);
        const mode =
          teal491 && step === 0 ? ('refuse' as const) : random() < 0.5 ? ('snap' as const) : ('refuse' as const);
        const edit = {
          orderId: target.id,
          fromPrice: target.price,
          toPrice,
          fromNativeSize: target.size,
          toNativeSize: toSize,
          reduceOnly: true,
        };
        // Rule B, beside a stop past the market or on a data gap: closer at its size, exiting at the market there (no
        // limit, or one within the buffer of the new trigger), across no price where an entry or reservation may fill (a
        // reservation anywhere between its terms), is admitted as-is. One that crosses such a price may strand that
        // entry, so it is modelled, and the venue checks below fail it wherever it is admitted and raises the venue. A
        // known model's closer refusals (TEAL-485) stand.
        const crosses = (low: number, high: number) =>
          isLong ? high > target.price && low <= toPrice : low < target.price && high >= toPrice;
        const crossesFill =
          entries.some((e) => crosses(e.price, e.price)) ||
          reserved.some((r) => {
            const terms = [r.price, r.rest, r.worst].filter((p): p is number => p !== undefined);
            return crosses(Math.min(...terms), Math.max(...terms));
          });
        const closerAtMarket =
          closer &&
          toSize === target.size &&
          after(toPrice, at(60_000)) &&
          (target.limit === undefined || (!after(target.limit, exitAt(toPrice)) && !after(toPrice, target.limit)));
        // a stop-limit wrong-side before protected nothing: moved across its limit it is a new stop, not rule B's (TEAL-493)
        const strictlyCloser = closerAtMarket && !crossesFill && !wrongSide(target);
        const before = check();
        if (pastMarket()) stats.pastMarketEdits++;
        const decision = decideStopEdit(book(), side, edit, mode);
        const original = comparison?.decideStopEdit(book(), side, edit, mode);
        if (original && original.kind !== 'allow' && decision.kind === 'allow') stats.newlyAllowed++;
        if (comparison && original) {
          const paired = stats.comparison;
          paired.proposals++;
          const direction = `${closer ? 'closer' : farther ? 'farther' : 'samePrice'}:${toSize === target.size ? 'sameSize' : 'resize'}`;
          const count = (counts: Record<string, number>, key: string) => (counts[key] = (counts[key] ?? 0) + 1);
          if (original.kind !== 'refuse' && decision.kind === 'refuse')
            count(paired.newRefusals, `${direction}:${original.kind}:${decision.reason}`);
          if (original.kind === 'refuse' && decision.kind !== 'refuse')
            count(paired.newlyAllowed, `${direction}:${original.reason}:${decision.kind}`);
          if (original.kind !== 'refuse' && decision.kind !== 'refuse') {
            const priceOf = (d: typeof decision) => (d.kind === 'snap' ? d.price : toPrice);
            const sizeOf = (d: typeof decision) => (d.kind === 'snap' ? (d.nativeSize ?? toSize) : toSize);
            if (priceOf(original) !== priceOf(decision) || sizeOf(original) !== sizeOf(decision))
              count(paired.changedSnaps, `${direction}:${original.kind}:${decision.kind}`);
          }
          if (original.kind !== 'refuse') {
            const [price, size] = [target.price, target.size];
            target.price = original.kind === 'snap' ? original.price : toPrice;
            target.size = original.kind === 'snap' ? (original.nativeSize ?? toSize) : toSize;
            const baselineTruth = truth();
            const baselineCount = comparison.readEnforcedRiskBudget(book(), side)?.committedLoss;
            if (baselineCount !== undefined && baselineCount < baselineTruth - 1e-5) paired.baselineUndercounts++;
            if (after(target.price, at(60_000)) && baselineTruth > Math.max(MAX, before.t) + 1e-5)
              paired.baselineUnsafeEdits++;
            target.price = price;
            target.size = size;
          }
        }
        if (teal491 && step === 0 && (decision.kind !== 'refuse' || decision.reason !== 'beyondLastStop')) {
          throw fail(`the round-3b counterexample ${JSON.stringify(edit)} was ${JSON.stringify(decision)}`);
        }
        const unmodelled = pastMarket() || readEnforcedRiskBudget(book(), side) === null;
        if (strictlyCloser) {
          stats.strictlyCloser++;
          if (pastMarket()) stats.strictlyCloserPastMarket++;
          if (readEnforcedRiskBudget(book(), side) === null) stats.strictlyCloserUnpriced++;
          if (entries.length > 0 || reserved.length > 0 || rider > 0) stats.strictlyCloserBesideEntries++;
          const gap =
            decision.kind === 'refuse' &&
            ['unknownSize', 'noPrice', 'invalidFeeOrBuffer', 'unknownBracket', 'pastMarket'].includes(
              decision.reason,
            );
          if ((unmodelled && decision.kind !== 'allow') || gap) {
            throw fail(
              `a stop moved closer ${JSON.stringify(edit)} was ${decision.kind}: ${JSON.stringify(decision)}`,
            );
          }
        }
        if (closerAtMarket && crossesFill && pastMarket()) {
          stats.closerCrossingPastMarket++;
          if (decision.kind === 'refuse') stats.closerCrossingPastMarketRefused++;
        }
        if (closer) {
          stats.closer++;
          if (target.limit !== undefined && wrongSide(target)) stats.wrongSideCloser++;
          if (entries.some((e) => after(e.price, toPrice) && !after(e.price, target.price))) stats.closerPastEntry++;
          if (entries.some((e) => e.price === toPrice)) stats.closerAtEntry++;
        } else if (toSize === target.size) stats.farther++;
        // TEAL-493: the edit keeps the limit, so a stop-limit on the wrong side of it before or after the edit (moved
        // across it, or left past it) protects nothing there, in the venue as in the gate's walk
        const leftWrongSide = target.limit !== undefined && after(toPrice, target.limit);
        const stopLimitFamily = target.limit !== undefined && (wrongSide(target) || leftWrongSide);
        if (lowers && stopLimitFamily) stats.stopLimitLowering++;
        if (
          lowers &&
          (decision.kind !== 'allow' || (original && original.kind !== 'allow')) &&
          entries.every((e) => e.bracket !== 'unread')
        ) {
          if (stopLimitFamily) stats.stopLimitLoweringJudged++;
          // the venue worlds with the edit as asked: risk-reducing where none strands anything new or closes more loss
          const [price, size] = [target.price, target.size];
          const lossesBefore = worlds(bracketed, false, true, true);
          target.price = toPrice;
          target.size = toSize;
          const lossesAfter = worlds(bracketed, false, true, true);
          target.price = price;
          target.size = size;
          stats.reducingJudged++;
          const worsensLoss = lossesAfter.some(
            (world, i) =>
              lossesBefore[i] !== undefined &&
              world.loss > Math.max(MAX, lossesBefore[i].loss) + 1e-5 * (1 + entries.length),
          );
          let reducing = false;
          if (!worsensLoss) {
            const worldsBefore = worlds(bracketed);
            target.price = toPrice;
            target.size = toSize;
            const worldsAfter = worlds(bracketed);
            target.price = price;
            target.size = size;
            reducing = worldsAfter.every((w, i) => {
              const was = worldsBefore[i];
              return (
                [...w.stranded].every((id) => was.stranded.has(id)) &&
                w.closed <= Math.max(MAX, was.closed) + 1e-5 * (1 + entries.length)
              );
            });
          }
          // the whole-position walk's over-reads, refused rather than credited (round 3b): accepted, TEAL-491
          if (reducing) {
            if (original && original.kind !== 'allow') {
              if (stopLimitFamily) stats.comparisonOverRefusedStopLimit++;
              else if (flatSide) stats.comparisonOverRefusedFlat++;
              else if (rider > 0) stats.comparisonOverRefusedRider++;
              else if (sizedOnly) stats.comparisonOverRefusedSized++;
              else if (reserved.length > 0) stats.comparisonOverRefusedReserved++;
              else stats.comparisonOverRefused++;
            }
            if (decision.kind !== 'allow') {
              if (stopLimitFamily) stats.overRefusedStopLimit++;
              else if (flatSide) stats.overRefusedFlat++;
              else if (rider > 0) stats.overRefusedRider++;
              else if (sizedOnly) stats.overRefusedSized++;
              else if (reserved.length > 0) stats.overRefusedReserved++;
              else stats.overRefused++;
            }
          }
        }
        if (decision.kind === 'refuse') {
          const named = new Set((decision.unknownBracketEntries ?? []).map((e) => e.orderId));
          if (decision.reason === 'beyondLastStop' && named.size === 0) {
            throw fail(`refused ${JSON.stringify(edit)} naming no entry`);
          }
          if (closer && decision.reason === 'beyondLastStop') stats.closerRefusedBeyond++;
          if (lowers && decision.reason === 'exceedsMaxLoss') stats.closerRefusedLoss++;
          if (lowers && (decision.reason === 'beyondLastStop' || decision.reason === 'exceedsMaxLoss')) {
            // following the advice clears it: each action it offers, taken alone, is admitted
            let taken: string[];
            try {
              taken = followAdvice(book(), side, edit, decision);
            } catch (error) {
              throw fail(`${JSON.stringify(edit)}: ${(error as Error).message}`);
            }
            for (const action of taken) stats.advice[action] = (stats.advice[action] ?? 0) + 1;
          } else {
            // farther or smaller: each action it offers clears it (round 6), and cancelling what it names clears its reason
            const cleared = book();
            const withoutNamed = {
              ...cleared,
              orders: cleared.orders.filter((o) => !named.has(o.id)),
              extraEntries: (cleared.extraEntries ?? []).filter((e) => e.id === undefined || !named.has(e.id)),
            };
            if (/ Cancel (it|them) first\./.test(decision.message)) {
              stats.fartherCancel++;
              if (decideStopEdit(withoutNamed, side, edit, 'refuse').kind !== 'allow') {
                throw fail(
                  `cancelling ${[...named]} as offered leaves ${JSON.stringify(edit)} refused: ${decision.message}`,
                );
              }
            } else if (
              named.size > 0 &&
              (decision.reason === 'beyondLastStop' || decision.reason === 'exceedsMaxLoss')
            ) {
              const again = decideStopEdit(withoutNamed, side, edit, 'refuse');
              if (again.kind === 'refuse' && again.reason === decision.reason) {
                throw fail(`cancelling ${[...named]} leaves ${JSON.stringify(edit)} refused`);
              }
            }
            const price = decision.message.match(/The farthest stop within it is (\d+(?:\.\d+)?)\./);
            const size = decision.message.match(/The smallest stop within it is (\d+(?:\.\d+)?)\./);
            if (price || size) {
              stats.fartherNamed++;
              const offered = price
                ? { ...edit, toPrice: Number(price[1]) }
                : { ...edit, toNativeSize: Number((size as RegExpMatchArray)[1]) };
              if (decideStopEdit(book(), side, offered, 'refuse').kind !== 'allow') {
                throw fail(
                  `${JSON.stringify(edit)} offers ${JSON.stringify(offered)}, which is refused: ${decision.message}`,
                );
              }
            }
          }
          continue;
        }
        if (decision.kind === 'snap' && closer) stats.closerSnapped++;
        if (!closer && toSize === target.size) stats.fartherAdmitted++;
        if (reserved.length > 0) stats.reservedAdmitted++;
        if (decision.kind === 'allow' && lowers && before.t === Infinity) stats.closerAllowedStranded++;
        target.price = decision.kind === 'snap' ? decision.price : toPrice;
        target.size = decision.kind === 'snap' && decision.nativeSize !== undefined ? decision.nativeSize : toSize;
        const now = check();
        const tolerance = 1e-5 * (1 + entries.length);
        // round 5: the gate's count before may read the venue high, or unbounded where it is not, so the venue bounds it
        const failureOf = (venueBefore: number, countedBefore: number, venueAfter: number) =>
          venueBefore !== Infinity && venueAfter === Infinity
            ? `${JSON.stringify(edit)} (${decision.kind}) left the venue unbounded`
            : venueAfter !== Infinity && venueAfter > Math.max(MAX, countedBefore) + tolerance
              ? `${JSON.stringify(edit)} (${decision.kind}) risks ${venueAfter}, counted ${countedBefore} before`
              : venueAfter > Math.max(MAX, venueBefore) + tolerance
                ? `${JSON.stringify(edit)} (${decision.kind}) raises the venue from ${venueBefore} to ${venueAfter}`
                : undefined;
        const failure = failureOf(before.t, before.c, now.t);
        if (!after(target.price, at(60_000))) {
          // A close by stop (TEAL-495): it fires at once and closes the trade, or its size of it, as a close does, and
          // passes; entries left resting may reopen the trade, and the gate names each to cancel. Only they may raise
          // the venue: with every entry and reservation cancelled in both books the same edit raises nothing
          stats.closedByStop++;
          if (decision.kind !== 'allow') throw fail(`a close by stop ${JSON.stringify(edit)} was ${decision.kind}`);
          const warned = new Set((decision.warning?.entries ?? []).map((e) => e.orderId));
          const resting = [...entries.map((e) => e.id), ...reserved.map((r) => r.id)];
          if (resting.some((id) => !warned.has(id))) throw fail(`a close by stop names ${[...warned]} of ${resting}`);
          if (decision.warning !== undefined) stats.closedByStopWarned++;
          if (failure === undefined) continue;
          const [price, size] = [target.price, target.size];
          target.price = edit.fromPrice;
          target.size = edit.fromNativeSize;
          const bareBefore = truth(true);
          const heardBefore = truth(true, false);
          target.price = price;
          target.size = size;
          const bare = failureOf(bareBefore, bareBefore, truth(true));
          // TEAL-526, accepted: the stop it closes by is one a fill nobody heard yet depends on, so those lots stay open
          // past it. It reaches the same book as a market close of the known size, and closes and cancels are never
          // refused. Only the pinned seed/edit is excluded, and only if omitting unheard fills removes the increase.
          if (
            bare !== undefined &&
            SEED + run === 2_133_840 &&
            edit.orderId === 'sized' &&
            edit.fromPrice === 60_487.75 &&
            edit.toPrice === 59_876.75 &&
            edit.fromNativeSize === 0.033 &&
            edit.toNativeSize === 'whole' &&
            reserved.some((r) => r.worst !== undefined) &&
            failureOf(heardBefore, heardBefore, truth(true, false)) === undefined
          ) {
            stats.teal526++;
            continue;
          }
          if (bare !== undefined) throw fail(`with every entry cancelled, ${bare}`);
          stats.closedByStopRaised++;
          continue;
        }
        if (failure !== undefined) throw fail(failure);
        stats.venueChecked++;
        if (before.t === Infinity) stats.venueBeforeUnbounded++;
      }
    }
    console.log(JSON.stringify({ seed: SEED, runs: RUNS, ...stats }));
    if (comparison) {
      // Against pre-TEAL-551 master: 0 of 58,816 (seed 2,100,001, 12,000 runs) and 0 of 9,786 (seed 22,100,001)
      // proposals changed. The one intended change is review B's farther same-size move on a book unbounded
      // before and after, refused `beyondLastStop`; a closer edit may never be newly refused.
      const intendedNewRefusals = new Set(['farther:sameSize:allow:beyondLastStop', 'farther:sameSize:snap:beyondLastStop']);
      const { newRefusals, changedSnaps, newlyAllowed } = stats.comparison;
      expect(Object.keys(newRefusals).filter((key) => !intendedNewRefusals.has(key))).toEqual([]);
      expect(changedSnaps).toEqual({});
      expect(newlyAllowed).toEqual({});
    }
    // Small seed overrides reproduce individual books; distribution coverage needs the broad sample.
    if (RUNS < 2_000) return;
    const contains526 = SEED <= 2_133_840 && SEED + RUNS > 2_133_840;
    expect(stats.teal526).toBeLessThanOrEqual(contains526 ? 1 : 0);
    expect(stats.closer).toBeGreaterThan(RUNS);
    expect(stats.closerPastEntry).toBeGreaterThan(RUNS / 10);
    expect(stats.closerAtEntry).toBeGreaterThan(RUNS / 20);
    expect(stats.closerRefusedBeyond).toBeGreaterThan(RUNS / 20);
    expect(stats.closerRefusedLoss).toBeGreaterThan(RUNS / 400);
    expect(stats.closerSnapped).toBeGreaterThan(RUNS / 40);
    expect(stats.closerAllowedStranded).toBeGreaterThan(RUNS / 40);
    expect(stats.ladder).toBeGreaterThan(RUNS / 5);
    expect(stats.farther).toBeGreaterThan(RUNS);
    expect(stats.fartherAdmitted).toBeGreaterThan(RUNS / 5);
    expect(stats.resized).toBeGreaterThan(RUNS / 5);
    expect(stats.wrongSide).toBeGreaterThan(RUNS / 5);
    expect(stats.wrongSideCloser).toBeGreaterThan(RUNS / 50);
    expect(stats.unread).toBeGreaterThan(RUNS / 5);
    expect(stats.knownNone).toBeGreaterThan(RUNS / 5);
    expect(stats.ties).toBeGreaterThan(RUNS / 5);
    expect(stats.stopTies).toBeGreaterThan(RUNS / 10);
    expect(stats.ontoStop).toBeGreaterThan(RUNS / 5);
    expect(stats.reducingJudged).toBeGreaterThan(RUNS / 20);
    expect(stats.sizedOnly).toBeGreaterThan(RUNS / 10);
    expect(stats.venueChecked).toBeGreaterThan(RUNS);
    expect(stats.venueBeforeUnbounded).toBeGreaterThan(RUNS / 20);
    expect(stats.flatSide).toBeGreaterThan(RUNS / 20);
    expect(stats.riders).toBeGreaterThan(RUNS / 20);
    expect(stats.fartherCancel).toBeGreaterThan(RUNS / 100);
    expect(stats.fartherNamed).toBeGreaterThan(RUNS / 100);
    expect(stats.reserved).toBeGreaterThan(RUNS / 5);
    expect(stats.family491).toBeGreaterThan(RUNS / 50);
    expect(stats.reservedAdmitted).toBeGreaterThan(RUNS / 10);
    // TEAL-495: measured 365, 381, 305, 22, 698, 852 and 322 per 2,000 runs (seed 2,100,001)
    expect(stats.movedPastMarket).toBeGreaterThan(RUNS / 10);
    expect(stats.closedByStop).toBeGreaterThan(RUNS / 10);
    expect(stats.closedByStopWarned).toBeGreaterThan(RUNS / 20);
    expect(stats.closedByStopRaised).toBeGreaterThan(RUNS / 500);
    expect(stats.pastMarketEdits).toBeGreaterThan(RUNS / 5);
    expect(stats.pastMarketCounted).toBeGreaterThan(RUNS / 5);
    expect(stats.pastMarketUnpriced).toBeGreaterThan(RUNS / 20);
    // rule B: measured 42,048 stops moved closer across no fill, 30,820 beside entries, 1,322 beside a stop past the
    // market and 285 with no budget per 40,000 runs (seed 22,100,001)
    expect(stats.strictlyCloser).toBeGreaterThan(RUNS / 2);
    expect(stats.strictlyCloserBesideEntries).toBeGreaterThan(RUNS / 2);
    expect(stats.strictlyCloserPastMarket).toBeGreaterThan(RUNS / 50);
    expect(stats.strictlyCloserUnpriced).toBeGreaterThan(RUNS / 400);
    // a closer stop across an entry's fill beside a stop past the market is modelled: measured 29, 21 refused, per 2,000
    // runs (seed 2,100,001)
    expect(stats.closerCrossingPastMarketRefused).toBeGreaterThan(RUNS / 200);
    // the advice property below reaches the stop past the market too
    expect(Object.keys(stats.advice)).toEqual(expect.arrayContaining(['cancel', 'cancelLate', 'nearest']));
    // Corrected partial-fill/scope worlds require strict fallback: 213/169 original and 172/174 sized refusals
    // per 2,000 books (seeds 2,100,001/22,100,001), versus master's 261/229 and 198/207 on the same proposals.
    // Every refusal has a classified listing/proof limit. With ENFORCED_RISK_COMPARE_MODULE set, a refusal of a
    // proposal the comparison core allowed or snapped is keyed in `comparison.newRefusals` and held to the allowlist above.
    expect(stats.overRefused).toBeLessThanOrEqual(RUNS / 8);
    expect(stats.overRefusedSized).toBeLessThanOrEqual((RUNS * 19) / 200);
    // TEAL-493: lowering edits of a stop-limit wrong-side before or after. Measured over 8 shards of 5,000 runs (seeds
    // 2,100,001, 2,105,001, 22,100,001, 22,105,001, 3,100,001, 3,105,001, 77,000,001, 77,005,001) against master on the
    // same proposals, with a crossing rule since removed as unsound: 160-197 over-refusals per shard, master 261-290.
    // Without it more crossings are refused, up to 306 over the 8 shards. In a 600-run sample every one left was a
    // stop-limit moved across its limit, refused `exceedsMaxLoss` where the strict count after over-reads the floor
    // before and the listing cannot read the book (reservations at more than one set of terms, unheard fills, riders,
    // fills in part): the strict walk's over-read, TEAL-491's
    expect(stats.stopLimitLoweringJudged).toBeGreaterThan(RUNS / 20);
    expect(stats.overRefusedStopLimit).toBeLessThanOrEqual(RUNS / 20);
  });

  it.skipIf(!process.env.R3_OPEN_RUNS)('property: openings beside full, sized and bracketed stops never admit past the max loss in any venue world', { timeout: 1_800_000, meta: { testBudget: { runsEnv: 'R3_OPEN_RUNS', reason: 'Opt-in exhaustive opening venue-world enumeration.' } } }, () => {
    // Review A's book shapes (round 3): an open position with whole stops (on some runs a stop-limit, its limit on
    // either side), sized stops, and resting entries that carry their own stop, are known to carry none, or carry one
    // nobody can read (priced at the record), some at a stop's own price; on some runs a sized stop shares a whole
    // stop's trigger. On some runs the side is flat with no stop at
    // all beside those entries (review A B1, round 4). A market opening, with an attached stop on some runs, is gated in
    // cap mode. The venue walks price toward the stops over every set of entries the trader may cancel and every bracket
    // an unread entry may carry (none, the record, or one between its fill and the record): each filled entry's stop (the
    // opening's included) closes its own size, replaces the whole stops, or replaces every stop; venue stops stand once
    // the trade is flat and brackets stay or go with the position; at each price the events there go in every order
    // (round 4). On some runs the side holds no position beside resting whole and sized stops (round 6, review A B1), and
    // on some a market rider with no stop of its own is in flight, which may never fill (round 6, review B). On some runs
    // reservations stand at more than one set of terms (TEAL-504): an unheard fill, older terms an unanswered or
    // unaccepted amend may still rest at, each walked cancelled, wholly at any of them or split half and half. Whatever
    // the gate admits leaves every world within the max loss.
    // Previously 3_000 runs took 996 s in CI; four-seed coverage needs more than the 180 s default budget.
    // Opt in to the full sweep:
    // R3_OPEN_RUNS=3000 yarn workspace @tealstreet/script-api-core test-ci src/order/enforcedRisk.test.ts -t 'property: openings beside full'
    const RUNS = Number(process.env.R3_OPEN_RUNS ?? 3_000);
    const SEED = Number(process.env.R3_OPEN_SEED ?? 4_850_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const stats = {
      admitted: 0,
      capped: 0,
      newlyAdmitted: 0,
      largerAdmissions: 0,
      refusedBeyond: 0,
      refusedLoss: 0,
      ties: 0,
      bracketed: 0,
      bare: 0,
      unread: 0,
      stopTies: 0,
      flat: 0,
      flatAdmitted: 0,
      flatRefusedBeyond: 0,
      restingFlat: 0,
      restingFlatAdmitted: 0,
      restingFlatRefusedBeyond: 0,
      riders: 0,
      riderAdmitted: 0,
      riderBracketed: 0,
      reserved: 0,
      reservedAdmitted: 0,
      teal491: 0,
      admitted491: 0,
      overRefused: 0,
      overRefused491: 0,
      overCapped: 0,
      admittedReadOver: 0,
      admittedReadOverUnlisted: 0,
      admittedReadUnbounded: 0,
      readBelowVenue: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      // the round-4 shapes, from a stream of their own so the other books stay as they were
      const shape = seededRandom((run + SEED) ^ 0x5bd1e995);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      // long-space prices map to the side: a short mirrors the long around 100
      const at = (x: number) => (isLong ? x : 200 - x);
      /** `a` is reached after `b` as price walks toward the stops. */
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const MAX = [20, 50, 100, 300][pick(4)];
      const flat = shape() < 0.15;
      // round 6, from a stream of its own: no position beside resting whole and sized stops (review A B1)
      const flatStops = seededRandom((run + SEED) ^ 0x68e31da4);
      const restingFlat = !flat && flatStops() < 0.15;
      const heldAt = flat ? 0 : [0.5, 1, 2][pick(3)];
      const heldSize = restingFlat ? 0 : heldAt;
      type Stop = { id: string; price: number; size: number | 'whole'; limit?: number };
      const stops: Stop[] = [];
      for (let i = 1 + pick(2); i > 0; i--) stops.push({ id: `full${i}`, price: at(60 + pick(39)), size: 'whole' });
      if (random() < 0.3) {
        const trigger = isLong ? stops[0].price : 200 - stops[0].price;
        // its limit in long space: below the trigger is the right side, above it the wrong one
        stops[0].limit = at(trigger + (random() < 0.85 ? -1 - pick(15) : 1 + pick(3)));
      }
      for (let i = pick(3); i > 0; i--) {
        stops.push({
          id: `sized${i}`,
          price: at(80 + pick(19) + (random() < 0.5 ? 0 : 0.5)),
          size: [0.5, 1, 1.5, 2][pick(4)],
        });
      }
      // a sized stop at a whole stop's trigger, where an entry may fill between the two (round 4)
      const sized = stops.find((s) => s.size !== 'whole');
      if (sized && shape() < 0.3) {
        sized.price = stops[Math.floor(shape() * stops.indexOf(sized))].price;
        stats.stopTies++;
      }
      if (restingFlat && !stops.some((s) => s.size !== 'whole')) {
        const price = 80 + Math.floor(flatStops() * 19) + 0.5;
        stops.push({
          id: 'sized0',
          price: at(price),
          size: [0.5, 1, 2][Math.floor(flatStops() * 3)],
          ...(flatStops() < 0.5 ? { limit: at(price - 1 - Math.floor(flatStops() * 10)) } : {}),
        });
      }
      type Entry = { id: string; price: number; size: number; bracket: number | 'none' | 'unread' };
      const entries: Entry[] = [];
      for (let i = pick(4); i > 0; i--) {
        const tie = random() < 0.25;
        if (tie) stats.ties++;
        const ls = tie
          ? isLong
            ? stops[pick(stops.length)].price
            : 200 - stops[pick(stops.length)].price
          : 70 + pick(29);
        const bracket = random() < 0.5 ? at(60 + pick(Math.max(1, Math.ceil(ls) - 61))) : 'none';
        const unread = bracket === 'none' && shape() < (flat ? 0.7 : 0.3);
        entries.push({ id: `e${i}`, price: at(ls), size: [0.5, 1][pick(2)], bracket: unread ? 'unread' : bracket });
        if (unread) stats.unread++;
        else if (bracket === 'none') stats.bare++;
        else stats.bracketed++;
      }
      // flat, no stop is left working on the side
      if (flat) stops.length = 0;
      // TEAL-491, from a stream of its own: review A's opening counterexample (round 2 of #4183) and its kin. A full stop
      // flattens the trade, a bracketed buy fills and its stop replaces the far one, a sized stop (for 2, or for 1 as in
      // the variant review A found the stricter walk missing) flattens it again and the bracket goes with the position,
      // then a stopless buy fills with nothing to close it
      const family = seededRandom((run + SEED) ^ 0x04910491);
      const teal491 = !flat && !restingFlat && family() < 0.15;
      if (teal491) {
        const full = 94 + Math.floor(family() * 4);
        const bracketed = full - 1 - Math.floor(family() * 2);
        const sizedAt = bracketed - 1;
        stops.length = 0;
        stops.push(
          { id: 'F', price: at(full), size: 'whole' },
          { id: 'G', price: at(60 + Math.floor(family() * 10)), size: 'whole' },
          { id: 'S', price: at(sizedAt), size: family() < 0.7 ? 2 : 1 },
        );
        entries.length = 0;
        entries.push(
          { id: 'B', price: at(bracketed), size: 1, bracket: at(75 + Math.floor(family() * 8)) },
          { id: 'C', price: at(sizedAt - 1 - Math.floor(family() * 3)), size: 1, bracket: 'none' },
        );
        stats.teal491++;
      }
      const attached =
        random() < 0.3 || (flat && shape() < 0.8) || (restingFlat && flatStops() < 0.7) ? at(60 + pick(39)) : undefined;
      const size = [0.1, 0.25, 0.5, 1][pick(4)];
      const known = [
        ...stops.filter((s) => s.size === 'whole').map((s) => s.price),
        ...entries.flatMap((e) => (typeof e.bracket === 'number' ? [e.bracket] : [])),
      ];
      const farthest =
        known.length > 0 ? known.reduce((far, p) => (after(p, far) ? p : far)) : at(60 + Math.floor(shape() * 20));
      // round 6, from a stream of its own: a market rider in flight with no stop of its own, which may never fill (review B)
      const riderBook = seededRandom((run + SEED) ^ 0x3c6ef372);
      const rider = riderBook() < 0.15 ? [0.25, 0.5, 1][Math.floor(riderBook() * 3)] : 0;
      if (rider > 0) stats.riders++;
      // TEAL-491 review, from a stream of its own: on some runs the send in flight carries a bracket, and either it or the
      // opening may execute first, the last one's bracket governing every lot
      const riderStop = seededRandom((run + SEED) ^ 0x2b992ddf);
      const riderBracket = rider > 0 && riderStop() < 0.5 ? at(60 + Math.floor(riderStop() * 38)) : undefined;
      if (riderBracket !== undefined) stats.riderBracketed++;
      // TEAL-504, from a stream of its own: reservations at more than one set of terms
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      const reserved: Reservation504[] = [];
      if (termsBook() < 0.3) {
        for (let i = termsBook() < 0.2 ? 2 : 1; i > 0; i--) {
          const own =
            termsBook() < 0.25 && stops.length > 0
              ? at(stops[Math.floor(termsBook() * stops.length)].price)
              : 70 + Math.floor(termsBook() * 29) + 0.5;
          const bracketed = termsBook() < 0.5;
          reserved.push(
            reservation504(termsBook, `r${i}`, {
              at,
              own,
              size: [0.5, 1][Math.floor(termsBook() * 2)],
              spread: 8,
              latest: 101,
              market: 100,
              bracketAt: bracketed
                ? (price) => at(60 + Math.floor(termsBook() * Math.max(1, Math.ceil(price) - 61)))
                : undefined,
            }),
          );
        }
        stats.reserved++;
      }
      // the host folds every bracket into its record
      const recordAt = [...reserved.flatMap((r) => [r.bracket, r.restBracket]), riderBracket].reduce<number>(
        (far, p) => (p !== undefined && after(p, far) ? p : far),
        farthest,
      );
      const book = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: MAX },
          positions: heldSize > 0 ? [openPosition(side, heldSize, 100, market)] : [],
          extraEntries: [
            ...(rider > 0
              ? [
                  {
                    side: isLong ? OrderSide.Buy : OrderSide.Sell,
                    price: 100,
                    nativeSize: rider,
                    marketFilled: true,
                    stop: riderBracket ?? null,
                  },
                ]
              : []),
            ...reserved.flatMap((r) => reservedEntries(r, isLong ? OrderSide.Buy : OrderSide.Sell, isLong)),
          ],
          orders: [
            ...stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...entries.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          farthestBrackets: record(side, recordAt),
        }),
        bracketStopOf: (order: Order) =>
          entries.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      };
      const candidate = {
        ...(isLong ? marketBuy(100, size) : marketSell(100, size)),
        ...(attached === undefined ? {} : { attachedStop: attached }),
      };
      const decision = decide(book, candidate);
      const original = comparison?.decideEnforcedRisk(book, candidate);
      const admittedBy = (decision: ReturnType<typeof decide>) =>
        decision.kind === 'refuse' ? 0 : decision.kind === 'cap' ? decision.availableSize : size;
      if (original) {
        const before = admittedBy(original);
        const after = admittedBy(decision);
        if (after < before - 1e-9) throw new Error(`run ${run}: smaller admission against comparison`);
        if (before === 0 && after > 0) stats.newlyAdmitted++;
        else if (after > before + 1e-9) stats.largerAdmissions++;
      }
      if (flat) stats.flat++;
      if (restingFlat) stats.restingFlat++;
      const wrongSide = (s: Stop) => s.limit !== undefined && after(s.price, s.limit);
      const exitOf = (s: Stop) =>
        s.limit !== undefined && after(s.limit, exitAt(s.price)) ? s.limit : exitAt(s.price);
      const live = stops.filter((s) => !wrongSide(s)).map((s) => ({ price: s.price, size: s.size, exit: exitOf(s) }));
      const fill = isLong ? 100 * (1 + BUFFER) : 100 * (1 - BUFFER);
      // an unread entry's bracket: none, the record, or one between its fill and the record (venues refuse one through it)
      const brackets = entries.map((e) =>
        e.bracket === 'unread'
          ? [undefined, ...(after(recordAt, e.price) ? [recordAt, (e.price + recordAt) / 2] : [])]
          : [typeof e.bracket === 'number' ? e.bracket : undefined],
      );
      const LOT = market.precision.amount;
      /** One lot, half, or all of a send: each may fill only in part (TEAL-491 review). */
      const parts = (size: number) =>
        size <= LOT + 1e-12 ? [size] : [...new Set([LOT, Math.max(LOT, Math.round(size / 2 / LOT) * LOT), size])];
      const truthAt = (admitted: number) => {
        let truth = 0;
        const termsWorlds = reservationCombos(reserved);
        for (let mask = (1 << entries.length) - 1; mask >= 0; mask--) {
          let choices: (number | undefined)[][] = [[]];
          entries.forEach((_, i) => {
            choices = choices.flatMap((chosen) =>
              mask & (1 << i) ? brackets[i].map((bracket) => [...chosen, bracket]) : [[...chosen, undefined]],
            );
          });
          for (const chosen of choices) {
            const kept = entries.flatMap((e, i) =>
              mask & (1 << i) ? [{ id: e.id, price: e.price, size: e.size, bracket: chosen[i] }] : [],
            );
            for (const terms of termsWorlds) {
              for (const opened of admitted > 0 ? parts(admitted) : [0]) {
                for (const ridden of rider > 0 ? [0, ...parts(rider)] : [0]) {
                  const atOnce = [
                    ...(attached !== undefined && opened > 0 ? [{ price: attached, size: opened }] : []),
                    ...(riderBracket !== undefined && ridden > 0 ? [{ price: riderBracket, size: ridden }] : []),
                  ];
                  for (const dropOnFlat of ['all', 'brackets', false] as const) {
                    const world = walkVenue({
                      isLong,
                      fee: FEE,
                      buffer: BUFFER,
                      held: [
                        { size: heldSize, price: 100, id: 'held' },
                        ...(ridden > 0 ? [{ size: ridden, price: fill, id: 'rider' }] : []),
                        ...terms.lots,
                        { size: opened, price: fill, id: 'opening' },
                      ],
                      closed:
                        FEE * (opened + ridden) * fill +
                        terms.lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
                      stops: live,
                      brackets: [...terms.brackets, ...atOnce],
                      allBracketOrders: true,
                      entries: [...kept, ...terms.entries],
                      mode: 'wholeStops',
                      dropOnFlat,
                      partial: LOT,
                      mixed: true,
                      lossOnly: true,
                      lossLimit: MAX + 1e-6 * (1 + entries.length),
                    });
                    truth = Math.max(truth, world.loss);
                    if (truth > MAX + 1e-6 * (1 + entries.length)) return truth;
                  }
                }
              }
            }
          }
        }
        return truth;
      };
      if (decision.kind === 'refuse') {
        if (decision.reason === 'beyondLastStop') stats.refusedBeyond++;
        if (decision.reason === 'beyondLastStop' && flat) stats.flatRefusedBeyond++;
        if (decision.reason === 'beyondLastStop' && restingFlat) stats.restingFlatRefusedBeyond++;
        if (decision.reason === 'exceedsMaxLoss' || decision.reason === 'overRisked') stats.refusedLoss++;
        // TEAL-491: a refusal of what every venue world holds within the max loss is an over-refusal, counted
        if (truthAt(size) <= MAX + 1e-6 * (1 + entries.length)) {
          stats.overRefused++;
          if (teal491) stats.overRefused491++;
        }
        continue;
      }
      const admitted = decision.kind === 'cap' ? decision.availableSize : size;
      if (decision.kind === 'cap') {
        stats.capped++;
        if (truthAt(size) <= MAX + 1e-6 * (1 + entries.length)) stats.overCapped++;
      }
      stats.admitted++;
      if (flat) stats.flatAdmitted++;
      if (restingFlat) stats.restingFlatAdmitted++;
      if (rider > 0) stats.riderAdmitted++;
      if (reserved.length > 0) stats.reservedAdmitted++;
      const truth = truthAt(admitted);
      if (teal491) stats.admitted491++;
      if (truth > MAX + 1e-6 * (1 + entries.length)) {
        throw new Error(
          `run ${run}: admitted ${admitted} (${decision.kind}) risks ${truth} past ${MAX}: ${JSON.stringify({ isLong, heldSize, stops, entries, reserved, rider, attached, size, farthest })}`,
        );
      }
      // TEAL-525: the budget read on the next book, the admitted send in flight as its reservation reads, agrees with
      // the admission (within the max loss) and never reads below the venue's worst case
      const next = {
        ...book,
        extraEntries: [
          ...(book.extraEntries ?? []),
          {
            side: isLong ? OrderSide.Buy : OrderSide.Sell,
            price: 100,
            nativeSize: admitted,
            marketFilled: true,
            stop: attached ?? null,
          },
        ],
      };
      const read = readEnforcedRiskBudget(next, side)?.committedLoss ?? Infinity;
      // outside the listing's scope (reservations at older terms, unread brackets) the reading is the strict walk's
      const listable = reserved.length === 0 && !entries.some((entry) => entry.bracket === 'unread');
      if (read === Infinity) stats.admittedReadUnbounded++;
      else if (read > MAX + 1e-6 * (1 + entries.length)) {
        stats[listable ? 'admittedReadOver' : 'admittedReadOverUnlisted']++;
      }
      if (read < truth - 1e-5 * (1 + entries.length)) stats.readBelowVenue++;
    }
    console.log({ seed: SEED, runs: RUNS, ...stats });
    expect(stats.admitted).toBeGreaterThan(RUNS / 10);
    expect(stats.capped).toBeGreaterThan(RUNS / 100);
    expect(stats.refusedBeyond).toBeGreaterThan(RUNS / 10);
    expect(stats.refusedLoss).toBeGreaterThan(RUNS / 10);
    expect(stats.ties).toBeGreaterThan(RUNS / 10);
    expect(stats.bracketed).toBeGreaterThan(RUNS / 2);
    expect(stats.bare).toBeGreaterThan(RUNS / 4);
    expect(stats.unread).toBeGreaterThan(RUNS / 5);
    expect(stats.stopTies).toBeGreaterThan(RUNS / 10);
    expect(stats.flat).toBeGreaterThan(RUNS / 10);
    expect(stats.flatAdmitted).toBeGreaterThan(RUNS / 100);
    expect(stats.flatRefusedBeyond).toBeGreaterThan(RUNS / 50);
    expect(stats.restingFlat).toBeGreaterThan(RUNS / 10);
    expect(stats.restingFlatAdmitted).toBeGreaterThan(RUNS / 100);
    expect(stats.restingFlatRefusedBeyond).toBeGreaterThan(RUNS / 100);
    expect(stats.riders).toBeGreaterThan(RUNS / 10);
    expect(stats.riderAdmitted).toBeGreaterThan(RUNS / 100);
    expect(stats.riderBracketed).toBeGreaterThan(RUNS / 20);
    expect(stats.reserved).toBeGreaterThan(RUNS / 5);
    expect(stats.reservedAdmitted).toBeGreaterThan(RUNS / 50);
    // TEAL-491: review A's counterexample and its kin are generated and never admitted past the max loss (above)
    expect(stats.teal491).toBeGreaterThan(RUNS / 20);
    expect(stats.admitted491).toBe(0);
    // Corrected oracle, seed 4,850,001: 93 over-refusals and 25 over-caps per 3,000 books.
    expect(stats.overRefused).toBeLessThanOrEqual(RUNS / 20);
    expect(stats.overCapped).toBeLessThanOrEqual(RUNS / 100);
    // TEAL-525: on master, 29 of 1,000 runs (seed 4,850,001) read the trade over the max loss right after admitting it
    expect(stats.admittedReadOver).toBe(0);
    expect(stats.readBelowVenue).toBe(0);
    // Outside the listing's scope the reading is the strict walk's, which can read the next book over the max loss or
    // unbounded where it fitted the candidate, master alike (seed 21,000,001 run 2,304: a stop-limit limited on the wrong
    // side, unbounded; seed 33,000,001 run 2,749: a reservation at older terms, 73.43 past 50)
    expect(stats.admittedReadOverUnlisted).toBeLessThanOrEqual(RUNS / 500);
    expect(stats.admittedReadUnbounded).toBeLessThanOrEqual(RUNS / 500);
  });

  it(
    'property: a resting opening beside whole and sized stops never leaves the venue past the max loss',
    {
      timeout: process.env.RESTING_OPEN_RUNS ? 1_800_000 : 180_000,
      meta: { testBudget: { runsEnv: 'RESTING_OPEN_RUNS', reason: 'Full resting-opening venue-world enumeration.' } },
    },
    () => {
      // A held position with a whole stop, sized stops left beside it and up to two resting entries, each with a stop of its
      // own or none. A limit with an attached stop is gated in cap mode, as auto stop loss's and as the trader's own. Every
      // set of entries kept, the opening among them, filling wholly or in part, stays within the max loss.
      const RUNS = Number(process.env.RESTING_OPEN_RUNS ?? 400);
      const SEED = Number(process.env.RESTING_OPEN_SEED ?? 6_100_001);
      const BUFFER = 0.0005;
      const FEE = 0.0005;
      const LOT = market.precision.amount;
      const stats = { admitted: 0, capped: 0, cleared: 0, refused: 0 };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + SEED);
        const pick = (n: number) => Math.floor(random() * n);
        const isLong = random() < 0.5;
        const side = isLong ? LONG : SHORT;
        const at = (x: number) => (isLong ? x : 200 - x);
        const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
        const MAX = [20, 50, 100][pick(3)];
        const held = [0.5, 1, 2][pick(3)];
        const stops: { id: string; price: number; size: number | 'whole'; position?: boolean }[] = [];
        if (random() < 0.85)
          stops.push({ id: 'whole', price: at(70 + pick(25)), size: 'whole', position: random() < 0.5 });
        for (let i = 1 + pick(2); i > 0; i--)
          stops.push({
            id: `sized${i}`,
            price: at(60 + pick(38)),
            size: random() < 0.5 ? held : [0.5, 1, 1.5][pick(3)],
          });
        const entries = Array.from({ length: pick(3) }, (_, i) => {
          const price = 75 + pick(24) + 0.5;
          return {
            id: `e${i}`,
            price: at(price),
            size: [0.5, 1][pick(2)],
            bracket: random() < 0.6 ? at(60 + pick(price - 60)) : undefined,
          };
        });
        const limit = 75 + pick(24) + 0.25;
        const attachedStop = at(60 + pick(limit - 60));
        const size = [0.1, 0.5, 1][pick(3)];
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: MAX },
            positions: [openPosition(side, held, 100, market)],
            orders: [
              ...stops.map((s) =>
                stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                  id: s.id,
                  ...(s.position ? { extra: { stopScope: 'position' } } : {}),
                }),
              ),
              ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
            ],
            farthestBrackets: record(side, at(60)),
          }),
          bracketStopOf: (order: Order) =>
            entries.some((e) => e.id === order.id && e.bracket === undefined) ? null : undefined,
        };
        const candidate = {
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          legs: [{ price: at(limit), nativeSize: size, marketFilled: false }],
          attachedStop,
          ...(random() < 0.5 ? { ownStop: true as const } : {}),
        };
        const decision = decide(book, candidate);
        if (decision.kind === 'refuse') {
          stats.refused++;
          continue;
        }
        const admitted = decision.kind === 'cap' ? decision.availableSize : size;
        stats.admitted++;
        if (decision.kind === 'cap') stats.capped++;
        const resting = [...entries, { id: 'opening', price: at(limit), size: admitted, bracket: attachedStop }];
        const allowed = MAX + 1e-6 * (1 + resting.length);
        let truth = 0;
        for (let mask = 0; mask < 1 << resting.length; mask++) {
          for (const dropOnFlat of ['all', 'brackets', false] as const) {
            const world = walkVenue({
              isLong,
              fee: FEE,
              buffer: BUFFER,
              held: [{ size: held, price: 100, id: 'held' }],
              stops: stops.map((s) => ({
                price: s.price,
                size: s.size,
                exit: exitAt(s.price),
                ...(s.position ? { position: true } : {}),
              })),
              entries: resting.filter((_, i) => mask & (1 << i)),
              mode: 'wholeStops',
              dropOnFlat,
              partial: LOT,
              mixed: true,
              lossOnly: true,
              lossLimit: allowed,
            });
            truth = Math.max(truth, world.loss);
          }
        }
        if (truth > allowed)
          throw new Error(
            `run ${run}: admitted ${admitted} (${decision.kind}) risks ${truth} past ${MAX}: ${JSON.stringify({ isLong, held, stops, entries, candidate })}`,
          );
        // the same order at the farthest stop in play, as the strict walk alone would price it
        const farthest = [
          ...stops.map((s) => s.price),
          ...entries.flatMap((e) => e.bracket ?? []),
          attachedStop,
        ].reduce((far, price) => (isLong ? Math.min(far, price) : Math.max(far, price)));
        if ((held + admitted) * Math.abs(100 - farthest) > MAX * 1.1) stats.cleared++;
      }
      if (process.env.RESTING_OPEN_RUNS) console.log({ seed: SEED, runs: RUNS, ...stats });
      expect(stats.admitted).toBeGreaterThan(RUNS / 10);
      expect(stats.refused).toBeGreaterThan(RUNS / 10);
      expect(stats.cleared).toBeGreaterThan(RUNS / 100);
    },
  );

  it('property: the venue floor never exceeds the venue and an admitted stop edit never raises it, unheard fills, older terms and flat sides included (round 6)', { timeout: process.env.R6_FLOOR_RUNS ? 1_800_000 : 180_000, meta: { testBudget: { runsEnv: 'R6_FLOOR_RUNS', reason: 'Full venue-floor world enumeration beyond the routine 36-book sample.' } } }, () => {
    // Small books, long or short about a market of 100: no position on some runs (review A B1); whole stops, the first a
    // stop-limit on some runs with its limit on either side; sized stops and stop-limits, some at a whole stop's trigger;
    // and up to three entries that carry their own stop, are known to carry none, or carry one nobody can read, some at a
    // stop's own price. Some are reservations whose lots may have filled unheard at a worse price (`worstFill`) or that may
    // still rest at older terms (`latestRest`, review A B2); on some runs a market rider with no stop of its own is in flight
    // (review B). On some runs older terms are earlier on the walk than the entry's own, and so also its worst fill, and
    // a reservation has an amend unanswered, which the gate reads as one layer at each set of terms (TEAL-504). The venue
    // walks every set of entries the trader may cancel, the rider filling or never filling, every bracket an unread entry
    // may carry (none or the record), each reservation resting at either terms or filled unheard, wholly or half and
    // half, every bracket mode, with the brackets staying or going once flat, and every order at a tie (`walkVenue`).
    // The gate's venue floor never exceeds the worst of those worlds (Infinity only where every world is unbounded), and
    // a stop edit it admits or snaps never takes that worst past the larger of the max loss and its value before.
    // Previously 1_000 runs took 1,255 s in CI, and 50 took 151 s in SDK checks (48973725306): runs 37, 39 and 40
    // alone cost about 49 of 50 s locally. Routine CI stops before them; R6_FLOOR_RUNS=1000 runs the full sweep.
    const RUNS = Number(process.env.R6_FLOOR_RUNS ?? 36);
    const SEED = Number(process.env.R6_FLOOR_SEED ?? 6_100_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const stats = {
      floors: 0,
      finite: 0,
      unbounded: 0,
      flat: 0,
      worstFill: 0,
      latestRest: 0,
      unread: 0,
      ties: 0,
      limits: 0,
      riders: 0,
      earlier: 0,
      reserved: 0,
      edits: 0,
      admitted: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      // long-space prices map to the side: a short mirrors the long about 100, so `at` also maps back
      const at = (x: number) => (isLong ? x : 200 - x);
      /** `a` is reached after `b` as price walks toward the stops. */
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const MAX = [1, 5, 20, 50][pick(4)];
      const held = random() < 0.25 ? 0 : [0.1, 0.5, 1][pick(3)];
      type Stop = { id: string; price: number; size: number | 'whole'; limit?: number };
      const stops: Stop[] = [];
      for (let i = 1 + pick(2); i > 0; i--) stops.push({ id: `full${i}`, price: at(84 + pick(15)), size: 'whole' });
      if (random() < 0.3) stops[0].limit = at(at(stops[0].price) + (random() < 0.85 ? -1 - pick(8) : 1 + pick(3)));
      for (let i = pick(3); i > 0; i--) {
        const price =
          random() < 0.25 ? at(stops[pick(stops.length)].price) : 84 + pick(15) + (random() < 0.5 ? 0 : 0.5);
        stops.push({
          id: `sized${i}`,
          price: at(price),
          size: [0.5, 1, 2][pick(3)],
          ...(random() < 0.4 ? { limit: at(price - 1 - pick(8)) } : {}),
        });
      }
      type Entry = {
        id: string;
        price: number;
        size: number;
        bracket: number | 'none' | 'unread';
        worst?: number;
        rest?: number;
      };
      const entries: Entry[] = [];
      for (let i = 1 + pick(3); i > 0; i--) {
        const tie = random() < 0.2;
        const price = tie ? at(stops[pick(stops.length)].price) : 80 + pick(19) + 0.5;
        const roll = random();
        const bracket =
          roll < 0.45
            ? at(60 + pick(Math.max(1, Math.floor(price) - 66)) + 0.75)
            : roll < 0.75
              ? ('none' as const)
              : ('unread' as const);
        const terms = random();
        entries.push({
          id: `e${i}`,
          price: at(price),
          size: [0.1, 0.5, 1][pick(3)],
          bracket,
          ...(terms < 0.25
            ? { worst: at(Math.min(99.5, price + 0.5 + pick(4))) }
            : terms < 0.4
              ? { rest: at(price - 0.5 - pick(4)) }
              : {}),
        });
        if (tie) stats.ties++;
      }
      // a market rider in flight with no stop of its own, which may never fill (review B)
      const rider = random() < 0.2 ? [0.1, 0.5][pick(2)] : 0;
      const riderFill = isLong ? 100 * (1 + BUFFER) : 100 * (1 - BUFFER);
      const recordAt = at(60);
      // TEAL-504, from a stream of its own: older terms earlier on the walk, which are also the worst fill, and a
      // reservation with an amend unanswered
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      for (const e of entries) {
        if (e.rest === undefined || termsBook() >= 0.4) continue;
        e.rest = at(Math.min(99.5, at(e.price) + 0.5 + Math.floor(termsBook() * 4)));
        e.worst = e.rest;
        stats.earlier++;
      }
      const reserved: Reservation504[] = [];
      if (termsBook() < 0.25) {
        const bracketed = termsBook() < 0.5;
        reserved.push(
          reservation504(termsBook, 'r1', {
            at,
            own: 80 + Math.floor(termsBook() * 19) + 0.5,
            size: [0.1, 0.5, 1][Math.floor(termsBook() * 3)],
            spread: 4,
            latest: 99.5,
            market: 100,
            bracketAt: bracketed
              ? (price) => at(60 + Math.floor(termsBook() * Math.max(1, Math.floor(price) - 66)) + 0.75)
              : undefined,
          }),
        );
        stats.reserved++;
      }
      const extras = entries.filter((e) => e.worst !== undefined || e.rest !== undefined);
      const rows = entries.filter((e) => !extras.includes(e));
      const book = () => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: MAX },
          positions: held > 0 ? [openPosition(side, held, 100, market)] : [],
          orders: [
            ...stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...rows.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          extraEntries: [
            ...(rider > 0 ? [{ side: entrySide, price: 100, nativeSize: rider, marketFilled: true, stop: null }] : []),
            ...reserved.flatMap((r) => reservedEntries(r, entrySide, isLong)),
            ...extras.map((e): EnforcedRiskWorkingEntry => ({
              id: e.id,
              side: entrySide,
              price: e.price,
              nativeSize: e.size,
              marketFilled: false,
              ...(typeof e.bracket === 'number'
                ? { stop: e.bracket }
                : e.bracket === 'none'
                  ? { stop: null }
                  : { bracketUnread: true as const }),
              ...(e.worst === undefined ? {} : { worstFill: { price: e.worst, marketFilled: false } }),
              ...(e.rest === undefined ? {} : { latestRest: e.rest }),
            })),
          ],
          farthestBrackets: record(side, recordAt),
        }),
        bracketStopOf: (order: Order) =>
          rows.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      });
      /** The worst venue world; a wrong-side stop-limit never fills. */
      const truth = () => {
        const live = stops
          .filter((s) => !(s.limit !== undefined && after(s.price, s.limit)))
          .map((s) => ({
            price: s.price,
            size: s.size,
            exit: s.limit !== undefined && after(s.limit, exitAt(s.price)) ? s.limit : exitAt(s.price),
          }));
        const none: VenuePart = { entries: [], lots: [], brackets: [] };
        // each entry cancelled, resting at its own terms or older ones, or filled unheard, wholly or half at one and half
        // at another (TEAL-504), with each bracket it may carry
        const options = entries.map((e): VenuePart[] => {
          const brackets =
            e.bracket === 'unread' ? [undefined, recordAt] : [typeof e.bracket === 'number' ? e.bracket : undefined];
          return [
            none,
            ...brackets.flatMap((bracket) => {
              const resting = (price: number) => (size: number) => ({
                ...none,
                entries: [{ id: e.id, price, size, ...(bracket === undefined ? {} : { bracket }) }],
              });
              const places = [
                resting(e.price),
                ...(e.rest === undefined ? [] : [resting(e.rest)]),
                ...(e.worst === undefined
                  ? []
                  : [
                      (size: number): VenuePart => ({
                        entries: [],
                        lots: [{ size, price: e.worst as number, id: e.id }],
                        brackets: bracket === undefined ? [] : [{ price: bracket, size }],
                      }),
                    ]),
              ];
              return [
                ...places.map((place) => place(e.size)),
                ...places.flatMap((a, i) =>
                  places.slice(i + 1).map((b) => {
                    const [x, y] = [a(e.size / 2), b(e.size / 2)];
                    return {
                      entries: [...x.entries, ...y.entries],
                      lots: [...x.lots, ...y.lots],
                      brackets: [...x.brackets, ...y.brackets],
                    };
                  }),
                ),
              ];
            }),
          ];
        });
        // A market rider may never fill, or fill one lot, half, or wholly before the price walk.
        if (rider > 0)
          options.push([
            none,
            ...[...new Set([market.precision.amount, Math.max(market.precision.amount, rider / 2), rider])].map(
              (size) => ({ ...none, lots: [{ size, price: riderFill, id: 'rider' }] }),
            ),
          ]);
        options.push(...reserved.map(reservationWorlds));
        let combos: VenuePart[][] = [[]];
        for (const option of options) combos = combos.flatMap((chosen) => option.map((world) => [...chosen, world]));
        let worst = 0;
        for (const chosen of combos.reverse()) {
          const lots = chosen.flatMap((world) => world.lots);
          for (const dropOnFlat of ['all', 'brackets', false] as const) {
            const walked = walkVenue({
              isLong,
              fee: FEE,
              buffer: BUFFER,
              held: [{ size: held, price: 100, id: 'held' }, ...lots],
              closed: lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
              stops: live,
              brackets: chosen.flatMap((world) => world.brackets),
              allBracketOrders: true,
              entries: chosen.flatMap((world) => world.entries),
              mode: 'wholeStops',
              dropOnFlat,
              mixed: true,
              partial: market.precision.amount,
              lossOnly: true,
            });
            worst = Math.max(worst, walked.loss);
            if (worst === Infinity) return worst;
          }
        }
        return worst;
      };
      const fail = (what: string) =>
        new Error(`run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, held, stops, entries, reserved, rider })}`);
      const floor = readEnforcedRiskVenueFloor(book(), side);
      if (floor === null) throw fail('no floor');
      const before = truth();
      if (floor > before + 1e-6 * (1 + entries.length)) throw fail(`the floor ${floor} exceeds the venue ${before}`);
      stats.floors++;
      if (floor === Infinity) stats.unbounded++;
      else if (floor > -Infinity) stats.finite++;
      if (held === 0) stats.flat++;
      if (entries.some((e) => e.worst !== undefined)) stats.worstFill++;
      if (entries.some((e) => e.rest !== undefined)) stats.latestRest++;
      if (entries.some((e) => e.bracket === 'unread')) stats.unread++;
      if (stops.some((s) => s.limit !== undefined)) stats.limits++;
      if (rider > 0) stats.riders++;
      // one edit: closer, farther or resized, never past the market (the stop-edit property moves stops there, TEAL-495)
      const target = stops[pick(stops.length)];
      const from = at(target.price);
      const roll = random();
      let toPrice = target.price;
      let toSize = target.size;
      if (roll < 0.35) toPrice = at(Math.min(99.5, from + 0.5 + pick(10)));
      else if (roll < 0.7) toPrice = at(Math.max(70, from - 0.5 - pick(10)));
      else {
        toSize = target.size === 'whole' || random() < 0.5 ? [0.5, 1, 2, 3][pick(4)] : 'whole';
        if (random() < 0.5) toPrice = at(Math.min(99.5, from + pick(10) - 5));
      }
      if (toPrice === target.price && toSize === target.size) continue;
      const edit = {
        orderId: target.id,
        fromPrice: target.price,
        toPrice,
        fromNativeSize: target.size,
        toNativeSize: toSize,
        reduceOnly: true,
      };
      const decision = decideStopEdit(book(), side, edit, random() < 0.5 ? 'snap' : 'refuse');
      stats.edits++;
      if (decision.kind === 'refuse') continue;
      stats.admitted++;
      target.price = decision.kind === 'snap' ? decision.price : toPrice;
      target.size = decision.kind === 'snap' && decision.nativeSize !== undefined ? decision.nativeSize : toSize;
      const now = truth();
      if (now > Math.max(MAX, before) + 1e-6 * (1 + entries.length)) {
        throw fail(`${JSON.stringify(edit)} (${decision.kind}) raises the venue from ${before} to ${now}`);
      }
    }
    expect(stats.floors).toBe(RUNS);
    expect(stats.finite).toBeGreaterThan(RUNS / 5);
    expect(stats.unbounded).toBeGreaterThan(RUNS / 20);
    expect(stats.flat).toBeGreaterThan(RUNS / 10);
    expect(stats.worstFill).toBeGreaterThan(RUNS / 5);
    expect(stats.latestRest).toBeGreaterThan(RUNS / 10);
    expect(stats.unread).toBeGreaterThan(RUNS / 5);
    expect(stats.ties).toBeGreaterThan(RUNS / 10);
    expect(stats.limits).toBeGreaterThan(RUNS / 5);
    expect(stats.riders).toBeGreaterThan(RUNS / 10);
    expect(stats.earlier).toBeGreaterThan(RUNS / 20);
    expect(stats.reserved).toBeGreaterThan(RUNS / 10);
    expect(stats.admitted).toBeGreaterThan(RUNS / 10);
  });

  describe('TEAL-495: a stop past the market fires at once, and the gate prices it there', () => {
    // The stop-edit property's books (long space, market 60,000), regenerated from it at seed 22,100,001 and pinned long
    // and short: a short mirrors each price around 60,000
    type PinnedStop = { id: string; price: number; size: number | 'whole'; limit?: number };
    type PinnedEntry = { id: string; price: number; size: number; bracket: number | 'none' };
    type Pinned = {
      MAX: number;
      held: number;
      stops: PinnedStop[];
      entries: PinnedEntry[];
      reserved: Reservation504[];
      record: number;
    };
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const tickMarket = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const mirror = (pinned: Pinned): Pinned => {
      const m = (x: number) => 120_000 - x;
      const opt = (x: number | undefined) => (x === undefined ? undefined : m(x));
      return {
        ...pinned,
        stops: pinned.stops.map((s) => ({
          ...s,
          price: m(s.price),
          ...(s.limit === undefined ? {} : { limit: m(s.limit) }),
        })),
        entries: pinned.entries.map((e) => ({
          ...e,
          price: m(e.price),
          bracket: e.bracket === 'none' ? 'none' : m(e.bracket),
        })),
        reserved: pinned.reserved.map(
          (r) =>
            Object.fromEntries(
              Object.entries({
                ...r,
                price: m(r.price),
                rest: opt(r.rest),
                worst: opt(r.worst),
                bracket: opt(r.bracket),
                restBracket: opt(r.restBracket),
              }).filter(([, v]) => v !== undefined),
            ) as Reservation504,
        ),
        record: m(pinned.record),
      };
    };
    const bookOf = (p: Pinned, isLong: boolean): EnforcedRiskBook => {
      const side = isLong ? LONG : SHORT;
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      return {
        ...enforcedRiskBook({
          market: tickMarket,
          maxLoss: { kind: 'amount', value: p.MAX },
          positions: p.held > 0 ? [openPosition(side, p.held, 60_000, tickMarket)] : [],
          extraEntries: p.reserved.flatMap((r) => reservedEntries(r, entrySide, isLong)),
          orders: [
            ...p.stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...p.entries.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          farthestBrackets: isLong ? { long: p.record } : { short: p.record },
        }),
        bracketStopOf: (order: Order) =>
          p.entries.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      };
    };
    /**
     * The property's venue truth: every world of `walkVenue` over the entries kept and the reservations' terms. What
     * fills at once does so at the market in either order, or with `first`, a stop or an entry first.
     */
    const venueOf = (p: Pinned, isLong: boolean, first?: 'stop' | 'entry') => {
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const later = 60_000 + (isLong ? -0.001 : 0.001);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const exitOf = (s: PinnedStop) => {
        if (!after(s.price, 60_000)) return exitAt(60_000);
        const fill = exitAt(s.price);
        return s.limit !== undefined && after(s.limit, fill) ? s.limit : fill;
      };
      const wrongSide = (s: PinnedStop) =>
        s.limit !== undefined && (after(s.price, s.limit) || (!after(s.price, 60_000) && after(60_000, s.limit)));
      // what fills at once, a stop past the market and an entry at or past it, does so at the market, in either order
      const atMarket = (price: number) => !after(price, 60_000);
      const live = p.stops
        .filter((s) => !wrongSide(s))
        .map((s) => ({
          price: atMarket(s.price) ? (first === 'entry' ? later : 60_000) : s.price,
          size: s.size,
          exit: exitOf(s),
        }));
      let worst = 0;
      for (let mask = 0; mask < 1 << p.entries.length; mask++) {
        const kept = p.entries
          .filter((_, i) => mask & (1 << i))
          .map((e) => ({ ...e, bracket: typeof e.bracket === 'number' ? e.bracket : undefined }));
        for (const terms of reservationCombos(p.reserved)) {
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const drop of [false, 'brackets', 'all'] as const) {
              const { loss } = walkVenue({
                isLong,
                fee: FEE,
                buffer: BUFFER,
                held: [{ size: p.held, price: 60_000, id: 'held' }, ...terms.lots],
                closed: terms.lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
                stops: live,
                brackets: terms.brackets,
                entries: [...kept, ...terms.entries].map((e) =>
                  atMarket(e.price) ? { ...e, at: first === 'stop' ? later : 60_000 } : e,
                ),
                mode,
                dropOnFlat: drop,
              });
              worst = Math.max(worst, loss);
            }
          }
        }
      }
      return worst;
    };
    const withStop = (p: Pinned, id: string, price: number, size?: number | 'whole'): Pinned => ({
      ...p,
      stops: p.stops.map((s) => (s.id === id ? { ...s, price, ...(size === undefined ? {} : { size }) } : s)),
    });

    // run 36,906: a sized stop moved past the market at step 4, then back to the loss side at step 5
    const book36906: Pinned = {
      MAX: 50,
      held: 0.043,
      stops: [
        { id: 'full', price: 59_585, size: 0.014, limit: 56_656 },
        { id: 'wrong', price: 59_436, size: 'whole', limit: 59_466 },
        { id: 'sized2', price: 60_001.25, size: 0.034 },
      ],
      entries: [
        { id: 'e2', price: 58_030.5, size: 0.003, bracket: 56_307.75 },
        { id: 'e1', price: 58_325.5, size: 0.026, bracket: 57_380.75 },
      ],
      reserved: [
        {
          id: 'r1',
          shape: 'older',
          price: 59_821.25,
          size: 0.028,
          rest: 59_709.25,
          bracket: 56_991.75,
          restBracket: 59_066.75,
        },
      ],
      record: 56_307.75,
    };
    // run 38,971: a sized stop made larger and moved past the market at step 1, beside a reservation that may have
    // filled unheard
    const book38971: Pinned = {
      MAX: 100,
      held: 0.012,
      stops: [
        { id: 'full', price: 59_052, size: 'whole', limit: 59_032 },
        { id: 'sized', price: 60_023.25, size: 0.052 },
        { id: 'wrong', price: 59_473, size: 'whole', limit: 59_501 },
      ],
      entries: [
        { id: 'e2', price: 59_697.5, size: 0.01, bracket: 'none' },
        { id: 'e1', price: 59_449.5, size: 0.02, bracket: 59_079.75 },
      ],
      reserved: [
        {
          id: 'r1',
          shape: 'older',
          price: 57_203.5,
          size: 0.027,
          rest: 57_530.5,
          worst: 57_530.5,
          bracket: 55_815.75,
          restBracket: 57_374.75,
        },
      ],
      record: 55_815.75,
    };

    // seed 55,100,001 run 6,872 (found short): a whole stop-limit moved onto the market at 60,000, then back to the loss
    // side; at the market it fires at once too, its limit marketable
    const book6872: Pinned = {
      MAX: 20,
      held: 0.053,
      stops: [
        { id: 'full', price: 60_000, size: 'whole', limit: 59_401 },
        { id: 'sized', price: 58_839.25, size: 0.03 },
      ],
      entries: [],
      reserved: [],
      record: 59_445,
    };

    // rule B: a stop moved closer at its size, exiting at the market, across no price where an entry may fill, is
    // strictly risk-reducing and is admitted as-is, whatever the data; openings beside a stop past the market still refuse
    const atOnceBook: Pinned = {
      MAX: 100,
      held: 0.02,
      stops: [
        { id: 'full', price: 59_000, size: 'whole' },
        { id: 'sized', price: 60_010.25, size: 0.02 },
      ],
      entries: [
        { id: 'e1', price: 58_000.5, size: 0.01, bracket: 57_000.75 },
        // on the profit side of the market it fills at once, before or after the stop past the market
        { id: 'now', price: 60_050.5, size: 0.01, bracket: 59_500.75 },
      ],
      reserved: [],
      record: 57_000.75,
    };
    // seed 2,100,001 run 2,516 (review A of #4216): a whole stop past the market beside a reservation that may have
    // filled unheard, resting at 57,548.5
    const book2516: Pinned = {
      MAX: 50,
      held: 0.041,
      stops: [
        { id: 'full', price: 60_059, size: 'whole' },
        { id: 'far', price: 57_465, size: 'whole' },
      ],
      entries: [],
      reserved: [{ id: 'r1', shape: 'unheard', price: 57_548.5, size: 0.026, worst: 58_015.5 }],
      record: 59_797,
    };
    // review B of #4216: a stop-limit whose limit is past the market rests there once fired, and closes nothing
    const restingLimitBook: Pinned = {
      MAX: 100,
      held: 0.02,
      stops: [
        { id: 'full', price: 59_000, size: 'whole' },
        { id: 'sl', price: 59_990, size: 'whole', limit: 60_010 },
      ],
      entries: [{ id: 'e1', price: 58_500.5, size: 0.01, bracket: 58_000.75 }],
      reserved: [],
      record: 58_000.75,
    };

    for (const isLong of [true, false]) {
      const side = isLong ? LONG : SHORT;
      const sideOf = (p: Pinned) => (isLong ? p : mirror(p));
      const edit = (p: Pinned, id: string, toPrice: number, toNativeSize?: number | 'whole') => {
        const stop = p.stops.find((s) => s.id === id) as PinnedStop;
        return {
          orderId: id,
          fromPrice: stop.price,
          toPrice,
          fromNativeSize: stop.size,
          toNativeSize: toNativeSize ?? stop.size,
          reduceOnly: true,
        };
      };
      const named = (p: Pinned, ...ids: string[]) =>
        ids.map((id) => {
          const entry = p.entries.find((e) => e.id === id);
          const reserved = p.reserved.find((r) => r.id === id) as Reservation504;
          return entry
            ? { orderId: id, side: isLong ? OrderSide.Buy : OrderSide.Sell, price: entry.price, nativeSize: entry.size }
            : {
                orderId: id,
                side: isLong ? OrderSide.Buy : OrderSide.Sell,
                price: reserved.price,
                nativeSize: reserved.size,
              };
        });

      it(`${side}: run 36,906, a sized stop moved back from past the market that raises the venue is refused`, () => {
        const past = sideOf(book36906);
        const back = sideOf(withStop(book36906, 'sized2', 59_990.25));
        // master admitted it: the venue went 196.68 → 197.01 long, 197.22 → 197.55 short, past a max loss of 50
        const [before, after] = isLong ? [196.68, 197.01] : [197.22, 197.55];
        expect(venueOf(past, isLong)).toBeCloseTo(before, 2);
        expect(venueOf(back, isLong)).toBeCloseTo(after, 2);
        const moveBack = edit(past, 'sized2', back.stops[2].price);
        for (const mode of ['refuse', 'snap'] as const) {
          expect(decideStopEdit(bookOf(past, isLong), side, moveBack, mode)).toEqual({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
            maxLossPrice: null,
            messageInfo: expect.any(Object),
            message: 'Stop not moved: that price risks more than the max loss.',
          });
        }
        // the gate counts at least the venue before and after
        expect(readEnforcedRiskBudget(bookOf(past, isLong), side)?.committedLoss).toBe(Infinity);
        expect(readEnforcedRiskBudget(bookOf(back, isLong), side)?.committedLoss).toBe(Infinity);
      });

      it(`${side}: run 36,906, moving that stop past the market closes the trade, naming the entries to cancel`, () => {
        const loss = sideOf(withStop(book36906, 'sized2', 59_821.25, 0.03));
        expect(
          decideStopEdit(
            bookOf(loss, isLong),
            side,
            edit(loss, 'sized2', sideOf(book36906).stops[2].price, 0.034),
            'refuse',
          ),
        ).toEqual({
          kind: 'allow',
          warning: {
            messageInfo: expect.any(Object),
            message: expect.stringMatching(
              /^Past the market this stop fires at once\. The resting entries .* may then fill without it\. Cancel them if the trade is done\.$/,
            ),
            entries: named(loss, 'e2', 'e1', 'r1'),
          },
        });
      });

      it(`${side}: seed 55,100,001 run 6,872, a stop at the market moved back that raises the venue is refused`, () => {
        const at = sideOf(book6872);
        const back = sideOf(withStop(book6872, 'full', 59_508));
        // the gate read the stop at the market as exiting at its far limit, so the move back passed: 3.18 → 33.35 short
        expect(venueOf(at, isLong)).toBeLessThan(20);
        expect(venueOf(back, isLong)).toBeGreaterThan(20);
        expect(readEnforcedRiskBudget(bookOf(at, isLong), side)?.committedLoss).toBeLessThan(20);
        expect(decideStopEdit(bookOf(at, isLong), side, edit(at, 'full', back.stops[0].price), 'refuse')).toMatchObject(
          {
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          },
        );
      });

      it(`${side}: run 38,971, beside what may have filled unheard a stop past the market reads no budget, and refuses`, () => {
        const past = sideOf(book38971);
        // master counted 213.52 beside an unbounded venue: the unheard fill's bracket goes with the flat the stop leaves
        expect(venueOf(past, isLong)).toBe(Infinity);
        expect(readEnforcedRiskBudget(bookOf(past, isLong), side)).toBeNull();
        const refusedPastMarket = {
          kind: 'refuse',
          reason: 'pastMarket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message:
            'Stop not moved. A stop loss on this side is past the market and fires at once. Retry when the position updates.',
        };
        // moved back to the loss side, or another stop moved closer beside it: the walk cannot price either
        expect(
          decideStopEdit(
            bookOf(past, isLong),
            side,
            edit(past, 'sized', sideOf(withStop(book38971, 'sized', 59_108.25)).stops[1].price),
            'refuse',
          ),
        ).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
        expect(
          decideStopEdit(
            bookOf(past, isLong),
            side,
            edit(past, 'full', sideOf(withStop(book38971, 'full', 59_940)).stops[0].price),
            'refuse',
          ),
        ).toEqual(refusedPastMarket);
        // an opening sent now fills after that stop has fired
        expect(
          decideEnforcedRisk(bookOf(past, isLong), {
            side: isLong ? OrderSide.Buy : OrderSide.Sell,
            positionSide: side,
            legs: [{ price: 60_000, nativeSize: 0.001, marketFilled: true }],
          }),
        ).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
      });

      const opening = (size = 0.001) => ({
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        positionSide: side,
        legs: [{ price: 60_000, nativeSize: size, marketFilled: true }],
      });
      const close = {
        side: isLong ? OrderSide.Sell : OrderSide.Buy,
        positionSide: side,
        reduceOnly: true,
        legs: [{ price: 60_000, nativeSize: 0.005, marketFilled: true }],
      };
      /** Cancels never reach the gate: a cancelled entry leaves the book, and nothing the gate decides refuses that. */
      const cancelled = (book: EnforcedRiskBook, id: string): EnforcedRiskBook => ({
        ...book,
        orders: book.orders.filter((o) => o.id !== id),
        extraEntries: (book.extraEntries ?? []).filter((e) => e.id !== id),
      });

      it(`${side}: run 38,971, beside what may have filled unheard a stop moved closer is admitted (rule B)`, () => {
        const past = sideOf(book38971);
        // the stop-limit's limit stays within the buffer of its new trigger, and no entry fills in between
        const closer = edit(past, 'full', sideOf(withStop(book38971, 'full', 59_060)).stops[0].price);
        expect(decideStopEdit(bookOf(past, isLong), side, closer, 'refuse')).toEqual({ kind: 'allow' });
        expect(decideStopEdit(bookOf(past, isLong), side, closer, 'snap')).toEqual({ kind: 'allow' });
        // cancels and closes go through; an opening still refuses `pastMarket`. Without the reservation r1, which may
        // have filled unheard, the trade can be modelled. The strict walk reads the stopless e2 unbounded and warned so
        // here until TEAL-525 (PR #4291's merge with master): every venue world is bounded (17.15 of 100, short 17.23,
        // which the listing reads exactly), so the decision, like the budget, carries no unbounded warning
        const noR1 = { ...withStop(book38971, 'full', 59_060), reserved: [] };
        expect(readEnforcedRiskBudget(bookOf(sideOf(noR1), isLong), side)).not.toHaveProperty('warning');
        expect(readEnforcedRiskBudget(bookOf(sideOf(noR1), isLong), side)?.committedLoss).toBeCloseTo(
          venueOf(sideOf(noR1), isLong),
          4,
        );
        for (const id of ['e1', 'e2', 'r1']) {
          expect(decideStopEdit(cancelled(bookOf(past, isLong), id), side, closer, 'refuse')).toEqual({ kind: 'allow' });
        }
        expect(decideEnforcedRisk(bookOf(past, isLong), close)).toEqual({ kind: 'allow', why: 'reducing' });
        expect(decideEnforcedRisk(bookOf(past, isLong), opening())).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
        expect(decideEnforcedRisk(cancelled(bookOf(past, isLong), 'e1'), opening())).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
      });

      it(`${side}: run 2,516, a stop moved closer across a reservation it strands is refused; short of it, admitted`, () => {
        const past = sideOf(book2516);
        const across = sideOf(withStop(book2516, 'far', 57_599));
        // admitted, it would strand the reservation past the last stop: 6.87 (short 7.07) to unbounded
        expect(venueOf(past, isLong)).toBeCloseTo(isLong ? 6.87 : 7.07, 2);
        expect(venueOf(across, isLong)).toBe(Infinity);
        expect(decideStopEdit(bookOf(past, isLong), side, edit(past, 'far', across.stops[1].price), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'pastMarket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message:
            'Stop not moved. A stop loss on this side is past the market and fires at once. Retry when the position updates.',
        });
        const short = sideOf(withStop(book2516, 'far', 57_500));
        expect(venueOf(short, isLong)).toBeLessThanOrEqual(venueOf(past, isLong));
        for (const mode of ['refuse', 'snap'] as const) {
          expect(decideStopEdit(bookOf(past, isLong), side, edit(past, 'far', short.stops[1].price), mode)).toEqual({
            kind: 'allow',
          });
        }
        // cancelling the reservation lets the edit across it through
        expect(
          decideStopEdit(
            cancelled(bookOf(past, isLong), 'r1'),
            side,
            edit(past, 'far', across.stops[1].price),
            'refuse',
          ),
        ).toEqual({ kind: 'allow' });
      });

      it(`${side}: a close by stop names no entry whose cancel is already in flight`, () => {
        const past = sideOf(withStop(book36906, 'sized2', 59_821.25, 0.03));
        const base = bookOf(past, isLong);
        const book = {
          ...base,
          orders: base.orders.map((o) => (o.id === 'e1' ? { ...o, status: OrderStatus.Canceling } : o)),
        };
        const decision = decideStopEdit(
          book,
          side,
          edit(past, 'sized2', sideOf(book36906).stops[2].price, 0.034),
          'refuse',
        );
        expect(decision).toMatchObject({ kind: 'allow', warning: { entries: named(past, 'e2', 'r1') } });
      });

      it(`${side}: beside an at-once entry and a stop past the market, a stop moved closer is admitted (rule B)`, () => {
        const book = sideOf(atOnceBook);
        const moved = sideOf(withStop(atOnceBook, 'full', 59_500));
        const closer = edit(book, 'full', moved.stops[0].price);
        expect(readEnforcedRiskBudget(bookOf(book, isLong), side)).toBeNull();
        expect(decideStopEdit(bookOf(book, isLong), side, closer, 'refuse')).toEqual({ kind: 'allow' });
        // the venue walks `now` filling before the stop past the market and after it, and either order prices apart
        for (const p of [book, moved]) {
          const [stopFirst, entryFirst] = [venueOf(p, isLong, 'stop'), venueOf(p, isLong, 'entry')];
          expect(stopFirst).toBeCloseTo(isLong ? 18.45 : 18.54, 2);
          expect(entryFirst).toBeCloseTo(isLong ? 28.42 : 28.54, 2);
          expect(venueOf(p, isLong)).toBe(Math.max(stopFirst, entryFirst));
        }
        expect(venueOf(moved, isLong, 'stop')).toBeLessThanOrEqual(venueOf(book, isLong, 'stop'));
        expect(venueOf(moved, isLong)).toBeLessThanOrEqual(venueOf(book, isLong));
        // across the resting entry it is modelled, and the stop past the market leaves it unpriced
        const across = edit(book, 'full', sideOf(withStop(atOnceBook, 'full', 58_100)).stops[0].price);
        expect(decideStopEdit(bookOf(book, isLong), side, across, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
        for (const id of ['e1', 'now']) {
          expect(decideStopEdit(cancelled(bookOf(book, isLong), id), side, closer, 'refuse')).toEqual({
            kind: 'allow',
          });
        }
        expect(decideEnforcedRisk(bookOf(book, isLong), close)).toEqual({ kind: 'allow', why: 'reducing' });
        expect(decideEnforcedRisk(bookOf(book, isLong), opening())).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
      });

      it(`${side}: in a book the gate cannot model, a stop moved closer is admitted (rule B)`, () => {
        const book = sideOf(atOnceBook);
        const closer = edit(book, 'full', sideOf(withStop(atOnceBook, 'full', 59_500)).stops[0].price);
        const unpriced = { ...bookOf(book, isLong), referencePrice: Number.NaN };
        const unloaded = { ...bookOf(book, isLong), positionsLoaded: false };
        const badBuffer = { ...bookOf(book, isLong), policy: { ...bookOf(book, isLong).policy, bufferBps: -1 } };
        for (const gap of [unpriced, unloaded, badBuffer] as EnforcedRiskBook[]) {
          expect(decideStopEdit(gap, side, closer, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(cancelled(gap, 'e1'), side, closer, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideEnforcedRisk(gap, close)).toEqual({ kind: 'allow', why: 'reducing' });
          expect(decideEnforcedRisk(gap, opening())).toMatchObject({ kind: 'refuse' });
        }
        // the same edit across the resting entry is still refused with the gap
        const across = edit(book, 'full', sideOf(withStop(atOnceBook, 'full', 58_100)).stops[0].price);
        expect(decideStopEdit(unpriced, side, across, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'noPrice' });
        expect(decideStopEdit(unloaded, side, across, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'unknownSize',
        });
      });

      /** Long 0.02 @ 60,000 stopped whole at 59,000 (a short mirrored), max loss 100, beside `extra`. */
      const stoppedBook = (...extra: Order[]) => {
        const m = (x: number) => (isLong ? x : 120_000 - x);
        return enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 0.02, 60_000)],
          orders: [stopOrder(side, m(59_000), 0, { id: 'sl' }), ...extra],
        });
      };
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const farther = {
        orderId: 'sl',
        fromPrice: at(59_000),
        toPrice: at(50_000),
        fromNativeSize: 'whole' as const,
        toNativeSize: 'whole' as const,
        reduceOnly: true,
      };

      it(`${side}: a take profit past the market is no stop: it is left out of the walk, as before TEAL-495`, () => {
        const plain = stoppedBook();
        for (const type of [OrderType.TakeProfit, OrderType.Conditional]) {
          const book = stoppedBook(stopOrder(side, at(61_000), 0, { id: 'tp', type, close: true }));
          // walked as a stop at the market it priced 1.2 and let the stop move 10,000 farther, to a loss of 200
          const budget = readEnforcedRiskBudget(book, side);
          expect(budget?.committedLoss).toBeGreaterThan(20);
          expect(budget).toEqual(readEnforcedRiskBudget(plain, side));
          for (const mode of ['refuse', 'snap'] as const) {
            expect(decideStopEdit(book, side, farther, mode)).toEqual(decideStopEdit(plain, side, farther, mode));
          }
          expect(decideStopEdit(book, side, farther, 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
          // nor does it mark the side past the market for an opening
          expect(decideEnforcedRisk(book, opening())).toEqual(decideEnforcedRisk(plain, opening()));
          expect(decideEnforcedRisk(book, opening())).not.toMatchObject({ reason: 'pastMarket' });
        }
        // a stop there fires at once and closes the trade: the stop behind it is moot, and an opening may land either side
        const stop = stoppedBook(stopOrder(side, at(61_000), 0, { id: 'past' }));
        expect(readEnforcedRiskBudget(stop, side)?.committedLoss).toBeLessThan(2);
        expect(decideStopEdit(stop, side, farther, 'refuse')).toEqual({ kind: 'allow' });
        expect(decideEnforcedRisk(stop, opening())).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
        const trailing = stoppedBook(stopOrder(side, at(61_000), 0, { id: 'past', type: OrderType.TrailingStopLoss }));
        expect(decideEnforcedRisk(trailing, opening())).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
      });

      it(`${side}: a stop past the market that closes nothing there marks nothing`, () => {
        const plain = stoppedBook();
        const closesNothing = [
          // sized, with nothing left to close
          stopOrder(side, at(60_010), 0.01, { id: 'spent', remaining: 0 }),
          // a stop-limit whose limit is beyond the market: fired, it rests there unfilled
          stopOrder(side, at(60_010), 0, { id: 'rests', extra: { conditionalOrderPrice: at(60_020) } }),
        ];
        for (const order of closesNothing) {
          const book = stoppedBook(order);
          expect(readEnforcedRiskBudget(book, side)).toEqual(readEnforcedRiskBudget(plain, side));
          expect(decideEnforcedRisk(book, opening())).toEqual(decideEnforcedRisk(plain, opening()));
          expect(decideEnforcedRisk(book, opening())).not.toMatchObject({ kind: 'refuse' });
        }
        // one that closes size still does
        const live = stoppedBook(stopOrder(side, at(60_010), 0.01, { id: 'live' }));
        expect(decideEnforcedRisk(live, opening())).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
      });

      it(`${side}: a stop-limit moved past the market with its limit beyond it is no close, and is modelled`, () => {
        const book = sideOf(restingLimitBook);
        const past = sideOf(withStop(restingLimitBook, 'sl', 60_020));
        const move = edit(book, 'sl', past.stops[1].price);
        // fired, it rests past the market and closes nothing, as before the edit: it changes no risk and passes (TEAL-493)
        expect(venueOf(past, isLong)).toBeCloseTo(venueOf(book, isLong), 9);
        expect(decideStopEdit(bookOf(book, isLong), side, move, 'refuse')).toEqual({ kind: 'allow' });
        // with nothing resting the model holds no stop either way, and the edit passes with no close warning
        expect(decideStopEdit(cancelled(bookOf(book, isLong), 'e1'), side, move, 'refuse')).toEqual({ kind: 'allow' });
        // a limit short of the market is still a close by stop
        const marketable = sideOf({
          ...restingLimitBook,
          stops: [restingLimitBook.stops[0], { id: 'sl', price: 59_990, size: 'whole', limit: 59_980 }],
        });
        expect(
          decideStopEdit(bookOf(marketable, isLong), side, edit(marketable, 'sl', past.stops[1].price), 'refuse'),
        ).toMatchObject({ kind: 'allow', warning: { entries: named(marketable, 'e1') } });
      });
    }
  });
});

describe('TEAL-559: a Partial bracket survives beside a later Full bracket', () => {
  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
    const record = (side: PositionSide, price: number) => (side === LONG ? { long: price } : { short: price });
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 0.01 } };
    // An opening for 2 with a Partial stop at 86, a Full position stop at 90, a buy at 88 with a Full stop at 75 and a buy
    // at 86 with none. If the Partial outlives the flat at 90 (Bybit cancels it, TEAL-587; the gate does not rely on that),
    // it closes the 88 buy at 86 beside its Full bracket, which goes with the position: the 86 buy fills unstopped.
    const world = (extra: Partial<Parameters<typeof walkVenue>[0]> = {}) =>
      walkVenue({
        isLong,
        fee: 0,
        buffer: 0,
        held: [{ size: 2, price: 100, id: 'opening' }],
        stops: [{ price: at(90), exit: at(90), size: 'whole', position: true }],
        brackets: [{ price: at(86), size: 2, scope: 'order' }],
        entries: [
          { id: 'full', price: at(88), size: 1, bracket: at(75), scope: 'position' },
          { id: 'bare', price: at(86), size: 1 },
        ],
        mode: 'wholeStops',
        mixed: true,
        dropOnFlat: 'brackets',
        ...extra,
      });

    it(`${side}: the oracle walks the surviving Partial world`, () => {
      const walked = world();
      expect(walked.loss).toBe(Infinity);
      expect([...walked.stranded]).toEqual(['bare']);
      // replaced by the Full bracket, the Partial is gone and the Full bracket at 75 closes the bare buy (44); with the 88
      // buy's own stop Partial too, that stop survives the flat and closes it (33)
      expect(world({ mixed: false }).loss).toBe(44);
      expect(
        world({
          entries: [
            { id: 'full', price: at(88), size: 1, bracket: at(75), scope: 'order' },
            { id: 'bare', price: at(86), size: 1 },
          ],
        }).loss,
      ).toBe(33);
      // a fill of the 88 buy in part leaves the same Partial flattening the trade
      expect(world({ partial: 0.5 }).loss).toBe(Infinity);
    });

    it(`${side}: the listing keeps a resting Partial beside the Full bracket of an entry filling after it`, () => {
      // Review of #4278: O (95, stop 80) fills before E (92, stop 75). E's Full bracket replaces the whole stop at 50 and
      // leaves O's Partial working; the sized stops at 85 and 83 and the Partial at 80 flatten the trade, the Full
      // bracket goes with the position, and the bare buy at 78 fills unstopped.
      const book = {
        ...enforcedRiskBook({
          market: { ...market, precision: { amount: 1, price: 0.01 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 200 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(85), 1, { id: 's85' }),
            stopOrder(side, at(83), 1, { id: 's83' }),
            stopOrder(side, at(50), 0, { id: 'whole' }),
            limitEntry(side, at(95), 1, { id: 'O', stopLoss: at(80) }),
            limitEntry(side, at(92), 1, { id: 'E', stopLoss: at(75) }),
            limitEntry(side, at(78), 1, { id: 'F' }),
          ],
          farthestBrackets: record(side, at(75)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'F' ? null : undefined),
      };
      const worlds = listExactVenueWorlds(book, side);
      expect(worlds).toBeDefined();
      const keeps = (world: NonNullable<typeof worlds>[number], entry: string) => {
        const scope = world.scopes[entry];
        return scope !== undefined && scope !== 'perOrder' && scope.keepsPartials;
      };
      const survived = worlds!.find(
        (world) =>
          world.scopes['entry:0'] === 'perOrder' &&
          keeps(world, 'entry:1') &&
          (world.scopes['entry:1'] as { replaces: readonly string[] }).replaces.length === 0 &&
          world.loss === Infinity,
      );
      expect(survived).toBeDefined();
      expect(
        walkVenue({
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [
            { price: at(85), exit: at(85), size: 1 },
            { price: at(83), exit: at(83), size: 1 },
            { price: at(50), exit: at(50), size: 'whole' },
          ],
          entries: [
            { id: 'O', price: at(95), size: 1, bracket: at(80), scope: 'order' },
            { id: 'E', price: at(92), size: 1, bracket: at(75), scope: 'position' },
            { id: 'F', price: at(78), size: 1 },
          ],
          mode: 'wholeStops',
          mixed: true,
          dropOnFlat: 'brackets',
        }).stranded,
      ).toEqual(new Set(['F']));
      const add = isLong ? marketBuy(100, 1, { attachedStop: at(99) }) : marketSell(100, 1, { attachedStop: at(99) });
      expect(decide(book, add).kind).toBe('refuse');
    });

    it(`${side}: the gate refuses an add beside that Bybit book`, () => {
      const book = {
        ...enforcedRiskBook({
          market,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 200 },
          orders: [
            stopOrder(side, at(90), 0, { id: 'fullStop', extra: { stopScope: OrderStopScope.Position } }),
            limitEntry(side, at(88), 1, { id: 'full', stopLoss: at(75) }),
            limitEntry(side, at(86), 1, { id: 'bare' }),
          ],
          farthestBrackets: record(side, at(75)),
          extraEntries: [
            { side: entrySide, price: 100, nativeSize: 2, marketFilled: true, stop: at(86), filled: true },
          ],
        }),
        bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
      };
      expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
      const decision = decide(
        book,
        isLong ? marketBuy(100, 1, { attachedStop: at(99) }) : marketSell(100, 1, { attachedStop: at(99) }),
      );
      expect(decision).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
    });

    it(`${side}: one Full stop beside entries with their own stops caps at the most the venue holds`, () => {
      // What Auto SL leaves on Bybit (TEAL-1076). A surviving Partial flattens some fills of a later entry and not others;
      // giving up on the listing there capped this at 0.5, though 1 is within the max loss.
      const entries = [
        { id: 'far', price: at(95), size: 2, bracket: at(80.25) },
        { id: 'near', price: at(99), size: 1, bracket: at(98.25) },
        { id: 'mid', price: at(97), size: 1, bracket: at(88.25) },
      ];
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 116 },
        positions: [openPosition(side, 2, 100, market)],
        orders: [
          stopOrder(side, at(93), 0, { id: 'fullStop', extra: { stopScope: OrderStopScope.Position } }),
          ...entries.map(({ id, price, size, bracket }) => limitEntry(side, price, size, { id, stopLoss: bracket })),
        ],
        farthestBrackets: record(side, at(80.25)),
      });
      const decision = decide(
        book,
        isLong ? marketBuy(100, 3, { attachedStop: at(94) }) : marketSell(100, 3, { attachedStop: at(94) }),
      );
      const truthAt = (admitted: number) =>
        Math.max(
          ...Array.from({ length: admitted / 0.5 }, (_, i) => (i + 1) * 0.5).flatMap((opened) =>
            ([false, 'brackets', 'all'] as const).map(
              (dropOnFlat) =>
                walkVenue({
                  isLong,
                  fee: 0,
                  buffer: 0,
                  held: [
                    { size: 2, price: 100, id: 'held' },
                    { size: opened, price: 100, id: 'opening' },
                  ],
                  stops: [{ price: at(93), exit: at(93), size: 'whole', position: true }],
                  brackets: [{ price: at(94), size: opened }],
                  entries,
                  mode: 'wholeStops',
                  mixed: true,
                  partial: 0.5,
                  cancellable: true,
                  dropOnFlat,
                }).loss,
            ),
          ),
        );
      expect(decision).toMatchObject({ kind: 'cap', availableSize: 1 });
      expect(truthAt(1)).toBeLessThanOrEqual(116);
      expect(truthAt(1.5)).toBeGreaterThan(116);
    });

    it(`${side}: a farther stop passes where each outcome after is matched by some outcome before, not all by one`, () => {
      const [from, to] = [at(84), at(80)];
      const entry = { id: 'entry', price: at(99), size: 2, bracket: at(85.25) };
      const position = { extra: { stopScope: OrderStopScope.Position } };
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 18 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [
          stopOrder(side, from, 0, { id: 'full', ...position }),
          stopOrder(side, at(87.5), 2, { id: 'sized', ...position }),
          limitEntry(side, entry.price, entry.size, { id: entry.id, stopLoss: entry.bracket }),
        ],
        farthestBrackets: record(side, entry.bracket),
      });
      const truthAt = (full: number) =>
        Math.max(
          ...([false, 'brackets', 'all'] as const).map(
            (dropOnFlat) =>
              walkVenue({
                isLong,
                fee: 0,
                buffer: 0,
                held: [{ size: 1, price: 100, id: 'held' }],
                stops: [
                  { price: full, exit: full, size: 'whole', position: true },
                  { price: at(87.5), exit: at(87.5), size: 2, position: true },
                ],
                brackets: [],
                entries: [entry],
                mode: 'wholeStops',
                mixed: true,
                partial: 0.5,
                cancellable: true,
                dropOnFlat,
              }).loss,
          ),
        );
      expect(truthAt(from)).toBe(42.25);
      expect(truthAt(to)).toBe(42.25);
      const edit = { orderId: 'full', fromPrice: from, toPrice: to, reduceOnly: true };
      expect(decideStopEdit(book, side, edit, 'refuse')).toEqual({ kind: 'allow' });
    });

    it(`${side}: with a stop on every entry the gate's admission holds in every world, partial fills and cancels included`, () => {
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 130 },
        orders: [
          stopOrder(side, at(90), 0, { id: 'fullStop', extra: { stopScope: OrderStopScope.Position } }),
          limitEntry(side, at(88), 1, { id: 'full', stopLoss: at(75) }),
          limitEntry(side, at(86), 1, { id: 'late', stopLoss: at(70) }),
        ],
        farthestBrackets: record(side, at(75)),
        extraEntries: [{ side: entrySide, price: 100, nativeSize: 2, marketFilled: true, stop: at(86), filled: true }],
      });
      const decision = decide(
        book,
        isLong ? marketBuy(100, 2, { attachedStop: at(85) }) : marketSell(100, 2, { attachedStop: at(85) }),
      );
      expect(decision).toMatchObject({ kind: 'cap', availableSize: 1, committedLoss: 94 });
      const truthAt = (admitted: number) => {
        let truth = 0;
        for (const opened of [0, 0.5, admitted])
          for (const dropOnFlat of ['brackets', 'all', false] as const)
            truth = Math.max(
              truth,
              walkVenue({
                isLong,
                fee: 0,
                buffer: 0,
                held: [
                  { size: 2, price: 100, id: 'heard' },
                  { size: opened, price: 100, id: 'opening' },
                ],
                stops: [{ price: at(90), exit: at(90), size: 'whole', position: true }],
                brackets: [{ price: at(86), size: 2 }, ...(opened > 0 ? [{ price: at(85), size: opened }] : [])],
                allBracketOrders: true,
                entries: [
                  { id: 'full', price: at(88), size: 1, bracket: at(75) },
                  { id: 'late', price: at(86), size: 1, bracket: at(70) },
                ],
                mode: 'wholeStops',
                mixed: true,
                partial: 0.5,
                cancellable: true,
                dropOnFlat,
              }).loss,
            );
        return truth;
      };
      // the admitted lot holds in every world, the surviving Partial's included; one lot more would not
      expect(truthAt(1)).toBe(124);
      expect(truthAt(1.5)).toBe(139);
    });
  }
});

describe('TEAL-695: independent venue worlds for newly modelled closer edits', () => {
  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const stop = (price: number, size: number | 'whole'): VenueStop => ({ price: at(price), exit: at(price), size });
    const worlds = (
      stops: readonly VenueStop[],
      entries: readonly VenueEntry[],
      mode: 'perOrder' | 'wholeStops' | 'everyStop',
      dropOnFlat: false | 'brackets' | 'all',
    ) => {
      let worst = -Infinity;
      for (let mask = 0; mask < 1 << entries.length; mask++)
        worst = Math.max(
          worst,
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: [{ id: 'held', size: 1, price: 100 }],
            stops,
            entries: entries.filter((_, i) => mask & (1 << i)),
            mode,
            dropOnFlat,
          }).loss,
        );
      return worst;
    };
    it(`${side}: each single-term bracket scope and flat-drop world loses no more than before`, () => {
      const entries = [{ id: 'entry', size: 0.5, price: at(85), bracket: at(60) }];
      for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
        for (const drop of [false, 'brackets', 'all'] as const) {
          const before = worlds([stop(70, 2)], entries, mode, drop);
          const after = worlds([stop(85, 2)], entries, mode, drop);
          expect(after).toBeLessThanOrEqual(Math.max(5, before));
        }
    });
    it(`${side}: immediate events include stop-first and fill-first outcomes, and expose a real strand`, () => {
      const pending = { id: 'pending', size: 0.5, price: 100, at: 100 };
      const entry = { id: 'entry', size: 0.5, price: at(95), bracket: at(80) };
      const before = [stop(100, 'whole'), stop(90, 'whole')];
      const after = [stop(100, 'whole'), stop(96, 'whole')];
      expect(worlds(before, [pending, entry], 'perOrder', false)).toBe(7.5);
      expect(worlds(after, [pending, entry], 'perOrder', false)).toBe(9.5);
      for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
        for (const drop of [false, 'brackets', 'all'] as const)
          expect(worlds(after, [pending, entry], mode, drop)).toBeLessThanOrEqual(
            Math.max(20, worlds(before, [pending, entry], mode, drop)),
          );
      const bare = { id: entry.id, size: entry.size, price: entry.price };
      expect(Number.isFinite(worlds(before, [pending, bare], 'perOrder', false))).toBe(true);
      expect(worlds(after, [pending, bare], 'perOrder', false)).toBe(Infinity);
    });
  }
});

describe('TEAL-801: sends landing late, after price crossed their level', () => {
  const MODES = ['perOrder', 'wholeStops', 'everyStop'] as const;
  const DROPS = [false, 'brackets', 'all'] as const;
  type LateWorld = {
    isLong: boolean;
    held: readonly VenueLot[];
    stops: readonly VenueStop[];
    /** Rows rest at the venue: price reaches them in the matching engine's order, never late. */
    rows: readonly VenueEntry[];
    /** Sends in flight: each lands at its own walk point or after any later event, then fills at its own terms. */
    sends: readonly VenueEntry[];
    /** Where a send may land: every stop and bracket price either book of a comparison holds. */
    points: readonly number[];
    lossLimit?: number;
  };
  /**
   * The venue's worst loss where every send in flight may land late (TEAL-801). A late limit fills at its terms or
   * better, so it is walked filling at its own price once the walk has passed any later stop or bracket, or every one
   * of them; its own bracket attaches at the fill and fires at once where price already passed it (the rebound world,
   * which bounds the marketable fill). Each send may still never fill, as in the in-time worlds.
   */
  const lateWorst = ({ isLong, held, stops, rows, sends, points, lossLimit }: LateWorld, late = true) => {
    const after = (a: number, b: number) => (isLong ? a < b : a > b);
    const prices = [...points, ...sends.map((send) => send.price)];
    const beyond = isLong ? Math.min(...prices) - 1 : Math.max(...prices) + 1;
    const landings = sends.map((send) => {
      const own = send.at ?? send.price;
      return late ? [own, ...new Set(points.filter((point) => after(point, own))), beyond] : [own];
    });
    let worst = -Infinity;
    const settled = () => worst === Infinity || (lossLimit !== undefined && worst > lossLimit);
    const choose = (i: number, chosen: VenueEntry[]): void => {
      if (settled()) return;
      if (i < sends.length) {
        for (const at of landings[i]) choose(i + 1, [...chosen, { ...sends[i], at }]);
        return;
      }
      for (const mode of MODES)
        for (const dropOnFlat of DROPS) {
          if (settled()) return;
          const entries = [...rows, ...chosen];
          worst = Math.max(
            worst,
            walkVenue({
              isLong,
              fee: 0,
              buffer: 0,
              held,
              stops,
              entries,
              mode,
              dropOnFlat,
              partial: 0.5,
              cancellable: true,
              lossOnly: true,
              lossLimit,
            }).loss,
          );
        }
    };
    choose(0, []);
    return worst;
  };

  const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 0.5 } };

  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
    const venueStop = (price: number, size: number | 'whole'): VenueStop => ({
      price: at(price),
      exit: at(price),
      size,
    });
    const held = [{ id: 'held', size: 1, price: 100 }];
    const book = () =>
      enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 30 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [stopOrder(side, at(90), 0, { id: 'stop' })],
      });

    it(`${side}: a stopless send landing after the stop that covered it fired is stranded; its own stop bounds it`, () => {
      // long 1 @ 100, whole stop at 90, a buy for 1 at 95 in flight: in time the stop closes both (15)
      const world = (bracket?: number): LateWorld => ({
        isLong,
        held,
        stops: [venueStop(90, 'whole')],
        rows: [],
        sends: [{ id: 'send', size: 1, price: at(95), ...(bracket === undefined ? {} : { bracket: at(bracket) }) }],
        points: [at(90)],
      });
      expect(lateWorst(world(), false)).toBe(15);
      expect(lateWorst(world())).toBe(Infinity);
      // its bracket attaches at the fill, so it loses no more late than in time (35 replacing every stop)
      expect(lateWorst(world(80), false)).toBe(35);
      expect(lateWorst(world(80))).toBe(35);
    });

    it(`${side}: the gate sends every resting opening with its own stop, so no landing strands it`, () => {
      const resting = { side: entrySide, legs: [{ price: at(95), nativeSize: 1, marketFilled: false }] };
      expect(enforceOpeningRisk(book(), resting, 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, bracketStop: at(90) }],
      });
      // where the host cannot attach one, the resting opening is refused rather than sent stopless
      expect(decideEnforcedRisk({ ...book(), attachedStopOnResting: false }, resting)).toMatchObject({
        kind: 'refuse',
        reason: 'restingNeedsStop',
      });
      const world: LateWorld = {
        isLong,
        held,
        stops: [venueStop(90, 'whole')],
        rows: [],
        sends: [{ id: 'send', size: 1, price: at(95), bracket: at(90) }],
        points: [at(90)],
      };
      expect(lateWorst(world, false)).toBe(15);
      expect(lateWorst(world)).toBe(15);
    });

    it(`${side}: a stopless market send riding the position's stops relies on landing before they fire`, () => {
      // the documented at-once premise: the gate admits it with no stop, part of the position before anything fires
      const add = { side: entrySide, legs: [{ price: 100, nativeSize: 1, marketFilled: true }] };
      expect(enforceOpeningRisk(book(), add, 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, bracketStop: null }],
      });
      const world = (bracket?: number): LateWorld => ({
        isLong,
        held,
        stops: [venueStop(90, 'whole')],
        rows: [],
        sends: [
          { id: 'add', size: 1, price: 100, at: 100, ...(bracket === undefined ? {} : { bracket: at(bracket) }) },
        ],
        points: [at(90)],
      });
      expect(lateWorst(world(), false)).toBe(20);
      // landing after the stop fired, it holds the position with nothing to close it: a premise, not a listed world
      expect(lateWorst(world())).toBe(Infinity);
      // sent with its own stop, it is bounded wherever it lands
      expect(decideEnforcedRisk(book(), { ...add, attachedStop: at(90) }).kind).toBe('fits');
      expect(lateWorst(world(90))).toBe(20);
    });
  }

  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    it(`${side}: TEAL-695's crossing beside an immediate stop and an at-once fill holds late where the fill has a stop`, () => {
      // the TEAL-695 book: a whole stop past the market, the edited whole stop 90 -> 96 across a bracketed row at 95,
      // and a market fill for 0.5 in flight
      const crossing = (riderStop: number | null) => {
        const book = enforcedRiskBook({
          market,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(101), 0, { id: 'immediate' }),
            stopOrder(side, at(90), 0, { id: 'edit' }),
            limitEntry(side, at(95), 0.5, { id: 'entry', stopLoss: at(80) }),
          ],
          extraEntries: [
            {
              side: isLong ? OrderSide.Buy : OrderSide.Sell,
              price: 100,
              nativeSize: 0.5,
              marketFilled: true,
              stop: riderStop,
            },
          ],
        });
        return { ...book, bracketStopOf: () => at(80) };
      };
      const world = (edit: number, riderStop: number | null): LateWorld => ({
        isLong,
        held: [{ id: 'held', size: 1, price: 100 }],
        stops: [
          { price: at(100), exit: at(100), size: 'whole' },
          { price: at(edit), exit: at(edit), size: 'whole' },
        ],
        rows: [{ id: 'entry', size: 0.5, price: at(95), bracket: at(80) }],
        sends: [{ id: 'rider', size: 0.5, price: 100, at: 100, ...(riderStop === null ? {} : { bracket: riderStop }) }],
        points: [at(90), at(96), at(80)],
      });
      const edit = { orderId: 'edit', fromPrice: at(90), toPrice: at(96), reduceOnly: true };
      // stopless, as the gate sends a market rider: the edit is admitted on the at-once premise, and a late landing
      // strands the rider before the edit as after it, so the edit raises no late worst case
      expect(decideStopEdit(crossing(null), side, edit, 'refuse').kind).toBe('allow');
      expect(lateWorst(world(90, null))).toBe(Infinity);
      expect(lateWorst(world(96, null))).toBe(Infinity);
      // with its own stop, every late landing stays within the larger of the max loss and the worst before
      expect(decideStopEdit(crossing(at(80)), side, edit, 'refuse').kind).toBe('allow');
      const before = lateWorst(world(90, at(80)));
      expect(Number.isFinite(before)).toBe(true);
      expect(lateWorst(world(96, at(80)))).toBeLessThanOrEqual(Math.max(20, before));
    });
  }

  // Landing fixtures from #4396, replayed on this oracle: long 1 @ 100, whole stop 70 -> 85, a send for 0.5 in flight.
  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    for (const { name, price, marketFilled, own, fallback, losses } of [
      // losses are [before, after] the edit, landing in time, between the two triggers, and past both
      { name: 'limit', price: 90, marketFilled: false, losses: [[40, 17.5], [40, Infinity], [Infinity, Infinity]] },
      { name: 'limit', price: 90, marketFilled: false, fallback: 20, losses: [[40, 17.5], [40, 50], [65, 50]] },
      { name: 'limit', price: 90, marketFilled: false, own: 60, losses: [[40, 17.5], [40, 30], [45, 30]] },
      { name: 'market', price: 100, marketFilled: true, losses: [[45, 22.5], [45, Infinity], [Infinity, Infinity]] },
      { name: 'market', price: 100, marketFilled: true, fallback: 20, losses: [[45, 22.5], [45, 55], [70, 55]] },
      { name: 'market', price: 100, marketFilled: true, own: 60, losses: [[45, 22.5], [45, 35], [50, 35]] },
    ] as { name: string; price: number; marketFilled: boolean; own?: number; fallback?: number; losses: number[][] }[]) {
      const protection = own ? 'its own stop' : fallback ? 'a standing fallback stop' : 'no other stop';
      it(`${side}: a ${name} send with ${protection} can miss the closer stop, never raising the worst landing`, () => {
        const loss = (stop: number, landing: number) =>
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: [{ id: 'held', size: 1, price: 100 }],
            stops: [stop, ...(fallback ? [fallback] : [])].map((trigger) => ({
              price: at(trigger),
              exit: at(trigger),
              size: 'whole',
            })),
            entries: [
              { id: 'send', size: 0.5, price: at(price), at: at(landing), ...(own ? { bracket: at(own) } : {}) },
            ],
            mode: 'perOrder',
            partial: 0.5,
          }).loss;
        const landed = [price, 80, 60].map((landing) => [loss(70, landing), loss(85, landing)]);
        expect(landed).toEqual(losses);
        // stopless, the landing between the triggers loses more after the edit; with its own stop none does
        expect(landed[1][1] > landed[1][0]).toBe(own === undefined);
        const worst = (i: number) => Math.max(...landed.map((pair) => pair[i]));
        expect(worst(1)).toBeLessThanOrEqual(worst(0));

        const book = enforcedRiskBook({
          market,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(70), 0, { id: 'edit' }),
            ...(fallback ? [stopOrder(side, at(fallback), 0, { id: 'fallback' })] : []),
          ],
          extraEntries: [
            {
              id: 'send',
              side: isLong ? OrderSide.Buy : OrderSide.Sell,
              price: at(price),
              nativeSize: 0.5,
              marketFilled,
              stop: own ? at(own) : null,
            },
          ],
        });
        const edit = { orderId: 'edit', fromPrice: at(70), toPrice: at(85), reduceOnly: true };
        for (const mode of ['refuse', 'snap'] as const) expect(decideStopEdit(book, side, edit, mode).kind).toBe('allow');
      });
    }
  }

  // Long-space books mirrored by `at`; every size is one indivisible lot or two.
  const generate = (run: number, seed: number) => {
    const random = seededRandom(run + seed);
    const pick = (n: number) => Math.floor(random() * n);
    const isLong = random() < 0.5;
    const at = (price: number) => (isLong ? price : 200 - price);
    const bracketPast = (price: number) => price - (1 + pick(40)) * 0.5;
    const entryAt = (id: string, size: number) => {
      const price = 60 + pick(79) * 0.5;
      return { id, price, size, bracket: bracketPast(price) };
    };
    return {
      random,
      pick,
      isLong,
      side: isLong ? LONG : SHORT,
      at,
      entrySide: isLong ? OrderSide.Buy : OrderSide.Sell,
      maxLoss: [5, 10, 20, 40][pick(4)],
      heldSize: [0.5, 1, 1.5][pick(3)],
      editSize: random() < 0.5 ? 0 : [0.5, 1, 1.5, 2][pick(4)],
      from: 70 + pick(50) * 0.5,
      far: random() < 0.5 ? 50 + pick(30) * 0.5 : undefined,
      sized: random() < 0.3 ? { price: 60 + pick(70) * 0.5, size: [0.5, 1][pick(2)] } : undefined,
      immediate: random() < 0.15,
      reservations: Array.from({ length: 1 + pick(2) }, (_, i) => entryAt(`r${i}`, random() < 0.8 ? 0.5 : 1)),
      row: random() < 0.3 ? entryAt('row', 0.5) : undefined,
      rider: random() < 0.25 ? { id: 'rider', price: 100, size: 0.5, bracket: bracketPast(100) } : undefined,
    };
  };
  type Generated = ReturnType<typeof generate>;
  const bookOf = (g: Generated, edit: number) =>
    enforcedRiskBook({
      market,
      bufferBps: 0,
      referencePrice: 100,
      maxLoss: { kind: 'amount', value: g.maxLoss },
      positions: [openPosition(g.side, g.heldSize, 100, market)],
      orders: [
        stopOrder(g.side, g.at(edit), g.editSize, { id: 'edit' }),
        ...(g.far === undefined ? [] : [stopOrder(g.side, g.at(g.far), 0, { id: 'far' })]),
        ...(g.sized ? [stopOrder(g.side, g.at(g.sized.price), g.sized.size, { id: 'sized' })] : []),
        ...(g.immediate ? [stopOrder(g.side, g.at(101), 0, { id: 'immediate' })] : []),
        ...(g.row
          ? [limitEntry(g.side, g.at(g.row.price), g.row.size, { id: 'row', stopLoss: g.at(g.row.bracket) })]
          : []),
      ],
      extraEntries: [
        ...g.reservations.map((entry) => ({
          id: entry.id,
          side: g.entrySide,
          price: g.at(entry.price),
          nativeSize: entry.size,
          marketFilled: false,
          stop: g.at(entry.bracket),
        })),
        ...(g.rider
          ? [
              {
                id: g.rider.id,
                side: g.entrySide,
                price: 100,
                nativeSize: g.rider.size,
                marketFilled: true,
                stop: g.at(g.rider.bracket),
              },
            ]
          : []),
      ],
    });
  const worldOf = (g: Generated, edit: number, points: readonly number[], extra: readonly VenueEntry[] = []) => {
    const stop = (price: number, size: number | 'whole'): VenueStop => ({
      price: g.at(price),
      exit: g.at(price),
      size,
    });
    const entry = ({ id, price, size, bracket }: { id: string; price: number; size: number; bracket: number }) => ({
      id,
      price: g.at(price),
      size,
      bracket: g.at(bracket),
    });
    return {
      isLong: g.isLong,
      held: [{ id: 'held', size: g.heldSize, price: 100 }],
      stops: [
        stop(edit, g.editSize === 0 ? 'whole' : g.editSize),
        ...(g.far === undefined ? [] : [stop(g.far, 'whole')]),
        ...(g.sized ? [stop(g.sized.price, g.sized.size)] : []),
        // past the market it fires at once, at the market
        ...(g.immediate ? [stop(100, 'whole')] : []),
      ],
      rows: g.row ? [entry(g.row)] : [],
      sends: [...g.reservations.map(entry), ...(g.rider ? [{ ...entry(g.rider), at: 100 }] : []), ...extra],
      points,
    } satisfies LateWorld;
  };
  const pointsOf = (g: Generated, ...extra: number[]) =>
    [
      ...extra,
      g.far,
      g.sized?.price,
      g.immediate ? 100 : undefined,
      g.row?.bracket,
      g.rider?.bracket,
      ...g.reservations.map((entry) => entry.bracket),
    ].flatMap((price) => (price === undefined ? [] : [g.at(price)]));
  const longSpace = (g: Generated, price: number) => (g.isLong ? price : 200 - price);

  const EDIT_RUNS = Number(process.env.TEAL_801_EDIT_RUNS ?? 100);
  it(
    'property: an admitted stop edit beside sends landing late keeps the venue within the larger of the max loss and its loss before',
    {
      timeout: process.env.TEAL_801_EDIT_RUNS ? 1_800_000 : 60_000,
      meta: {
        testBudget: {
          runsEnv: 'TEAL_801_EDIT_RUNS',
          reason: 'Late-landing stop-edit venue-world sweep beyond the routine 100 books.',
        },
      },
    },
    () => {
      // Closer edits beside independent single-term resting reservations (TEAL-695), market riders with their own
      // stop, rows, sized ladders and stops past the market; farther edits too. Every send in flight carries its own
      // stop, as the gate sends them. In time and late, an admitted edit keeps the venue within the larger of the max
      // loss and the worst before it.
      const SEED = Number(process.env.TEAL_801_EDIT_SEED ?? 8_010_001);
      let admittedCloser = 0;
      let checkedLate = 0;
      for (let run = 0; run < EDIT_RUNS; run++) {
        const g = generate(run, SEED);
        const closer = g.random() < 0.75;
        const to = closer
          ? g.from + (1 + g.pick(Math.round((99.5 - g.from) / 0.5))) * 0.5
          : g.from - (1 + g.pick(20)) * 0.5;
        const book = bookOf(g, g.from);
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(
            book,
            g.side,
            { orderId: 'edit', fromPrice: g.at(g.from), toPrice: g.at(to), reduceOnly: true },
            mode,
          );
          if (decision.kind === 'refuse') continue;
          if (decision.kind === 'snap' && decision.nativeSize !== undefined && decision.nativeSize !== g.editSize)
            continue;
          const landed = decision.kind === 'snap' ? longSpace(g, decision.price) : to;
          if (landed > g.from) admittedCloser++;
          const points = pointsOf(g, g.from, landed);
          const label = `run ${run} ${g.side} ${mode} ${g.from} -> ${landed}: ${JSON.stringify(g)}`;
          for (const late of [false, true]) {
            const before = lateWorst(worldOf(g, g.from, points), late);
            if (before === Infinity) continue;
            if (late) checkedLate++;
            const limit = Math.max(g.maxLoss, before) + 1e-9;
            const worst = lateWorst({ ...worldOf(g, landed, points), lossLimit: limit }, late);
            expect(worst, `${late ? 'late' : 'in time'} ${label}`).toBeLessThanOrEqual(limit);
          }
        }
      }
      expect(admittedCloser).toBeGreaterThan(EDIT_RUNS / 10);
      expect(checkedLate).toBeGreaterThan(EDIT_RUNS / 5);
    },
  );

  const OPEN_RUNS = Number(process.env.TEAL_801_OPEN_RUNS ?? 300);
  it(
    'property: an admitted opening beside sends landing late, itself landing late, stays within the max loss',
    {
      timeout: process.env.TEAL_801_OPEN_RUNS ? 1_800_000 : 60_000,
      meta: {
        testBudget: {
          runsEnv: 'TEAL_801_OPEN_RUNS',
          reason: 'Late-landing opening venue-world sweep beyond the routine 300 books.',
        },
      },
    },
    () => {
      // A resting opening (with the stop the host attaches, or the trader's own) or a market opening with its own
      // stop, beside the same books, sized by the gate. In time and late, the admitted size keeps the venue within the
      // larger of the max loss and the worst before it.
      const SEED = Number(process.env.TEAL_801_OPEN_SEED ?? 8_010_501);
      let resting = 0;
      let atOnce = 0;
      for (let run = 0; run < OPEN_RUNS; run++) {
        const generated = generate(run, SEED);
        // headroom past what the book before already commits, so most openings reach the walk
        const committed = readEnforcedRiskBudget(
          bookOf({ ...generated, maxLoss: 1e9 }, generated.from),
          generated.side,
        );
        if (!committed || !Number.isFinite(committed.committedLoss)) continue;
        const g = { ...generated, maxLoss: committed.committedLoss + [0.5, 2, 5, 10, 20][generated.pick(5)] };
        const book = bookOf(g, g.from);
        const marketOrder = g.random() < 0.35;
        const price = marketOrder ? 100 : 70 + g.pick(59) * 0.5;
        const own = marketOrder || g.random() < 0.5 ? price - (1 + g.pick(40)) * 0.5 : undefined;
        const candidate = {
          side: g.entrySide,
          legs: [{ price: g.at(price), nativeSize: [0.5, 1][g.pick(2)], marketFilled: marketOrder }],
          ...(own === undefined ? {} : { attachedStop: g.at(own) }),
        };
        const outcome = enforceOpeningRisk(book, candidate, 'cap');
        if (!outcome.send) continue;
        const sent = outcome.sends.find((part) => part.reserve === 'send');
        if (!sent || sent.nativeSize <= 0) continue;
        // every part the gate sends here carries its own stop
        expect(typeof sent.bracketStop).toBe('number');
        if (typeof sent.bracketStop !== 'number') continue;
        if (marketOrder) atOnce++;
        else resting++;
        const bracket = longSpace(g, sent.bracketStop);
        const send: VenueEntry = {
          id: 'candidate',
          price: g.at(price),
          size: sent.nativeSize,
          bracket: g.at(bracket),
          ...(marketOrder ? { at: 100 } : {}),
        };
        const points = pointsOf(g, g.from, bracket);
        const label = `run ${run} ${g.side} ${JSON.stringify(candidate)} ${JSON.stringify(sent)}: ${JSON.stringify(g)}`;
        for (const late of [false, true]) {
          // a book already over may stay so; the opening is held to the larger
          const limit = Math.max(g.maxLoss, lateWorst(worldOf(g, g.from, points), false)) + 1e-9;
          const worst = lateWorst({ ...worldOf(g, g.from, points, [send]), lossLimit: limit }, late);
          expect(worst, `${late ? 'late' : 'in time'} ${label}`).toBeLessThanOrEqual(limit);
        }
      }
      expect(resting).toBeGreaterThan(OPEN_RUNS / 10);
      expect(atOnce).toBeGreaterThan(0);
    },
  );
});

describe('TEAL-551: the unbounded trade warning', () => {
  const heardFill = {
    side: OrderSide.Buy,
    price: 59_950,
    nativeSize: 0.01,
    filled: true as const,
    stop: null,
    marketFilled: true,
  };
  const fillEntry = { side: OrderSide.Buy, price: 59_950, nativeSize: 0.01, filled: true };
  const fillText = 'The fill buy 0.01 at 59950 may be left without a stop loss.';
  const fillRecovery = 'To protect the trade, add a readable stop loss for the unprotected size.';

  it('names a heard fill as left without a stop loss, to protect rather than cancel', () => {
    // flat with only a planned stop, a fill the position does not hold yet has no stop of its own
    const book = enforcedRiskBook({ plannedStops: { long: 59_000 }, extraEntries: [heardFill] });
    expect(readEnforcedRiskBudget(book, LONG)).toMatchObject({ committedLoss: Infinity, stopState: 'planned' });
    expect(readEnforcedRiskBudget(book, LONG)?.warning).toEqual({
      message: `The trade is still unbounded. ${fillText} ${fillRecovery}`,
      messageInfo: { kind: 'unboundedTrade', params: { entries: [fillEntry] } },
      entries: [fillEntry],
    });
  });

  it('names resting entries before fills, with the fill recovery covering both', () => {
    const resting = { orderId: 'u1', side: OrderSide.Buy, price: 59_500, nativeSize: 0.02 };
    const book = {
      ...enforcedRiskBook({
        plannedStops: { long: 59_000 },
        orders: [limitEntry(LONG, 59_500, 0.02, { id: 'u1' })],
        extraEntries: [heardFill],
      }),
      bracketStopOf: () => null,
    };
    expect(readEnforcedRiskBudget(book, LONG)?.warning).toEqual({
      // a stop on u1 alone leaves the fill unprotected, so the gate admits no add and none is offered
      message: `The trade is still unbounded. The resting entry buy 0.02 at 59500 may fill without a stop loss. ${fillText} ${fillRecovery} Cancel the resting entry.`,
      messageInfo: { kind: 'unboundedTrade', params: { entries: [resting, fillEntry] } },
      entries: [resting, fillEntry],
    });
  });

  // long 1 @ 100 stopped at 95, max loss 100: a stopless buy at 90 fills past the stop, and its own stop bounds it
  const stranded = (entries: readonly Order[]) => ({
    ...enforcedRiskBook({
      maxLoss: { kind: 'amount', value: 100 },
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100)],
      orders: [stopOrder(LONG, 95, 0, { id: 'stop' }), ...entries],
      farthestBrackets: { long: 85 },
    }),
    // a row with no stop is known to have none
    bracketStopOf: (order: Order) => (order.stopLoss === undefined ? null : undefined),
  });
  const entryAt = (id: string, price: number) => ({ orderId: id, side: OrderSide.Buy, price, nativeSize: 1 });

  for (const side of [LONG, SHORT]) {
    it(`${side}: offers an entry stop only where the host's own amend is admitted, and the add bounds the trade`, () => {
      // the stranded book, mirrored, its entry reserved known stopless as the host holds it; the host sends the add
      // through reserveAmend, and while it is unanswered the entry may still have no stop (review A of #4283)
      const isLong = side === LONG;
      const at = (price: number) => (isLong ? price : 200 - price);
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      const ACCOUNT = 'teal-551';
      const SYMBOL = 'BTCUSDT';
      const base = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 100 },
        referencePrice: 100,
        positions: [openPosition(side, 1, 100)],
        orders: [stopOrder(side, at(95), 0, { id: 'stop' }), limitEntry(side, at(90), 1, { id: 'u1' })],
        farthestBrackets: isLong ? { long: at(85) } : { short: at(85) },
      });
      const reserved = reserveRestingEntries(NO_RESERVATIONS, base, ACCOUNT, SYMBOL, { at: 0, hedged: false });
      const state = { ...reserved, sends: reserved.sends.map((held) => ({ ...held, bracketStop: null })) };
      const toStop = at(89.9);
      const pending = reserveAmend(state, {
        amendId: 'add-stop',
        venueOrderId: 'u1',
        account: ACCOUNT,
        symbol: SYMBOL,
        side: entrySide,
        leg: 'net',
        price: at(90),
        marketFilled: false,
        nativeFilled: 0,
        nativeRemaining: 1,
        bracketStop: toStop,
      });
      const u1 = { orderId: 'u1', side: entrySide, price: at(90), nativeSize: 1 };
      for (const proven of [false, true]) {
        const book: EnforcedRiskBook = proven
          ? { ...base, entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }) }
          : base;
        const gated = (ledger: EnforcedRiskReservations) => withReservations(book, ledger, ACCOUNT, SYMBOL);
        const decision = decideEntryStopAmend(gated(state), gated(pending), side, { orderId: 'u1', toStop });
        // the advice offers the add exactly where the host's amend passes
        expect(decision.kind).toBe(proven ? 'allow' : 'refuse');
        expect(readEnforcedRiskBudget(gated(state), side)).toMatchObject({
          committedLoss: Infinity,
          warning: unboundedWarning([proven ? { ...u1, addStopAt: toStop } : u1]),
        });
      }
      expect(unboundedWarning([{ ...u1, addStopAt: toStop }]).message).toBe(
        `The trade is still unbounded. The resting entry ${entrySide} 1 at ${at(90)} may fill without a stop loss. To protect the trade, cancel it, or add a stop loss at ${toStop}.`,
      );
      // confirmed, the add bounds the trade within the max loss
      const added = {
        ...base,
        orders: base.orders.map((order) => (order.id === 'u1' ? { ...order, stopLoss: toStop } : order)),
      };
      expect(readEnforcedRiskBudget(added, side)?.committedLoss).toBeLessThanOrEqual(100);
    });
  }

  for (const side of [LONG, SHORT]) {
    it(`${side}: a reserved layer of an order whose cancel is in flight is waited on with it, never named to cancel`, () => {
      // review of 76a5cf3c: the layer carries no id of its own, so its order is read through its reservation
      const isLong = side === LONG;
      const at = (price: number) => (isLong ? price : 200 - price);
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      const ACCOUNT = 'teal-551';
      const SYMBOL = 'BTCUSDT';
      const base = {
        ...enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 100 },
          referencePrice: 100,
          positions: [openPosition(side, 1, 100)],
          orders: [stopOrder(side, at(95), 0, { id: 'stop' }), limitEntry(side, at(90), 1, { id: 'u1' })],
          farthestBrackets: isLong ? { long: at(85) } : { short: at(85) },
        }),
        bracketStopOf: (order: Order) => (order.id === 'u1' ? null : undefined),
      };
      const reserved = reserveRestingEntries(NO_RESERVATIONS, base, ACCOUNT, SYMBOL, { at: 0, hedged: false });
      const state = { ...reserved, sends: reserved.sends.map((held) => ({ ...held, bracketStop: null })) };
      const moved = reserveAmend(state, {
        amendId: 'move',
        venueOrderId: 'u1',
        account: ACCOUNT,
        symbol: SYMBOL,
        side: entrySide,
        leg: 'net',
        price: at(89),
        marketFilled: false,
        nativeFilled: 0,
        nativeRemaining: 1,
        bracketStop: null,
      });
      const withStatus = (status: OrderStatus) =>
        withReservations(
          { ...base, orders: base.orders.map((order) => (order.id === 'u1' ? { ...order, status } : order)) },
          moved,
          ACCOUNT,
          SYMBOL,
        );
      const row = { orderId: 'u1', side: entrySide, price: at(90), nativeSize: 1 };
      const layer = { orderId: 'u1', side: entrySide, price: at(89), nativeSize: 1 };
      const leaving = [
        { ...row, cancelling: true },
        { ...layer, cancelling: true },
      ];
      expect(readEnforcedRiskBudget(withStatus(OrderStatus.Canceling), side)?.warning).toEqual({
        message: `The trade is still unbounded. The entries ${entrySide} 1 at ${at(90)} and ${entrySide} 1 at ${at(89)} are being cancelled and may fill before the cancels land; wait for them.`,
        messageInfo: { kind: 'unboundedTrade', params: { entries: leaving } },
        entries: leaving,
      });
      // still open, the layer names its order beside the row
      expect(readEnforcedRiskBudget(withStatus(OrderStatus.Open), side)?.warning?.entries).toEqual([row, layer]);
    });
  }

  for (const side of [LONG, SHORT]) {
    it(`${side}: a proven replacement never admits an entry stop while positions are unloaded`, () => {
      // review B of #4283: the replacement path priced a flat book where the strict path refused `unknownSize`
      const at = (price: number) => (side === LONG ? price : 200 - price);
      const book = (loaded: boolean): EnforcedRiskBook => ({
        ...enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 10 },
          bufferBps: 0,
          market: { ...LINEAR_BTCUSDT, takerFee: 0 },
          referencePrice: 100,
          positions: loaded ? [openPosition(side, 1, 100)] : [],
          positionsLoaded: loaded,
          orders: [stopOrder(side, at(80)), limitEntry(side, at(90), 1, { id: 'unknown' })],
          farthestBrackets: {},
        }),
        entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }),
      });
      const edit = { orderId: 'unknown', toStop: at(85) };
      expect(decideEntryStopAmend(book(true), book(true), side, edit)).toMatchObject({
        kind: 'refuse',
        reason: 'unknownBracket',
      });
      expect(decideEntryStopAmend(book(false), book(false), side, edit)).toMatchObject({
        kind: 'refuse',
        reason: 'unknownSize',
      });
    });
  }

  it('an opening beside a lone stranded entry gets the checked cancel alone, its one instruction', () => {
    const book = stranded([limitEntry(LONG, 90, 1, { id: 'u1' })]);
    const u1 = [entryAt('u1', 90)];
    expect(enforceOpeningRisk(book, marketBuy(100, 0.1), 'cap')).toEqual({
      send: false,
      decision: {
        kind: 'refuse',
        reason: 'beyondLastStop',
        reducingSize: 0,
        openingSize: 0.1,
        unknownBracketEntries: u1,
      },
      message: 'Not sent. Cancel the resting entry buy 1 at 90, then retry this order.',
      messageInfo: {
        kind: 'openingRefused',
        params: { closing: 'none', why: { kind: 'checkedAdvice', params: { reason: 'beyondLastStop', entries: u1 } } },
      },
    });
  });

  it('with two stopless entries no single add bounds the trade: cancel advice only', () => {
    const book = stranded([limitEntry(LONG, 90, 1, { id: 'u1' }), limitEntry(LONG, 88, 1, { id: 'u2' })]);
    const warning = readEnforcedRiskBudget(book, LONG)?.warning;
    expect(warning).toEqual(unboundedWarning([entryAt('u1', 90), entryAt('u2', 88)]));
    expect(warning?.message).toBe(
      'The trade is still unbounded. The resting entries buy 1 at 90 and buy 1 at 88 may fill without a stop loss. To protect the trade, cancel them.',
    );
    for (const [id, price] of [
      ['u1', 90],
      ['u2', 88],
    ] as const) {
      const added = stranded(
        book.orders.filter((o) => o.id.startsWith('u')).map((o) => (o.id === id ? { ...o, stopLoss: price - 0.1 } : o)),
      );
      expect(decideEntryStopAmend(book, added, LONG, { orderId: id, toStop: price - 0.1 }).kind).toBe('refuse');
    }
  });

  it('a market send in flight is waited on, never named to cancel', () => {
    const book = enforcedRiskBook({
      plannedStops: { long: 59_000 },
      extraEntries: [{ side: OrderSide.Buy, price: 60_000, nativeSize: 0.01, stop: null, marketFilled: true }],
    });
    const pending = { side: OrderSide.Buy, price: 60_000, nativeSize: 0.01, pending: true };
    expect(readEnforcedRiskBudget(book, LONG)?.warning).toEqual({
      message:
        'The trade is still unbounded. The market order buy 0.01 at 60000 is still pending and may fill without a stop loss; wait for its outcome.',
      messageInfo: { kind: 'unboundedTrade', params: { entries: [pending] } },
      entries: [pending],
    });
  });

  it('carries no warning on a bounded book: budget, stop edits or openings', () => {
    for (const book of [
      workedExamples.linearAddMore(),
      // the same heard fill, once a venue stop covers it
      enforcedRiskBook({
        plannedStops: { long: 59_000 },
        orders: [stopOrder(LONG, 59_800, 0, { id: 'stop' })],
        extraEntries: [heardFill],
      }),
    ]) {
      const budget = readEnforcedRiskBudget(book, LONG);
      expect(budget?.committedLoss).toBeLessThan(Infinity);
      expect(budget).not.toHaveProperty('warning');
      const stop = book.orders.find((order) => order.id === 'stop') as Order;
      const move = (toPrice: number) => ({
        orderId: 'stop',
        fromPrice: stop.price,
        toPrice,
        fromNativeSize: 'whole' as const,
        toNativeSize: 'whole' as const,
        reduceOnly: true,
      });
      for (const mode of ['refuse', 'snap'] as const) {
        expect(decideStopEdit(book, LONG, move(stop.price + 50), mode)).toEqual({ kind: 'allow' });
        expect(decideStopEdit(book, LONG, move(40_000), mode)).not.toHaveProperty('warning');
      }
      const outcome = enforceOpeningRisk(book, marketBuy(60_000, 10), 'refuse');
      expect(outcome.send).toBe(false);
      expect(outcome.decision).not.toHaveProperty('warning');
      expect(outcome.send === false && outcome.message).not.toContain('unbounded');
    }
  });
});
