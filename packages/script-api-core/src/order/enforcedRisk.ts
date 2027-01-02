import type { Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import type { LossWalkOrder, LossWalkStep } from '@tealstreet/safe-cex/src/utils/risk';
import type { EnforcedRiskMessage, EnforcedRiskMessageInfo } from './enforcedRiskMessages';
import type { EnforcedRiskAccountPolicy, EnforcedRiskMaxLoss } from './enforcedRiskSettings';
import type { RiskCurrencyContext } from './riskCurrency';

import { roundDownToMultiple } from '@tealstreet/math/src/roundDownToMultiple';
import { roundToNearestMultiple, roundToNearestMultipleDown } from '@tealstreet/math/src/roundToNearestMultiple';
import { roundUpToMultiple } from '@tealstreet/math/src/roundUpToMultiple';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { nativePositionSize } from '@tealstreet/safe-cex/src/utils/nativePositionSize';
import { walkLossDirection } from '@tealstreet/safe-cex/src/utils/risk';
import { followsItsEntry, isAttachedOrder, isWaitingEntryLeg } from './attachedLegs';
import { riskMessage } from './enforcedRiskMessages';
import { DEFAULT_MIN_STOP_DISTANCE_PCT, isValidMinStopDistancePct } from './enforcedRiskSettings';
import { pnlInRiskCurrency, positionValueInRiskCurrency, quoteToRiskCurrency } from './riskCurrency';

/**
 * Enforced risk mode (TEAL-452): the pure policy every host calls before an opening order
 * or a stop edit. Design: docs/plans/ENFORCED_RISK_MODE_v1.md. Hosts resolve the inputs
 * (settings, balance, positions, the merged working order list, the ticker) through the
 * order's captured account binding and pass them in; nothing here reads a store.
 */

/** Taker rate when the venue publishes none: the highest default-tier taker among graded perp venues. */
export const ENFORCED_RISK_FALLBACK_TAKER_FEE = 0.0006;

/** One leg of an order at its assumed fill. `marketFilled` legs take the safety buffer (§4.3). */
export interface EnforcedRiskLeg {
  /** Where it executes: its limit, or for a market leg the expected fill (a trigger order's trigger). */
  readonly price: number;
  readonly nativeSize: number;
  readonly marketFilled: boolean;
  /** A conditional leg's activation trigger: it cannot fill before price reaches it. */
  readonly trigger?: number;
}

/** Where lots may have filled: a price, buffered when it was a market fill. */
export interface EnforcedRiskFill {
  readonly price: number;
  readonly marketFilled: boolean;
}

/** Opening size the order list cannot show: running chases and TWAPs, reserved sends. */
export interface EnforcedRiskWorkingEntry extends EnforcedRiskLeg {
  readonly side: OrderSide;
  /** A chase or TWAP row's algo id, which its send's reservation deduplicates against. */
  readonly id?: string;
  /**
   * The farthest stop sent attached to it (its bracket), when known. Flat, every entry on its side prices no nearer
   * than the farthest such bracket; open, the whole position does. Null when it may carry none: it was sent riding
   * an open position's stops at once (a market rider; before round 16 a resting one too), or an amend may have
   * removed it. Flat, the entry then has no stop.
   */
  readonly stop?: number | null;
  /**
   * Every known bracket it may carry: its sent one and each amend's, which the venue may or may not have applied, even
   * where `stop` is null or unknown. Open, the whole position prices no nearer than the farthest, and the nearest may
   * flatten the trade before a later entry fills.
   */
  readonly knownStops?: readonly number[];
  /**
   * Besides `stop` and `knownStops`, it may carry a bracket nobody read: an amend removed one that was unknown, and
   * the venue may not have applied it. Its bracket counts as unknown (priced at the record, `unknownBracket` without).
   */
  readonly bracketUnread?: true;
  /** A reserved reduce-only order or close in flight: it opens nothing, and only takes closing credit (§5.4). */
  readonly closeOnly?: true;
  /** A heard fill the position does not hold yet (`withReservations` marks them): nothing rests to cancel. */
  readonly filled?: true;
  /**
   * Some of it may have filled unheard under older, worse terms: it is still walked at its own terms (its
   * trigger included, since it may rest there) and pays no better than this fill.
   */
  readonly worstFill?: EnforcedRiskFill;
  /**
   * It may still rest at older terms that start filling only once price reaches this on the loss side: it is
   * walked no earlier. Infinite when those all fill at once.
   */
  readonly latestRest?: number;
  /**
   * One of several sets of terms an order with an unanswered amend may hold, the book holding another (`withReservations`
   * marks every layer but the one its row shows, or but the first without a row): the venue holds only one, so the venue
   * floor's world walks the other and skips this. The count walks every one.
   */
  readonly alternateTerms?: true;
}

/**
 * An entry whose bracket the gate cannot read (`unknownBracket`, or the cause of a `beyondLastStop`): its row shows no
 * `stopLoss`, no reservation holds one and no amend named one. Named so the host can tell the trader which entry to
 * cancel: adding a stop leaves it unread until a row reports it, so only cancelling unblocks.
 */
export interface EnforcedRiskUnknownBracketEntry {
  /** Its order id, or a chase or TWAP's algo id; absent for a reserved send no row shows yet. */
  readonly orderId?: string;
  readonly side: OrderSide;
  /** Where it rests: its limit, or a trigger entry's trigger; for a fill, its price. */
  readonly price: number;
  readonly nativeSize: number;
  /** A heard fill the position does not hold yet: nothing rests to cancel, and it clears once the position does. */
  readonly filled?: true;
  /**
   * An entry-stop amend at this price is verified to unblock the side if the venue confirms its replacement. On an
   * `unboundedTrade` warning: the gate admits that add, within the max loss, before the venue answers, sent as an add
   * (no `fromStop`).
   */
  readonly addStopAt?: number;
  /** On an `unboundedTrade` warning: a market send in flight, to wait on; a cancel cannot reach it. */
  readonly pending?: true;
  /** On an `unboundedTrade` warning: its cancel is in flight, to wait on rather than ask for again. */
  readonly cancelling?: true;
}

/** The venue contract for replacing an entry's attached stop, including stops its earlier fills may carry. */
export interface EnforcedRiskEntryStopReplacement {
  readonly scope: 'order' | 'position' | 'unknown';
  /** True only when no earlier attached stop for this entry or its fills can remain live. */
  readonly replacesPrevious: boolean;
}

export interface EnforcedRiskCandidate {
  readonly side: OrderSide;
  /** One leg for most orders; a scaled ladder's legs are checked as one order. */
  readonly legs: readonly EnforcedRiskLeg[];
  readonly reduceOnly?: boolean;
  /** Close paths (closePosition, reduce chase, nukes, lock closes, TP/SL): always reducing. */
  readonly closesPosition?: boolean;
  /** Hedge mode: the leg the order targets through the venue's position-side parameter. */
  readonly positionSide?: PositionSide;
  /**
   * A stop-market trigger sent with the order (`PlaceOrderOpts.stopLoss`). The gate assumes the venue may apply it
   * to the whole position, replacing the position's stop: flat, every entry on the side prices at the farthest
   * bracket among them; open, the whole position (its lots, every working and reserved entry on the side and this
   * order) prices at the farther of the position's farthest stop and every bracket, and no worse than per order.
   * As defence in depth, the host still passes it ONLY when the venue places that stop atomically with the entry
   * (accepted or refused together) and scopes it to the order. Where the venue sends the bracket as separate orders
   * after the fill, or atomicity or scope is not known (Phemex and HyroTrader scope it to the position; Bybit's
   * `tpslMode: Partial` is order-scoped, but counts only once every engine sending Bybit orders sends it; TEAL-478),
   * the host passes none, and a flat order with no planned stop
   * then refuses `noStop`. Pricing does not rely on that premise; see `attachedStopOnResting` for the one place an
   * entry's own stop still matters. A plan or another entry's bracket never proves that an unread resting entry
   * has its own stop (TEAL-540). One at or past the market on the wrong side refuses `ownStopWrongSide` (TEAL-1281).
   */
  readonly attachedStop?: number;
  /**
   * `attachedStop` is the trader's own, on a side auto stop loss does not manage. Beside sized stops the order is then
   * priced with the resting entries that carry their own stop, as it reads once it rests. Never set under auto stop loss.
   */
  readonly ownStop?: true;
}

export interface EnforcedRiskBook {
  readonly ctx: RiskCurrencyContext;
  readonly policy: EnforcedRiskAccountPolicy;
  /** Margin-currency slice total plus its unrealized PnL, in the risk currency. */
  readonly adjustedBalance: number;
  /** This account's rows for this symbol. */
  readonly positions: readonly Position[];
  readonly positionsLoaded: boolean;
  /**
   * This account's working orders for this symbol, optimistic rows included. A stop being
   * edited may sit at its old or new price: `decideStopEdit` takes both from the edit itself.
   */
  readonly orders: readonly Order[];
  /**
   * Native remaining size (`orderNativeRemaining` on web). 0 means nothing is left to fill or
   * close, never "unknown": a sized stop reading 0 protects nothing, an entry reading 0 adds nothing.
   */
  readonly nativeRemaining: (order: Order) => number;
  /** Last price: what decides which side of the market an order rests on. */
  readonly referencePrice: number | undefined;
  /** `nativeLotStep`; undefined when the venue's units are unknown. */
  readonly lotStep: number | undefined;
  /** Stops to attach to new openings while flat; they do not install protection on existing entries. */
  readonly plannedStops?: { readonly long?: number; readonly short?: number };
  /**
   * Per side, the farthest bracket the side has held: every planned stop and every bracket an opening send
   * carried (`EnforcedRiskSend.bracketStop`), kept durable by the host beside the planned stop. It only grows:
   * there is no automatic reset, only the trader's explicit Clear (a host-side override behind a confirm). While
   * any resting entry's bracket is unknown (placed before a reload or on another device, its row carrying no
   * `stopLoss`), every entry on the side is priced no nearer than this, flat; open, the whole position is (round
   * 15). With the side's value missing or unreadable, such an entry refuses every opening (`unknownBracket`). It fails closed except after a Clear:
   * that accepted override can under-price an entry another device has in flight.
   */
  readonly farthestBrackets: { readonly long?: number; readonly short?: number };
  /**
   * The venue takes a reduce-only market order on this market. One-way closing credit is given only to what
   * is sent reduce-only, so without it a plain closer gets none and is gated as an opening.
   */
  readonly reduceOnlyMarket: boolean;
  /**
   * The host sends an outcome's `bracketStop` attached to a resting (limit or trigger) opening order on this market,
   * atomically with it, as it would the order's own `attachedStop`. A resting entry needs a stop of its own: a take
   * profit or close can flatten the position first, the venue then drops the position's stops, and the entry fills
   * with none. True: a resting part admitted riding an open position is sent with the farthest stop it was priced at
   * (`bracketStop`), and a flat one with its planned stop. False (or unreadable): only at-once (market) orders may go
   * without their own `attachedStop`; a resting one refuses `restingNeedsStop`.
   */
  readonly attachedStopOnResting: boolean;
  /**
   * The entries the venue's engine refuses, before sending, when they carry a stop loss (`entryStopRefusedOn`, TEAL-1038).
   * `resting`: a resting opening order refuses `restingNeedsStop`, its own `attachedStop` included. `market`: the refusal's
   * advice offers no market order that would carry one; the host refuses that send itself (`marketEntryStopLimit`).
   * Absent: none is known.
   */
  readonly entryStopRefused?: { readonly resting: boolean; readonly market: boolean };
  /**
   * Per position side, what a stop loss closing only part of the position must be worth at its trigger price
   * (`partialStopMinimum`, TEAL-1424).
   */
  readonly partialStopMinimum?: { readonly long?: number; readonly short?: number };
  /** Proven replacement semantics for this row's entry-stop amend; absent or unknown retains the strict result. */
  readonly entryStopReplacementOf?: (order: Order) => EnforcedRiskEntryStopReplacement | undefined;
  /**
   * A working row's bracket from its reservation (`withReservations` supplies its send's, and every amend's): the
   * row prices at the farther of this and its own `stopLoss`. Null when an amend may have removed its stop.
   */
  readonly bracketStopOf?: (order: Order) => number | null | undefined;
  /** Every known bracket the row may carry, whichever of its amends applied (`withReservations` supplies them). */
  readonly knownStopsOf?: (order: Order) => readonly number[] | undefined;
  /** The row may carry a bracket nobody read, whatever `bracketStopOf` says (`withReservations` supplies it). */
  readonly bracketUnreadOf?: (order: Order) => boolean;
  /**
   * Hedge mode: the leg a working row targets through the venue's position-side parameter (TEAL-487). A Binance hedge
   * closer (a sell on the long leg) is not reduce-only, so only this tells it from an entry on the other leg. Undefined
   * means unknown, and the row is read as an entry on its side (fail closed). A returned leg is trusted in any position
   * mode: return one only from the row's own venue position-side field, never inferred, and undefined in one-way
   * (Binance `BOTH`). The other leg for an opening row drops it from every risk read.
   */
  readonly legOf?: (order: Order) => PositionSide | undefined;
  /**
   * A working row whose lots may have filled unheard under worse terms than it shows: the walk still places
   * the row at its own terms and it pays no better than that fill (`withReservations` supplies its send's worst).
   */
  readonly worstFillOf?: (order: Order) => EnforcedRiskFill | undefined;
  readonly extraEntries?: readonly EnforcedRiskWorkingEntry[];
  /**
   * A reserved entry or owned fill's send, and the row it matched (`withReservations` supplies them): what links
   * the layers and fills of one order, which carry no id of their own.
   */
  readonly reservationOf?: (
    entry: EnforcedRiskWorkingEntry,
  ) => { readonly sendId: string; readonly orderId?: string } | undefined;
  /**
   * Per side, a max loss in the risk currency that replaces the policy's: auto stop loss freezes it when the side
   * opens (TEAL-517), so the stop does not chase the balance's unrealized PnL. Not positive and finite: the policy's.
   */
  readonly frozenMaxLoss?: { readonly long?: number; readonly short?: number };
  /**
   * Per side, a nearer auto stop band than `AUTO_STOP_MAX_ADVERSE_MOVE_BPS`, as the farthest adverse move from the
   * reference in basis points: what a venue's refusal of a stop past it taught (`autoStopMoveAfterRefusal`, TEAL-643).
   * On the book, like `frozenMaxLoss`, so every pricing of the side (the host's maintainer, its gate and previews)
   * uses it. Only ever tightens the band; a value that is not a positive number, or is wider, is ignored.
   */
  readonly autoStopMaxAdverseMoveBps?: { readonly long?: number; readonly short?: number };
  /**
   * Auto stop loss manages the side this book is read for. It only words messages (TEAL-615): none asks the trader to
   * add a stop, and no advice offers one (`addStopAt`). Nothing else in a decision, size or price reads it. A host that
   * sets it must read `autoStop` in `messageInfo` before translating.
   */
  readonly autoStopLoss?: true;
}

export type EnforcedRiskRefusal =
  | 'noStop'
  | 'notFullyStopped'
  | 'needsAttachedStop'
  | 'overRisked'
  | 'exceedsMaxLoss'
  | 'beyondLastStop'
  | 'unknownSize'
  | 'positionsNotLoaded'
  | 'noPrice'
  /** A non-finite or negative taker fee or safety buffer: every loss would read low. */
  | 'invalidFeeOrBuffer'
  /** A resting entry's bracket is unknown and `farthestBrackets` holds nothing readable for its side. */
  | 'unknownBracket'
  /**
   * A stop on the side sits at or past the market, so it fires at once, beside something that fills at once (this
   * order included): which comes first decides what that stop closes (TEAL-495).
   */
  | 'pastMarket'
  /**
   * A resting order with no `attachedStop` on a market where the host cannot attach a stop to a resting order
   * (`attachedStopOnResting` false): it could fill after the position closes, with no stop of its own. Or a resting order
   * on a venue whose engine refuses any that carries a stop (`entryStopRefused`).
   */
  | 'restingNeedsStop'
  /** The order's own `attachedStop` is at or past the price it fills at, so it closes nothing (TEAL-1281). */
  | 'ownStopWrongSide';

/** Shared entry-level context for an unbounded budget or stop-edit warning. */
export interface EnforcedRiskWarning {
  readonly message: string;
  readonly messageInfo?: EnforcedRiskMessageInfo;
  readonly entries: readonly EnforcedRiskUnknownBracketEntry[];
}

/**
 * Sizes are native. `reducingSize` always goes through (R3); only `openingSize` is checked.
 * `availableSize` is the whole opening part: a capped multi-leg order scales each leg by
 * `availableSize / openingSize`, then re-rounds and re-checks.
 */
export type EnforcedRiskDecision =
  | { readonly kind: 'allow'; readonly why: 'reducing' | 'modeOff' | 'exempt' | 'notEnforcedMarket' }
  | {
      readonly kind: 'fits';
      readonly reducingSize: number;
      readonly openingSize: number;
      readonly committedLoss: number;
      readonly maxLoss: number;
    }
  | {
      readonly kind: 'cap';
      readonly reducingSize: number;
      readonly openingSize: number;
      readonly availableSize: number;
      readonly committedLoss: number;
      readonly maxLoss: number;
    }
  | {
      readonly kind: 'refuse';
      readonly reason: EnforcedRiskRefusal;
      readonly reducingSize: number;
      readonly openingSize: number;
      readonly committedLoss?: number;
      readonly maxLoss?: number;
      /** How to protect an unbounded trade; absent where a checked cancel is what sends this order. */
      readonly warning?: EnforcedRiskWarning;
      /**
       * Entries contributing to an unread-bracket or beyond-stop refusal. A cancel action is offered only after
       * cancelling the complete named set admits this order; another refusal cause is reported first otherwise.
       * Heard fills await reconciliation into the position; they are not cancellation targets.
       */
      readonly unknownBracketEntries?: readonly EnforcedRiskUnknownBracketEntry[];
    };

export type EnforcedRiskStopState = 'none' | 'planned' | 'fully' | 'sizedLadder' | 'partially';

export interface EnforcedRiskStopSlice {
  /** Undefined for the planned stop. */
  readonly orderId?: string;
  readonly price: number;
  readonly closedSize: number;
  /** Loss on the slice at its buffered exit, fees included, in the risk currency. */
  readonly loss: number;
}

const WORKING_ENTRY = new Set<string>([
  OrderStatus.Open,
  OrderStatus.Creating,
  OrderStatus.Updating,
  // a cancel in flight can still fill
  OrderStatus.Canceling,
]);
/** The row targets the other hedge leg than its side opens: it closes that leg and cannot open its own side. */
const closesOtherLeg = (order: Order, legOf: EnforcedRiskBook['legOf']) => {
  const leg = legOf?.(order);
  return leg !== undefined && leg !== sideOfOrder(order.side);
};
/** A row the walk counts as a working opening order on `side`; pass the book's `legOf` so hedge closers are not. */
export const isWorkingOpeningOrder = (order: Order, side: OrderSide, legOf?: EnforcedRiskBook['legOf']) =>
  order.side === side &&
  !order.reduceOnly &&
  !order.close &&
  WORKING_ENTRY.has(order.status) &&
  !closesOtherLeg(order, legOf);
// a stop being cancelled protects nothing
const WORKING_STOP = new Set<string>([OrderStatus.Open, OrderStatus.Creating, OrderStatus.Updating]);
/** Exits that trigger only on an adverse move: past the market they fire at once (TEAL-495). */
const LOSS_SIDE_STOP = new Set<string>([OrderType.StopLoss, OrderType.TrailingStopLoss]);

const EPSILON = 1e-9;
/** Risk-currency helpers round to six decimals; this tolerance never applies to native quantities. */
const LOSS_EPSILON = 5e-7;

/**
 * Tied prices (an entry and a stop that may fire before it) whose every order the walk prices, and the orders it walks
 * over all of them together; past either it fails closed, reading the trade as unbounded. The orders cap is what one
 * entry beside the most stops a group holds takes (2 ** (MAX_TIE_GROUP - 1)), so any single full group is priced; two
 * entries beside six stops, or two tied prices of one entry and four stops each, are not (round 5: each order is a
 * whole walk, and 256 of them took a stop-edit snap past 500 ms).
 */
const MAX_TIE_PRICES = 6;
/** Events at one tied price past which its orders are not even listed. */
const MAX_TIE_GROUP = 8;
const MAX_TIE_ORDERS = 2 ** (MAX_TIE_GROUP - 1);
/**
 * Tie orders times the orders walked, past which the ties are not priced either (round 6, review B): each tie order is a
 * whole walk, so a full group beside forty entries took 0.4 s per stop edit. A full group is priced beside 32 orders.
 */
const MAX_TIE_WORK = MAX_TIE_ORDERS * 32;
/**
 * Worlds the count walks for entries with more than one place (TEAL-504) before it bounds them all with one world that
 * holds each such entry in full at every place, no lot of it booking a gain (fail closed). Each world is a whole walk
 * with its ties.
 */
const MAX_TERM_WORLDS = 48;
/** The part of an entry's size within which two splits of it are one world. */
const MASS_GRAIN = 2 ** -36;
/** Choices of bracket the venue floor walks for entries that have carried more than one, before it prices none. */
const MAX_FLOOR_BRACKETS = 16;

/**
 * The shared walk, ended at the first stop that leaves the trade flat within float noise: it stops only at exactly
 * zero, so a position of 0.013 + 0.009 against a stop for 0.022 walked on past its flatten (review B, round 3).
 */
const walkToFlat = <T extends LossWalkOrder>(
  start: { size: number; entryPrice: number },
  orders: readonly T[],
  sizeOf: (order: T) => number,
): LossWalkStep<T>[] => {
  const steps = walkLossDirection(start, orders, sizeOf);
  const flat = steps.findIndex((step) => step.kind !== 'entry' && step.sizeAfter <= EPSILON);
  return flat < 0 ? steps : steps.slice(0, flat + 1).map((step, k) => (k === flat ? { ...step, sizeAfter: 0 } : step));
};

/**
 * `price` remembered by its arguments: every world and tie walk prices the same slices again, and each price goes
 * through the market's rounding. A zero is never remembered, so -0 stays apart from 0.
 */
const remembered = (price: (a: number, b: number) => number) => {
  const rows = new Map<number, Map<number, number>>();
  return (a: number, b: number): number => {
    if (a === 0 || b === 0) return price(a, b);
    let row = rows.get(a);
    if (row === undefined) rows.set(a, (row = new Map()));
    let value = row.get(b);
    if (value === undefined) row.set(b, (value = price(a, b)));
    return value;
  };
};

/**
 * `sorted` (already in `order`) with `more` placed among it, as a stable sort of the two in that order places them: a
 * merge, since the tie walks join brackets into every walk.
 */
const mergeSorted = <T>(sorted: readonly T[], more: T[], order: (a: T, b: T) => number): readonly T[] => {
  if (more.length === 0) return sorted;
  more.sort(order);
  const merged: T[] = [];
  let i = 0;
  let j = 0;
  while (i < sorted.length && j < more.length) merged.push(order(more[j], sorted[i]) < 0 ? more[j++] : sorted[i++]);
  while (i < sorted.length) merged.push(sorted[i++]);
  while (j < more.length) merged.push(more[j++]);
  return merged;
};

const sideOfOrder = (side: OrderSide) => (side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short);
/** The stop farther from the market on the loss side: a long's lower, a short's higher; undefined ignored. */
const fartherOf = (side: PositionSide, a: number | undefined, b: number | undefined) =>
  a === undefined ? b : b === undefined ? a : side === PositionSide.Long ? Math.min(a, b) : Math.max(a, b);
const entrySideOf = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell);
const sumSizes = (legs: readonly EnforcedRiskLeg[]) => legs.reduce((total, leg) => total + leg.nativeSize, 0);
const isHedged = (positions: readonly Position[]) => positions.some((p) => p.positionMode === PositionMode.Hedged);
const isPositiveFinite = (value: number | null | undefined): value is number =>
  typeof value === 'number' && Number.isFinite(value) && value > 0;
const validPrice = isPositiveFinite;
const validSize = isPositiveFinite;
const validOrUndefined = (value: number | null | undefined) => (validPrice(value) ? value : undefined);

/** The working entry `stop` is attached to. */
const entryOfStop = (book: EnforcedRiskBook, entrySide: OrderSide, stop: Order): Order | undefined =>
  book.orders.find((row) => isWorkingOpeningOrder(row, entrySide, book.legOf) && isWaitingEntryLeg(stop, [row]));
/** The stop rows of entries still waiting on the book (`isWaitingEntryLeg`): each says where its own entry's stop rests. */
const waitingEntryStops = (book: EnforcedRiskBook): Order[] =>
  book.orders.filter(
    (order) =>
      order.type === OrderType.StopLoss &&
      WORKING_STOP.has(order.status) &&
      validPrice(order.price) &&
      isWaitingEntryLeg(order, book.orders),
  );
/** The farthest of `stops` that is `entry`'s own, at its limit where that exits worse; one being edited counts at both its prices. */
const listedStopOf = (
  side: PositionSide,
  entry: Order,
  stops: readonly Order[],
  edited?: { readonly orderId: string; readonly price: number },
): number | undefined =>
  stops.reduce<number | undefined>((far, stop) => {
    if (!isWaitingEntryLeg(stop, [entry])) return far;
    const to = edited?.orderId === stop.id ? validOrUndefined(edited.price) : undefined;
    const exit = fartherOf(side, stop.price, validOrUndefined(stop.extra?.conditionalOrderPrice));
    return fartherOf(side, far, fartherOf(side, exit, to));
  }, undefined);
/**
 * The size `entry`'s own `stops` close, each its own; everything for a whole one and for one that is part of the entry
 * (`followsItsEntry`). Undefined where none is listed.
 */
const listedSizeOf = (
  book: EnforcedRiskBook,
  entry: Order,
  stops: readonly Order[],
  edited?: { readonly orderId: string; readonly nativeSize?: EnforcedRiskStopSize },
): number | undefined =>
  stops.reduce<number | undefined>((total, stop) => {
    if (!isWaitingEntryLeg(stop, [entry])) return total;
    const listed = stop.close === true || stop.amount === 0 ? 'whole' : book.nativeRemaining(stop);
    const size = followsItsEntry(stop, entry)
      ? 'whole'
      : ((edited?.orderId === stop.id ? edited.nativeSize : undefined) ?? listed);
    return (total ?? 0) + (size === 'whole' ? Infinity : size);
  }, undefined);
/** Whether `entry` lists stops of its own that close less than all of `nativeSize`. */
const isPartlyStopped = (listedSize: number | undefined, nativeSize: number) =>
  listedSize !== undefined && !(listedSize >= nativeSize - EPSILON);
/**
 * Whether an edit of `stop`, one of a waiting entry's `stops`, is priced through that entry (`listedStopOf`), so it is
 * counted once, never as a stop of the position's too. Not moved farther past its own limit, where it would never fill.
 */
const pricesEntryStop = (
  book: EnforcedRiskBook,
  entrySide: OrderSide,
  stops: readonly Order[],
  stop: Order,
  to: { readonly price: number },
): boolean => {
  if (!stops.includes(stop)) return false;
  const limit = stop.extra?.conditionalOrderPrice;
  const isLong = entrySide === OrderSide.Buy;
  const isFarther = isLong ? to.price < stop.price : to.price > stop.price;
  if (isFarther && validPrice(limit) && (isLong ? limit > to.price : limit < to.price)) return false;
  return entryOfStop(book, entrySide, stop) !== undefined;
};
/** Quanto PnL divides by the BTC price; without one every loss reads as zero. */
const conversionReady = ({ market, btcPrice }: RiskCurrencyContext) => !market.info?.isQuanto || validPrice(btcPrice);
const takerFeeOf = (ctx: RiskCurrencyContext) => ctx.market.takerFee ?? ENFORCED_RISK_FALLBACK_TAKER_FEE;
const validRate = (rate: number) => Number.isFinite(rate) && rate >= 0;
const costsReady = (ctx: RiskCurrencyContext, policy: { readonly bufferBps: number }) =>
  validRate(takerFeeOf(ctx)) && validRate(policy.bufferBps);

type Lot = { size: number; price: number };
type SidePosition = { readonly nativeSize: number; readonly lots: readonly Lot[] };

/**
 * Every open row on the side, one lot each (a venue may report isolated and cross rows for one
 * symbol). Null when a row's native size or entry is unknown (§10: refuse, never assume flat).
 */
const sidePosition = (book: EnforcedRiskBook, side: PositionSide): SidePosition | null => {
  const lots: Lot[] = [];
  for (const position of book.positions) {
    if (position.side !== side) continue;
    const nativeSize = nativePositionSize(position, book.ctx.market);
    if (nativeSize === null || !Number.isFinite(nativeSize)) return null;
    if (nativeSize <= 0) continue;
    // an entry of 0 would price the lot as profit
    if (!validPrice(position.entryPrice)) return null;
    lots.push({ size: nativeSize, price: position.entryPrice });
  }
  return { nativeSize: lots.reduce((total, lot) => total + lot.size, 0), lots };
};

const holdsPositionOn = (book: EnforcedRiskBook, side: PositionSide) => (sidePosition(book, side)?.nativeSize ?? 0) > 0;

export interface EnforcedRiskExposure {
  readonly reducingSize: number;
  readonly openingSize: number;
  readonly openingSide: PositionSide;
  /** One-way mode against a position whose native size is unknown: the split cannot be known. */
  readonly unknown: boolean;
}

export interface EnforcedRiskClassifyOptions {
  /** What orders already working on its side may close first (one-way); `Infinity` takes it all. */
  readonly pendingCloses?: number;
  /** The venue takes a reduce-only market order here: without it, a plain closer earns no credit. */
  readonly reduceOnlyMarket?: boolean;
}

/**
 * Split an order into what it closes and what it opens (§5.4). Reduce-only orders and close
 * paths are all reducing and never sized. In one-way mode an opposite-side market order closes up to
 * the position less `pendingCloses` and opens the excess on the other side, but only where the venue
 * takes a reduce-only market order: the credited part is sent reduce-only, so nothing else closing the
 * position first can make it open. One that rests (a limit or a trigger) earns no closing credit, as a
 * resting entry earns none. In hedge mode the targeted leg decides.
 */
export const classifyExposure = (
  candidate: EnforcedRiskCandidate,
  positions: readonly Position[],
  market: RiskCurrencyContext['market'],
  { pendingCloses = 0, reduceOnlyMarket = false }: EnforcedRiskClassifyOptions = {},
): EnforcedRiskExposure => {
  const total = sumSizes(candidate.legs);
  const openingSide = sideOfOrder(candidate.side);
  if (candidate.reduceOnly || candidate.closesPosition) {
    return { reducingSize: total, openingSize: 0, openingSide, unknown: false };
  }
  if (isHedged(positions)) {
    const closesLeg = candidate.positionSide !== undefined && candidate.positionSide !== openingSide;
    return closesLeg
      ? { reducingSize: total, openingSize: 0, openingSide, unknown: false }
      : { reducingSize: 0, openingSize: total, openingSide, unknown: false };
  }
  let opposite = 0;
  for (const position of positions) {
    if (position.side === openingSide) continue;
    const nativeSize = nativePositionSize(position, market);
    if (nativeSize === null) return { reducingSize: 0, openingSize: total, openingSide, unknown: true };
    opposite += nativeSize;
  }
  const atOnce = candidate.legs.every((leg) => leg.marketFilled && leg.trigger === undefined);
  if (!atOnce || !reduceOnlyMarket || opposite <= 0) {
    return { reducingSize: 0, openingSize: total, openingSide, unknown: false };
  }
  // NaN is unreadable; Infinity is an unsized close in flight, which may take the whole position
  if (!(pendingCloses >= 0)) return { reducingSize: 0, openingSize: total, openingSide, unknown: true };
  const credit = Math.min(total, Math.max(0, opposite - pendingCloses));
  // float noise in either part is no order: a 1e-17 opening would read as a flip
  const noise = 1e-9 * total;
  const reducingSize = credit <= noise ? 0 : total - credit <= noise ? total : credit;
  return { reducingSize, openingSize: total - reducingSize, openingSide, unknown: false };
};

/**
 * One-way: what orders on `side` may close of the opposite position before a new one does, so none of it
 * is closing credit for that order: its plain working rows, every reservation on it (reduce-only closes in
 * flight included) and fills heard that the position does not hold yet (`withReservations` puts the last
 * two in `extraEntries`). A resting reduce-only row (a stop, a take profit) is not counted. NaN when
 * unreadable; Infinity while an unsized close is in flight.
 */
const pendingCloseSize = (book: EnforcedRiskBook, side: OrderSide): number => {
  let total = 0;
  for (const order of book.orders) {
    if (!isWorkingOpeningOrder(order, side)) continue;
    const remaining = book.nativeRemaining(order);
    total += Number.isFinite(remaining) && remaining >= 0 ? remaining : NaN;
  }
  for (const entry of book.extraEntries ?? []) {
    if (entry.side !== side) continue;
    const size = entry.nativeSize;
    total += Number.isFinite(size) && size >= 0 ? size : entry.closeOnly && size === Infinity ? Infinity : NaN;
  }
  return total;
};

/** A working entry as the walk places it. */
type WalkedLeg = EnforcedRiskLeg &
  Pick<EnforcedRiskWorkingEntry, 'worstFill' | 'latestRest' | 'filled' | 'alternateTerms' | 'knownStops'>;

/** `price` places the entry on the walk; `fillPrice` is what it pays once it fills. */
/** `bracket`: its own known bracket, which closes what it opens once the trade has gone flat before it fills. */
type WalkEntry = LossWalkOrder & {
  role: 'entry';
  candidate: boolean;
  fillPrice: number;
  bracket?: number;
  /** The working entry it walks (never the candidate's legs). */
  resting?: BeyondCause;
};
type WalkStop = LossWalkOrder & {
  role: 'stop';
  /** A venue-proven position stop is cancelled when the position goes flat. */
  position?: true;
  orderId?: string;
  exitPrice: number;
  marketExit: boolean;
  /** An entry's own bracket at or through that entry's price: it exists only once the entry has filled. */
  atOwnFill?: true;
};
type WalkItem = WalkEntry | WalkStop;

/**
 * Every order the venue may take the events at one tied price in (review A B2, review B B1, round 4): each order of the
 * entries, and each stop before or after each entry, an entry's own bracket only after it. Between two entries the
 * stops fire worst exit first (`stops` comes sorted so): what a run of stops closes together does not depend on their
 * order, so the worst exits first cost most. Orders that walk alike are listed once. Undefined past `MAX_TIE_GROUP`
 * events or `limit` orders.
 */
const ordersAtTie = (
  entries: readonly WalkItem[],
  stops: readonly WalkStop[],
  ownBrackets: ReadonlyMap<WalkItem, WalkStop>,
  exitOf: (stop: WalkStop) => number,
  limit: number,
): WalkItem[][] | undefined => {
  if (entries.length + stops.length > MAX_TIE_GROUP) return undefined;
  const keys = new Map<WalkItem, string>();
  const keyOf = (item: WalkItem) => {
    let key = keys.get(item);
    if (key === undefined) {
      key =
        item.role === 'entry'
          ? `e${item.fillPrice}:${item.remaining}:${item.bracket ?? ''}:${item.candidate}`
          : `s${exitOf(item)}:${item.remaining}:${item.position ?? false}`;
      keys.set(item, key);
    }
    return key;
  };
  const orders = new Map<string, WalkItem[]>();
  /** With the entries in `sequence`, each stop's gap: 0 before every entry, k after the k-th. */
  const place = (sequence: readonly WalkItem[]): boolean => {
    const earliest = stops.map((stop) => sequence.findIndex((entry) => ownBrackets.get(entry) === stop) + 1);
    const gaps = stops.map(() => 0);
    const assign = (i: number): boolean => {
      if (i === stops.length) {
        const order = [
          ...stops.filter((_, s) => gaps[s] === 0),
          ...sequence.flatMap((entry, k) => [entry, ...stops.filter((_, s) => gaps[s] === k + 1)]),
        ];
        orders.set(order.map(keyOf).join('|'), order);
        return orders.size <= limit;
      }
      for (gaps[i] = earliest[i]; gaps[i] <= sequence.length; gaps[i]++) if (!assign(i + 1)) return false;
      return true;
    };
    return assign(0);
  };
  const permute = (left: readonly WalkItem[], sequence: readonly WalkItem[]): boolean => {
    if (left.length === 0) return place(sequence);
    const tried = new Set<string>();
    return left.every((entry, i) => {
      if (tried.has(keyOf(entry))) return true;
      tried.add(keyOf(entry));
      return permute([...left.slice(0, i), ...left.slice(i + 1)], [...sequence, entry]);
    });
  };
  return permute(entries, []) ? [...orders.values()] : undefined;
};

interface TradeModel {
  readonly side: PositionSide;
  readonly stopState: EnforcedRiskStopState;
  /** Infinity when the trade's loss is unbounded (no stop, or part of it unstopped). */
  readonly committedLoss: number;
  readonly maxLoss: number;
  readonly slices: readonly EnforcedRiskStopSlice[];
  /**
   * Existing entries that fill only after the stops have flattened the trade, opening a position
   * no stop beyond them covers. Any makes the committed loss unbounded.
   */
  readonly entriesBeyondLastStop: number;
  readonly candidateBeyondLastStop: boolean;
  /** A working entry or stop whose size, price or bracket cannot be read: the model is not an answer. */
  readonly unknown?: ModelUnknown;
  /** With `unknownBracket`: the entries whose bracket cannot be read. */
  readonly unknownBracketEntries?: readonly EnforcedRiskUnknownBracketEntry[];
  /** Unread blockers: verified resting cancellations, or heard fills awaiting the position update. */
  readonly beyondUnknownEntries?: readonly EnforcedRiskUnknownBracketEntry[];
  /** Every working entry the walk finds beyond the last stop (never the candidate): `entriesToClear` names them. */
  readonly beyondCauses?: readonly BeyondCause[];
  /** Every working entry the walk holds (never the candidate). */
  readonly resting?: readonly BeyondCause[];
  /**
   * The working entries each of the walk's views finds beyond the last stop: per order, the whole position, flat, and
   * each of those again with only the entries that carry no stop of their own (`bare.`). An edit strands an entry anew
   * where a view finds it that did not before (review A B2).
   */
  readonly beyondByView?: Readonly<Record<string, readonly BeyondCause[]>>;
  /** A resting entry with no known stop of its own walks beside one (or a resting candidate) that carries a stop. */
  readonly mixedBrackets?: true;
  /** With `stopOverride`: whether the walk priced that stop at the override's price and size. */
  readonly overrideStopPriced: boolean;
  /**
   * With `stopOverride`: the walk dropped that stop because its limit is on the wrong side, so it protects nothing. The
   * walk without it is the venue's own world, unlike a stop it cannot find or read (TEAL-493).
   */
  readonly overrideStopProtectsNothing?: true;
  /**
   * Unbounded through unpriced term worlds or tied prices (unlisted orders, or one leaving the trade open).
   * This is not evidence of an unbounded venue path, so it supplies no stopped-part or prior-loss bound.
   */
  readonly worldsUnpriced?: true;
  /**
   * The per-order walk set aside position stops a flat may cancel first (TEAL-575): its slices omit them, so they
   * supply no stopped-part bound.
   */
  readonly flatDroppedStops?: true;
  /**
   * Open beside a venue stop: the farthest of the venue's stops and every bracket in play (an unread one at the
   * record), the candidate's excepted. A resting part riding the position is sent with it attached.
   */
  readonly ridingBracket?: number;
  /**
   * A lower bound on the venue's worst loss over every world the gate models (round 6). It walks one world's sequence:
   * each entry at its own terms (every amend landed, nothing filled unheard), its own bracket closing its own size from
   * its fill, the venue's stops standing once the trade is flat and a stop firing first at a tie; it charges each fill
   * no more than that world does. Beside a bare walk, the worse of that and the same world with every entry carrying a
   * stop cancelled. Infinity where that world never closes the trade: the venue is surely unbounded. -Infinity where
   * the walk prices no such world (a candidate, or flat with no venue stop). The committed loss may read the venue high.
   */
  readonly venueFloor: number;
  /**
   * Where each working entry may fill on the walk, as a range of prices: its own terms to the latest older terms it may
   * still rest at. Entries that fill at once have none.
   */
  readonly entryFills?: readonly (readonly [number, number])[];
}

/** `pastMarket`: a stop past the market fires at once beside a fill that may land before or after it (TEAL-495). */
type ModelUnknown = 'unknownSize' | 'noPrice' | 'unknownBracket' | 'pastMarket';

/** A working entry the walk found beyond the last stop: `source` is its row or extra entry, which `excludeEntries` takes. */
interface BeyondCause extends Pick<EnforcedRiskWorkingEntry, 'stop' | 'filled' | 'bracketUnread'> {
  readonly source: Order | EnforcedRiskWorkingEntry;
  readonly named: EnforcedRiskUnknownBracketEntry;
}

interface ModelOptions {
  readonly candidateLegs?: readonly EnforcedRiskLeg[];
  readonly attachedStop?: number;
  /** `attachedStop` is the trader's own (`EnforcedRiskCandidate.ownStop`). */
  readonly ownStop?: true;
  /** With no `attachedStop`, the candidate carries `ridingBracket` as its own bracket (a resting rider). */
  readonly carryBracket?: boolean;
  readonly withoutWorkingEntries?: boolean;
  /** Working entries walked as if cancelled (by their row or extra entry). */
  readonly excludeEntries?: ReadonlySet<Order | EnforcedRiskWorkingEntry>;
  /** Walk only the working entries with no known stop of their own, as if every one carrying a stop were cancelled. */
  readonly unbracketedOnly?: boolean;
  readonly stopOverride?: {
    readonly orderId: string;
    readonly price: number;
    readonly nativeSize?: EnforcedRiskStopSize;
  };
  /**
   * Every working entry on the side carries this as its own stop, whatever its row or reservation shows: the world auto
   * stop loss sends and amends toward, where each entry's attached stop sits at the side's one stop price (TEAL-517).
   */
  readonly entryBracketsAt?: number;
  /** With `entryBracketsAt`, only these working entries carry it; the rest keep their own bracket (TEAL-645). */
  readonly entryBracketsFor?: (source: EntrySource) => boolean;
  /**
   * These working entries, whose bracket cannot be read, carry it at the side's record, the farthest it may be: the
   * world where that bracket exists (TEAL-494). Without a readable record they stay unread.
   */
  readonly unreadBracketsAt?: ReadonlySet<EntrySource>;
}

const resolveMaxLoss = (
  book: EnforcedRiskBook,
  side: PositionSide,
  maxLoss: EnforcedRiskMaxLoss,
  conversionPrice: number,
): number => {
  const frozen = side === PositionSide.Long ? book.frozenMaxLoss?.long : book.frozenMaxLoss?.short;
  if (isPositiveFinite(frozen)) return frozen;
  if (maxLoss.kind === 'percentOfAdjustedBalance') {
    return Number.isFinite(book.adjustedBalance) && book.adjustedBalance > 0
      ? (maxLoss.value / 100) * book.adjustedBalance
      : 0;
  }
  return quoteToRiskCurrency(book.ctx, maxLoss.value, conversionPrice);
};

/** The walk priced the trade, and nothing fills after the stops have closed it. */
const coversEveryEntry = (model: TradeModel) =>
  !model.unknown && model.entriesBeyondLastStop === 0 && !model.candidateBeyondLastStop;

/**
 * The forward function, fail-closed over cancels (TEAL-485). Cancels never reach the gate, so a resting entry with no
 * known stop of its own may not rely on another resting entry's stop (or a resting candidate's) to close what it opens:
 * that entry may be cancelled first. Where the walk covers every entry, it walks again with only the entries that carry
 * no stop (at-once candidate legs kept: they fill at once, but flat with no venue or planned stop their own stop covers
 * only their own lot, so there they go too); any it finds beyond is beyond, named to cancel. Where that
 * walk is unbounded with nothing beyond (flat with no stop at all: an unread entry may carry none), every entry it holds
 * is (CodeRabbit r4869130293).
 */
const modelTrade = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  options: ModelOptions = {},
): TradeModel => {
  const model = walkTrade(book, side, policy, position, options);
  if (!model.mixedBrackets) return model;
  const restingCandidate = (options.candidateLegs ?? []).some(
    (leg) => !(leg.marketFilled && leg.trigger === undefined),
  );
  // flat with no venue or planned stop, an at-once candidate's own stop may close only its own lot (review A B1, round 4)
  const ownLotOnly = position.nativeSize <= 0 && model.stopState === 'none';
  const bare = walkTrade(book, side, policy, position, {
    ...options,
    unbracketedOnly: true,
    ...((restingCandidate || ownLotOnly) && (validPrice(options.attachedStop) || options.carryBracket)
      ? { candidateLegs: undefined, attachedStop: undefined, carryBracket: false }
      : {}),
  });
  const beyondByView = {
    ...model.beyondByView,
    ...Object.fromEntries(Object.entries(bare.beyondByView ?? {}).map(([view, causes]) => [`bare.${view}`, causes])),
  };
  // the bare walk is the world with every entry carrying a stop cancelled; a candidate it drops is no such world
  const venueFloor = (options.candidateLegs ?? []).length > 0 ? -Infinity : Math.max(model.venueFloor, bare.venueFloor);
  // with no stop at all (flat, nothing planned), the bare walk is unbounded with nothing beyond: every entry it holds
  const open = coversEveryEntry(bare) && !Number.isFinite(bare.committedLoss) && Number.isFinite(model.committedLoss);
  if (bare.unknown || !coversEveryEntry(model) || (coversEveryEntry(bare) && !open)) {
    return { ...model, beyondByView, venueFloor };
  }
  const causes = open ? (bare.resting ?? []) : (bare.beyondCauses ?? []);
  const stranded = causes.map((cause) => cause.named);
  const { beyondUnknownEntries: _covered, ...rest } = model;
  return {
    ...rest,
    beyondByView: open ? { ...beyondByView, 'bare.open': causes } : beyondByView,
    venueFloor,
    committedLoss: Infinity,
    entriesBeyondLastStop: open ? causes.length : bare.entriesBeyondLastStop,
    candidateBeyondLastStop: bare.candidateBeyondLastStop,
    ...(causes.length > 0 ? { beyondCauses: causes } : {}),
    ...(stranded.length > 0 ? { beyondUnknownEntries: stranded } : {}),
  };
};

/** A size that may fill: an entry, or a leg of the order being judged. `at` undefined fills at once. */
interface FillingPart {
  /** The venue order it belongs to: layers of one order are not beside each other. */
  readonly orderId?: string;
  readonly at?: number;
  readonly size: number;
}

/** The side's `partialStopMinimum`, where its venue has one. */
const partialMinimumOf = (book: EnforcedRiskBook, side: PositionSide): number | undefined => {
  const minimum = side === PositionSide.Long ? book.partialStopMinimum?.long : book.partialStopMinimum?.short;
  return validPrice(minimum) ? minimum : undefined;
};

/** A native size worth less than `minimum` at `price`, in the market's quote currency. */
export const isSmallStop = (
  market: Pick<Market, 'contractSize' | 'isInverse'>,
  minimum: number,
  size: number,
  price: number,
): boolean => {
  const contract = market.contractSize ?? 1;
  const worth = market.isInverse ? size * contract : size * contract * price;
  return validSize(size) && worth < minimum * (1 - EPSILON);
};

/**
 * A partial stop must still be worth the venue's minimum when it fires (TEAL-1424).
 * Whether a stop is partial is judged against all that may be open when price reaches it.
 */
const smallStops = (book: EnforcedRiskBook, side: PositionSide, held: number, parts: readonly FillingPart[]) => {
  const minimum = partialMinimumOf(book, side);
  if (minimum === undefined) return undefined;
  const isNearer = (a: number, b: number) => (side === PositionSide.Long ? a > b : a < b);
  /** Where each venue stop left in closes, and how much. */
  const closes: { readonly at: number; readonly size: number }[] = [];
  /** What may be open as price reaches `at`, apart from the entry `without`. */
  const openAt = (at: number, without?: number) => {
    const own = without === undefined ? undefined : parts[without];
    const isOwn = (part: FillingPart, index: number) =>
      index === without || (part.orderId !== undefined && own !== undefined && own.orderId === part.orderId);
    const entered = parts.reduce(
      (total, part, index) =>
        validSize(part.size) && !isOwn(part, index) && (part.at === undefined || isNearer(part.at, at))
          ? total + part.size
          : total,
      held,
    );
    const closed = closes.reduce((total, close) => (isNearer(close.at, at) ? total + close.size : total), 0);
    return Math.max(entered - closed, 0);
  };
  return {
    /**
     * Which of the venue's stops are under it. Those at one trigger are judged alike, for the venue promises no order
     * between them.
     */
    dropped: (stops: readonly WalkItem[]): ReadonlySet<WalkItem> => {
      const dropped = new Set<WalkItem>();
      const triggers = [...new Set(stops.map((stop) => stop.price))].sort((a, b) => (isNearer(a, b) ? -1 : 1));
      for (const at of triggers) {
        const open = openAt(at);
        let size = 0;
        for (const stop of stops) {
          if (stop.price !== at) continue;
          if (stop.remaining === 0) size = open;
          else if (stop.remaining < open * (1 - EPSILON) && isSmallStop(book.ctx.market, minimum, stop.remaining, at))
            dropped.add(stop);
          else size += stop.remaining;
        }
        closes.push({ at, size: Math.min(size, open) });
      }
      return dropped;
    },
    /** Whether the stop entry `index` brings is under it: small, and beside something else still open. */
    dropsBracket: (index: number, stop: number) => {
      const { size } = parts[index];
      return isSmallStop(book.ctx.market, minimum, size, stop) && openAt(stop, index) > size * EPSILON;
    },
  };
};

/**
 * The forward function (§4.1): if price walks from here toward the stops, filling every
 * working entry and every stop on the way, what does the trade lose, fees and buffer
 * included? The walk's structure is the chart's (`walkLossDirection`); its slices are priced
 * with the inverse-safe PnL helper over native sizes, lot by lot, so no averaged entry is
 * needed and linear, inverse and quanto markets share one path.
 */
const walkTrade = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  options: ModelOptions = {},
): TradeModel => {
  const { ctx } = book;
  const reference = book.referencePrice as number;
  // an order cancelled takes every layer of it
  const excluded = options.excludeEntries && cancelledWith(book.extraEntries, options.excludeEntries);
  const isLong = side === PositionSide.Long;
  const entrySide = entrySideOf(side);
  const buffer = policy.bufferBps / 10_000;
  const feeRate = takerFeeOf(ctx);
  const entryFill = (price: number, market: boolean) => (market ? price * (isLong ? 1 + buffer : 1 - buffer) : price);
  const exitFill = (price: number, market: boolean) => (market ? price * (isLong ? 1 - buffer : 1 + buffer) : price);
  const onLossSide = (price: number) => (isLong ? price < reference : price > reference);
  const worseEntry = (a: number, b: number) => (isLong ? Math.max(a, b) : Math.min(a, b));
  const worseExit = (a: number, b: number) => (isLong ? Math.min(a, b) : Math.max(a, b));
  /** `a` is reached after `b` as price walks toward the stops. */
  const reachedAfter = (a: number, b: number) => (isLong ? a < b : a > b);
  const fee = remembered(
    (size: number, price: number) => Math.abs(positionValueInRiskCurrency(ctx, size, price)) * feeRate,
  );
  const lossAt = new Map<number, (entry: number, exit: number) => number>();
  const loss = (size: number, entry: number, exit: number) => {
    let at = lossAt.get(size);
    if (at === undefined)
      lossAt.set(size, (at = remembered((from, to) => -pnlInRiskCurrency(ctx, size, from, to, isLong))));
    return at(entry, exit);
  };

  const flat = position.nativeSize <= 0;
  /**
   * Every place an entry may stand (TEAL-504): its own terms; older terms it may still rest at (`latestRest`, and while
   * it may, the level of its worst fill); held from the start where lots may have filled unheard (`worstFill`) or older
   * terms fill at once. A place is a price on the walk, or undefined: held from the start (filled at once or unheard).
   * `walkAt` is the latest place on the walk, where it is stranded soonest, and `places` starts with it. Every place
   * pays `fillPrice`, the worst fill of them all. The count walks each place and every split of the size among them
   * and keeps the worst: a later place at a worse price can price less loss, where a nearer stop with a far limit closes
   * the earlier fill (reviews A F1, B B2).
   */
  const placeEntry = (
    leg: WalkedLeg,
  ):
    | { readonly fillPrice: number; readonly walkAt?: number; readonly places: readonly (number | undefined)[] }
    | { readonly unknown: 'unknownSize' | 'noPrice' } => {
    const placed = placeOwnTerms(leg);
    if ('unknown' in placed) return placed;
    const { worstFill, latestRest } = leg;
    let { fillPrice } = placed;
    const places: (number | undefined)[] = [placed.walkAt];
    if (worstFill) {
      if (!validPrice(worstFill.price)) return { unknown: 'noPrice' };
      const worst = entryFill(worstFill.price, worstFill.marketFilled);
      fillPrice = isLong ? Math.max(fillPrice, worst) : Math.min(fillPrice, worst);
      places.push(undefined);
    }
    if (latestRest !== undefined) {
      // either infinity is older terms that fill at once: held from the start
      if (Number.isNaN(latestRest) || (Number.isFinite(latestRest) && latestRest <= 0)) return { unknown: 'noPrice' };
      places.push(Number.isFinite(latestRest) && onLossSide(latestRest) ? latestRest : undefined);
      // older terms rest no earlier than the worst fill among them
      if (worstFill && !worstFill.marketFilled && onLossSide(worstFill.price)) places.push(worstFill.price);
    }
    const walkAt = places.reduce<number | undefined>(
      (latest, at) => (at === undefined || (latest !== undefined && !reachedAfter(at, latest)) ? latest : at),
      undefined,
    );
    const others = places.filter((at, i) => at !== walkAt && places.indexOf(at) === i);
    return walkAt === undefined
      ? { fillPrice, places: [undefined] }
      : { fillPrice, walkAt, places: [walkAt, ...others] };
  };
  const placeOwnTerms = (
    leg: EnforcedRiskLeg,
  ): { readonly fillPrice: number; readonly walkAt?: number } | { readonly unknown: 'unknownSize' | 'noPrice' } => {
    if (!validSize(leg.nativeSize)) return { unknown: 'unknownSize' };
    const { trigger } = leg;
    if (trigger !== undefined) {
      if (!validPrice(trigger) || !(leg.marketFilled || validPrice(leg.price))) return { unknown: 'noPrice' };
      if (onLossSide(trigger)) {
        // inactive until price reaches the trigger; a limit beyond it then rests until price reaches that
        const walkAt = leg.marketFilled
          ? trigger
          : isLong
            ? Math.min(trigger, leg.price)
            : Math.max(trigger, leg.price);
        return { walkAt, fillPrice: entryFill(leg.marketFilled ? trigger : leg.price, leg.marketFilled) };
      }
      // a profit-side trigger activates before price turns toward the stops: an ordinary leg from then on
    }
    let legPrice = leg.price;
    if (!validPrice(legPrice)) {
      // a market row fills at the market; a resting row with no price could rest anywhere
      if (!leg.marketFilled) return { unknown: 'noPrice' };
      legPrice = reference;
    }
    const fillPrice = entryFill(legPrice, leg.marketFilled);
    return !leg.marketFilled && onLossSide(legPrice) ? { walkAt: fillPrice, fillPrice } : { fillPrice };
  };

  const lots: Lot[] = position.lots.map((lot) => ({ ...lot }));
  let committed = 0;
  let unknown: ModelUnknown | undefined;
  /** The venue's stops and every entry with one place: each world walks these, and its own places of the rest. */
  const walkItems: WalkItem[] = [];
  /** Entries with more than one place (`placeEntry`), placed per world. */
  const variants: {
    readonly leg: WalkedLeg;
    readonly candidate: boolean;
    readonly bracket?: number;
    readonly resting?: BeyondCause;
    readonly fillPrice: number;
    readonly places: readonly (number | undefined)[];
  }[] = [];
  const entryFills: [number, number][] = [];
  /** Heard fills the position does not hold yet: with its lots, all that is surely held at the start. */
  let heardSize = 0;
  /**
   * The venue floor's world (round 6, review A B2): every entry at its own terms, as if each amend landed and nothing
   * filled unheard, paying no more than where it fills on the walk. Each entry, and each that fills at once (`atOnce`,
   * whose bracket closes its own size), holds one of `brackets`: an entry that has carried more than one holds one of
   * them, which the gate cannot tell (TEAL-504).
   */
  type FloorBrackets = readonly (number | undefined)[];
  const floor: {
    entries: { readonly entry: WalkEntry; readonly brackets: FloorBrackets }[];
    lots: Lot[];
    committed: number;
    atOnce: { readonly size: number; readonly brackets: FloorBrackets }[];
  } = {
    entries: [],
    lots: position.lots.map((lot) => ({ ...lot })),
    committed: 0,
    atOnce: [],
  };
  const walkEntry = (leg: WalkedLeg, candidate: boolean, at: { price: number; fillPrice: number }, bracket?: number) =>
    ({
      role: 'entry',
      candidate,
      type: OrderType.Limit,
      price: at.price,
      fillPrice: at.fillPrice,
      amount: leg.nativeSize,
      filled: 0,
      remaining: leg.nativeSize,
      reduceOnly: false,
      ...(bracket === undefined ? {} : { bracket }),
    }) satisfies WalkEntry;
  const addEntry = (leg: WalkedLeg, candidate: boolean, bracket: number | undefined, resting?: BeyondCause) => {
    if (leg.nativeSize === 0) return;
    const placed = placeEntry(leg);
    if ('unknown' in placed) {
      unknown ??= placed.unknown;
      return;
    }
    const { walkAt, fillPrice, places } = placed;
    // known wherever `placed` is: placeEntry starts from it
    const own = placeOwnTerms(leg) as { readonly fillPrice: number; readonly walkAt?: number };
    if (!candidate && walkAt !== undefined) {
      // every place on the walk it may fill at, from the market where its own terms fill at once
      const fills = [
        ...places.flatMap((at) => (at === undefined ? [] : [at])),
        ...(own.walkAt === undefined ? [reference] : []),
      ];
      entryFills.push([Math.min(...fills), Math.max(...fills)]);
    }
    const brackets: FloorBrackets =
      bracket === undefined ? [undefined] : [...new Set([bracket, ...(leg.knownStops ?? []).filter(validPrice)])];
    // the venue floor's world holds an order with an unanswered amend at the terms the book's other entry for it shows
    if (!leg.alternateTerms && own.walkAt !== undefined) {
      // a limit marketable once its trigger activates it pays no more than the market there
      const market = entryFill(own.walkAt, leg.marketFilled);
      const ownFill = isLong ? Math.min(own.fillPrice, market) : Math.max(own.fillPrice, market);
      floor.entries.push({ entry: walkEntry(leg, candidate, { price: own.walkAt, fillPrice: ownFill }), brackets });
    } else if (!leg.alternateTerms) {
      floor.lots.push({ size: leg.nativeSize, price: own.fillPrice });
      floor.committed += fee(leg.nativeSize, own.fillPrice);
      floor.atOnce.push({ size: leg.nativeSize, brackets });
    }
    if (places.length > 1) {
      variants.push({
        leg,
        candidate,
        fillPrice,
        places,
        ...(bracket === undefined ? {} : { bracket }),
        ...(resting ? { resting } : {}),
      });
      return;
    }
    if (walkAt !== undefined) {
      walkItems.push({
        ...walkEntry(leg, candidate, { price: walkAt, fillPrice }, bracket),
        ...(resting ? { resting } : {}),
      });
      return;
    }
    // Profit-side and market entries fill before price turns toward the stops: the worst case.
    lots.push({ size: leg.nativeSize, price: fillPrice });
    committed += fee(leg.nativeSize, fillPrice);
    if (leg.filled) heardSize += leg.nativeSize;
  };

  const restingEntries: (WalkedLeg &
    Pick<EnforcedRiskWorkingEntry, 'stop' | 'knownStops' | 'bracketUnread'> &
    BeyondCause)[] = [];
  let hasVenueStop = false;
  /** A stop at or past the market: it fires at once, so the walk takes it at the reference (TEAL-495). */
  let firesAtOnce = false;
  let overrideStopPriced = false;
  let overrideStopProtectsNothing = false;
  // the host's record: the farthest an unread bracket may be
  const entryStops = waitingEntryStops(book);
  const recorded = isLong ? book.farthestBrackets?.long : book.farthestBrackets?.short;
  const unreadAt = (source: EntrySource) =>
    options.unreadBracketsAt?.has(source) && validPrice(recorded) ? recorded : undefined;
  const bracketsAt = (source: EntrySource) =>
    options.entryBracketsFor === undefined || options.entryBracketsFor(source) ? options.entryBracketsAt : undefined;
  for (const order of book.orders) {
    if (order.side === entrySide) {
      if (options.withoutWorkingEntries) continue;
      if (!isWorkingOpeningOrder(order, entrySide, book.legOf)) continue;
      if (excluded?.has(order)) continue;
      // a trigger order's `price` is its trigger; a stop-limit executes at its own limit once activated
      const triggered = order.type !== OrderType.Limit && order.type !== OrderType.Market;
      const limit = triggered ? order.extra?.conditionalOrderPrice : undefined;
      // an amend may have moved or removed its stop: the farther of what the row and its reservation show, and
      // of every known bracket the reservation holds (a row may show one amend's while another may still apply)
      const reserved = book.bracketStopOf?.(order);
      const rowStop = validOrUndefined(order.stopLoss);
      const named = fartherOf(side, rowStop, validOrUndefined(reserved));
      // a stop row of its own says it too, as Bybit's folded one does; a venue may show a move there first
      const shown = fartherOf(side, named, listedStopOf(side, order, entryStops, options.stopOverride));
      const nativeSize = book.nativeRemaining(order);
      // its own stop closes only its own size: the rest has none
      const partly = isPartlyStopped(listedSizeOf(book, order, entryStops, options.stopOverride), nativeSize);
      const knownStops = [
        ...(rowStop === undefined ? [] : [rowStop]),
        ...(book.knownStopsOf?.(order) ?? []),
        ...(shown === undefined || (shown === named && !partly) ? [] : [shown]),
      ].filter((known) => validPrice(known));
      const stop =
        reserved === null || partly
          ? null
          : shown === undefined
            ? undefined
            : knownStops.reduce((far, known) => fartherOf(side, known, far) as number, shown);
      const worstFill = book.worstFillOf?.(order);
      const entryBracketsAt = bracketsAt(order);
      const readAt = unreadAt(order);
      restingEntries.push({
        price: validPrice(limit) ? limit : order.price,
        marketFilled: order.type !== OrderType.Limit && !validPrice(limit),
        ...(triggered ? { trigger: order.price } : {}),
        nativeSize,
        ...(entryBracketsAt !== undefined
          ? { stop: entryBracketsAt, knownStops: [entryBracketsAt] }
          : readAt !== undefined
            ? { stop: readAt, knownStops: [...knownStops, readAt] }
            : {
                ...(stop === null || validPrice(stop) ? { stop } : {}),
                ...(knownStops.length > 0 ? { knownStops } : {}),
                ...(book.bracketUnreadOf?.(order) ? { bracketUnread: true as const } : {}),
              }),
        ...(worstFill ? { worstFill } : {}),
        named: { orderId: order.id, side: order.side, price: order.price, nativeSize },
        source: order,
      });
      continue;
    }
    if (order.type === OrderType.Limit || order.type === OrderType.Market) continue;
    // A trailing stop is full only by the same evidence as any stop: a sized one (Binance COIN-M
    // reports them with `close: false`) protects only its native size. The chart's walk still ends at it.
    const override = options.stopOverride?.orderId === order.id ? options.stopOverride : undefined;
    // it closes only what its entry fills, so it is that entry's, not the position's (TEAL-1404)
    const isEntryLeg = isWaitingEntryLeg(order, book.orders);
    if (isEntryLeg && override === undefined) continue;
    const overriddenSize = override?.nativeSize;
    const full = overriddenSize === undefined ? order.close === true || order.amount === 0 : overriddenSize === 'whole';
    if (!(order.reduceOnly || full) || !WORKING_STOP.has(order.status)) continue;
    // The observed flat cancelled these stops before any candidate or reserved market fill.
    if (flat && order.extra?.stopScope === 'position') continue;
    const overridden = override !== undefined;
    const ownTrigger = override ? override.price : order.price;
    // an unreadable stop is unknown, never dropped: dropping it can hand the side to a planned stop
    if (!validPrice(ownTrigger)) {
      unknown ??= 'noPrice';
      continue;
    }
    if (isEntryLeg) {
      if (override && pricesEntryStop(book, entrySide, entryStops, order, override)) overrideStopPriced = true;
      continue;
    }
    // At or past the market a stop fires at once: before anything on the walk, at the market (TEAL-495). Dropping it
    // misses the flat it leaves, where brackets go with the position and later entries fill with nothing to close them.
    // Only a stop by type fires on an adverse move: past the market any other trigger exit may be a take profit.
    const firesNow = !onLossSide(ownTrigger);
    if (firesNow && !LOSS_SIDE_STOP.has(order.type)) continue;
    const trigger = firesNow ? reference : ownTrigger;
    // a stop-limit (Bybit's protective StopLoss included) exits at its limit where that is worse than a
    // market exit at the trigger, buffer included; a limit within the buffer exits no better than that
    const limit = order.extra?.conditionalOrderPrice;
    // A limit on the wrong side of its trigger (a long's sell above it), or of the market for a stop that fires at
    // once, rests past the market once it fires and never fills as protection. It protects nothing: walked without it,
    // what it would close is unstopped (TEAL-485). An edit leaving it there is not priced, so moving it farther or
    // smaller refuses.
    if (validPrice(limit) && (isLong ? limit > trigger : limit < trigger)) {
      if (overridden) overrideStopProtectsNothing = true;
      continue;
    }
    const bufferedExit = exitFill(trigger, true);
    // fired at once, a limit short of the market is marketable: it fills there, as a market stop does
    const limitExit = !firesNow && validPrice(limit) && (isLong ? limit < bufferedExit : limit > bufferedExit);
    const size = full ? 0 : typeof overriddenSize === 'number' ? overriddenSize : book.nativeRemaining(order);
    // a sized stop with nothing left to close protects nothing; an edit to nothing was still priced
    if (!full && size === 0) {
      if (typeof overriddenSize === 'number') overrideStopPriced = true;
      continue;
    }
    if (!full && !validSize(size)) {
      unknown ??= 'unknownSize';
      continue;
    }
    if (overridden) overrideStopPriced = true;
    hasVenueStop = true;
    // only one that closes size: a stop dropped above fires and leaves the position as it was
    if (firesNow) firesAtOnce = true;
    walkItems.push({
      role: 'stop',
      ...(order.extra?.stopScope === 'position' ? { position: true as const } : {}),
      orderId: order.id,
      exitPrice: limitExit ? limit : trigger,
      marketExit: !limitExit,
      // never TrailingStopLoss: the shared walk would treat it as full whatever its size
      type: OrderType.StopLoss,
      price: trigger,
      amount: size,
      filled: 0,
      remaining: size,
      reduceOnly: true,
    });
  }
  if (!options.withoutWorkingEntries) {
    for (const entry of book.extraEntries ?? []) {
      if (entry.side !== entrySide || entry.closeOnly || excluded?.has(entry)) continue;
      const named = {
        side: entry.side,
        price: entry.trigger ?? entry.price,
        nativeSize: entry.nativeSize,
        ...(entry.filled ? { filled: true as const } : {}),
      };
      const entryBracketsAt = bracketsAt(entry);
      const { bracketUnread: _unread, ...known } = entry;
      const readAt = unreadAt(entry);
      restingEntries.push({
        ...(entryBracketsAt !== undefined
          ? { ...known, stop: entryBracketsAt, knownStops: [entryBracketsAt] }
          : readAt !== undefined
            ? { ...known, stop: readAt, knownStops: [...(known.knownStops ?? []), readAt] }
            : entry),
        named: entry.id === undefined ? named : { orderId: entry.id, ...named },
        source: entry,
      });
    }
  }

  // a stop an amend may have removed (`stop: null`) is not one of its own, whatever it showed before
  const ownsStop = (leg: (typeof restingEntries)[number]) =>
    leg.stop !== null && (validPrice(leg.stop) || (leg.knownStops ?? []).some((stop) => validPrice(stop)));
  if (options.unbracketedOnly) {
    for (let i = restingEntries.length - 1; i >= 0; i--) if (ownsStop(restingEntries[i])) restingEntries.splice(i, 1);
  }
  let attachedStop = validOrUndefined(options.attachedStop);
  const partOf = (leg: EnforcedRiskLeg, orderId?: string): FillingPart => {
    const at = leg.trigger ?? (leg.marketFilled ? undefined : leg.price);
    return { size: leg.nativeSize, ...(at === undefined ? {} : { at }), ...(orderId === undefined ? {} : { orderId }) };
  };
  const small = smallStops(book, side, position.nativeSize, [
    ...restingEntries.map((leg) => partOf(leg, leg.named.orderId)),
    ...(options.candidateLegs ?? []).map((leg) => partOf(leg)),
  ]);
  if (small) {
    const dropped = small.dropped(walkItems);
    for (let i = walkItems.length - 1; i >= 0; i--) {
      const item = walkItems[i];
      if (!dropped.has(item)) continue;
      walkItems.splice(i, 1);
      if (item.role === 'stop' && options.stopOverride && item.orderId === options.stopOverride.orderId) {
        overrideStopPriced = false;
        overrideStopProtectsNothing = true;
      }
    }
    hasVenueStop = walkItems.length > 0;
    firesAtOnce = walkItems.some((item) => item.price === reference);
    restingEntries.forEach((leg, i) => {
      if (!validPrice(leg.stop) || !small.dropsBracket(i, leg.stop)) return;
      const { knownStops: _known, bracketUnread: _unread, ...rest } = leg;
      restingEntries[i] = { ...rest, stop: null };
    });
    const own = attachedStop;
    if (
      own !== undefined &&
      (options.candidateLegs ?? []).some((_, i) => small.dropsBracket(restingEntries.length + i, own))
    )
      attachedStop = undefined;
  }
  const mixedBrackets =
    !options.unbracketedOnly &&
    restingEntries.some((leg) => leg.nativeSize !== 0 && !ownsStop(leg)) &&
    (restingEntries.some(ownsStop) ||
      attachedStop !== undefined ||
      (options.carryBracket === true && (options.candidateLegs ?? []).length > 0));

  const planned = isLong ? book.plannedStops?.long : book.plannedStops?.short;
  const plannedStop = validPrice(planned) && onLossSide(planned) ? planned : undefined;
  const ownBracket = attachedStop;
  const attachedExit = ownBracket !== undefined ? exitFill(ownBracket, true) : undefined;
  // an entry whose bracket cannot be read (no row `stopLoss`, reservation or amend names one) may carry any bracket
  // no farther than the host's record, or none; without the record it has no floor: fail closed, flat or open
  const isBracketUnknown = (leg: (typeof restingEntries)[number]) =>
    leg.nativeSize !== 0 && (leg.bracketUnread === true || (leg.stop !== null && !validPrice(leg.stop)));
  const bracketUnknown = restingEntries.filter(isBracketUnknown);
  let unknownBracketEntries: EnforcedRiskUnknownBracketEntry[] | undefined;
  const refuseUnknownBracket = () => {
    if (unknown !== undefined) return;
    unknown = 'unknownBracket';
    unknownBracketEntries = bracketUnknown.map((leg) => leg.named);
  };
  const unknownOutput = () => ({
    ...(unknown ? { unknown } : {}),
    ...(unknown === 'unknownBracket' && unknownBracketEntries ? { unknownBracketEntries } : {}),
  });
  if (
    !hasVenueStop &&
    flat &&
    (plannedStop !== undefined ||
      ownBracket !== undefined ||
      restingEntries.some((leg) => leg.stop === null || validPrice(leg.stop)))
  ) {
    // Flat, known brackets stay attached to their entries; a plan does not prove an unread entry was sent with one.
    // Moving the planned stop moves none of them. A venue may apply an attached stop to the whole position, so
    // the bracket of whichever entry fills last can govern every lot: each entry, the candidate's legs included,
    // prices at the farthest bracket among the side's entries and today's planned stop, and while any entry's
    // bracket is unknown no nearer than the host's record. With no planned stop an order riding none has no stop.
    const counts = (leg: WalkedLeg) => leg.nativeSize !== 0;
    if (bracketUnknown.length > 0 && !validPrice(recorded)) refuseUnknownBracket();
    // an amend's bracket counts even while the entry's own reads unknown or null: the venue may hold it (review B B1)
    const shared = [
      plannedStop,
      ownBracket,
      ...restingEntries.map((leg) => (counts(leg) && validPrice(leg.stop) ? leg.stop : undefined)),
      ...restingEntries.flatMap((leg) =>
        counts(leg) ? (leg.knownStops ?? []).filter((stop) => validPrice(stop)) : [],
      ),
      bracketUnknown.length > 0 && validPrice(recorded) ? recorded : undefined,
    ].reduce<number | undefined>((far, stop) => fartherOf(side, stop, far), undefined);
    const priced: { size: number; loss: number }[] = [];
    let beyondEntries = 0;
    let candidateBeyond = false;
    let candidateUnstopped = false;
    const beyondCauses: BeyondCause[] = [];
    const unreadBeyondCauses: BeyondCause[] = [];
    /**
     * At the shared bracket; an entry that fills only once price is past `ownStop` has nothing to close it. True when
     * it is beyond.
     */
    const priceAt = (leg: WalkedLeg, candidate: boolean, ownStop: number): boolean => {
      if (!counts(leg) || shared === undefined) return false;
      const placed = placeEntry(leg);
      if ('unknown' in placed) {
        unknown ??= placed.unknown;
        return false;
      }
      const { walkAt, fillPrice } = placed;
      if (walkAt !== undefined && (isLong ? walkAt < ownStop : walkAt > ownStop)) {
        if (candidate) candidateBeyond = true;
        else beyondEntries++;
        return true;
      }
      // a stop already through the fill fires at once and exits where the market stood then, less the buffer
      const marketAt = walkAt ?? (validPrice(leg.price) ? leg.price : reference);
      const atFill = exitFill(isLong ? Math.min(marketAt, fillPrice) : Math.max(marketAt, fillPrice), true);
      const exit = isLong ? Math.min(exitFill(shared, true), atFill) : Math.max(exitFill(shared, true), atFill);
      const size = leg.nativeSize;
      priced.push({ size, loss: loss(size, fillPrice, exit) + fee(size, fillPrice) + fee(size, exit) });
      return false;
    };
    for (const leg of restingEntries) {
      let stranded = false;
      // A plan or price record never proves an unread resting entry has a stop (TEAL-540): the opening
      // may close with its per-order stop first. Known amend alternatives may still be unapplied.
      // Heard fills retain the documented Clear override; they are not future resting fills.
      if (leg.stop === null || (!leg.filled && !validPrice(leg.stop))) {
        const placed = counts(leg) ? placeEntry(leg) : undefined;
        if (placed && 'unknown' in placed) unknown ??= placed.unknown;
        stranded = counts(leg);
        if (stranded) {
          beyondEntries++;
          if (!leg.filled && isBracketUnknown(leg)) unreadBeyondCauses.push(leg);
        }
      } else if (validPrice(leg.stop)) stranded = priceAt(leg, false, fartherOf(side, leg.stop, plannedStop) as number);
      else if (shared !== undefined) stranded = priceAt(leg, false, shared);
      if (stranded) beyondCauses.push(leg);
    }
    for (const leg of options.candidateLegs ?? []) {
      if (ownBracket !== undefined) priceAt(leg, true, fartherOf(side, ownBracket, plannedStop) as number);
      else if (plannedStop !== undefined) priceAt(leg, true, plannedStop);
      else if (counts(leg)) candidateUnstopped = true;
    }
    const plannedSlices =
      priced.length > 0 && shared !== undefined
        ? [
            {
              price: shared,
              closedSize: priced.reduce((total, item) => total + item.size, 0),
              loss: priced.reduce((total, item) => total + item.loss, 0),
            },
          ]
        : [];
    const unbounded = beyondEntries > 0 || candidateBeyond || candidateUnstopped;
    const cancellable = unreadBeyondCauses.length > 0 ? cancellableEntries(book, side) : [];
    return {
      side,
      // with no planned stop an order must bring its own, as from flat with no stop (`noStop`)
      stopState: plannedStop !== undefined ? 'planned' : 'none',
      committedLoss: unbounded ? Infinity : priced.reduce((total, item) => total + item.loss, 0),
      maxLoss: resolveMaxLoss(
        book,
        side,
        policy.maxLoss,
        plannedSlices.length > 0 && shared !== undefined
          ? exitFill(shared, true)
          : (attachedExit ?? (plannedStop !== undefined ? exitFill(plannedStop, true) : reference)),
      ),
      slices: plannedSlices,
      entriesBeyondLastStop: beyondEntries,
      candidateBeyondLastStop: candidateBeyond,
      overrideStopPriced,
      ...(overrideStopProtectsNothing ? { overrideStopProtectsNothing: true as const } : {}),
      ...unknownOutput(),
      ...(beyondCauses.length > 0 ? { beyondCauses } : {}),
      ...(unreadBeyondCauses.length > 0 &&
      unreadBeyondCauses.length === beyondCauses.length &&
      unreadBeyondCauses.every(
        (cause) => mayRest(book, cause) && cancellable.some((entry) => sameEntry(entry, cause.named)),
      ) &&
      !candidateBeyond &&
      !candidateUnstopped
        ? { beyondUnknownEntries: unreadBeyondCauses.map((leg) => leg.named) }
        : {}),
      ...(restingEntries.length > 0 ? { resting: restingEntries } : {}),
      beyondByView: { flat: beyondCauses },
      ...(mixedBrackets ? { mixedBrackets } : {}),
      venueFloor: -Infinity,
    };
  }

  // Open beside a venue stop, a resting part riding it is sent with the farthest stop it is priced at: the venue's
  // farthest and every bracket in play, an unread one at the record. A take profit or close can flatten the
  // position first, and the venue then drops the position's stops, so a resting entry needs a stop of its own.
  const ridingBracket = hasVenueStop
    ? [
        ...walkItems.flatMap((item) => (item.role === 'stop' ? [item.price] : [])),
        ...restingEntries
          .filter((leg) => leg.nativeSize !== 0)
          .flatMap((leg) => [
            ...(validPrice(leg.stop) ? [leg.stop] : []),
            ...(leg.knownStops ?? []).filter((stop) => validPrice(stop)),
            ...(isBracketUnknown(leg) && validPrice(recorded) ? [recorded] : []),
          ]),
      ].reduce<number | undefined>((far, stop) => fartherOf(side, stop, far), undefined)
    : undefined;
  const carriedBracket = options.carryBracket && ownBracket === undefined ? ridingBracket : undefined;

  // Open, the candidate either brings its own stop, priced alone on its own size, or rides the book's stops.
  let attachedLoss = 0;
  const ridingLegs: EnforcedRiskLeg[] = [];
  /** A leg of this order that fills at once with its own stop: priced apart, but held at the start. */
  let attachedAtOnce = false;
  for (const leg of options.candidateLegs ?? []) {
    if (attachedExit === undefined) {
      ridingLegs.push(leg);
      continue;
    }
    const own = placeOwnTerms(leg);
    if (leg.nativeSize > 0 && !('unknown' in own) && own.walkAt === undefined) attachedAtOnce = true;
    const price = entryFill(leg.price, leg.marketFilled);
    // a stop already through the fill fires at once and exits at the fill, less the buffer
    const atFill = exitFill(leg.price, true);
    const exit = isLong ? Math.min(attachedExit, atFill) : Math.max(attachedExit, atFill);
    attachedLoss += loss(leg.nativeSize, price, exit) + fee(leg.nativeSize, price) + fee(leg.nativeSize, exit);
  }

  // One-way mode: a resting or reserved entry earns no closing credit against the other side. That
  // position can close first (its own stop, a reduce-only close) and leave the entry opening ungated.
  for (const leg of restingEntries) addEntry(leg, false, validOrUndefined(leg.stop), leg);
  for (const leg of ridingLegs) addEntry(leg, true, carriedBracket);
  // What fills at once beside a stop that fires at once may fill before it, closed with the position, or after it, with
  // that stop gone (a new order is sent after it). The walk prices only the first: fail closed (TEAL-495).
  if (
    firesAtOnce &&
    (lots.length > position.lots.length || attachedAtOnce || variants.some(({ places }) => places.includes(undefined)))
  ) {
    unknown ??= 'pastMarket';
  }
  const stopState: EnforcedRiskStopState = hasVenueStop ? 'fully' : 'none';

  // Ties: a stop fires on a touch, before an entry at its price can fill (TEAL-485), but an entry's own bracket at its
  // price exists only once that entry has filled; stops at one trigger fire worst exit first. Venues promise no order at
  // one trigger, though: the print may fill an entry there between two stops (review A B2, review B B1, round 4). Every
  // order of the events at each tied price is walked too and the worst loss kept, while stop first decides what is
  // stranded.
  type WalkOrder = (a: WalkItem, b: WalkItem) => number;
  const exitOf = (item: WalkStop) => exitFill(item.exitPrice, item.marketExit);
  const worstExitFirst = (a: WalkStop, b: WalkStop) => (isLong ? exitOf(a) - exitOf(b) : exitOf(b) - exitOf(a));
  const ordering =
    (entryFirstAt: (price: number) => boolean): WalkOrder =>
    (a, b) => {
      if (a.price !== b.price) return isLong ? b.price - a.price : a.price - b.price;
      const entryFirst = entryFirstAt(a.price);
      const rank = (item: WalkItem) =>
        item.role === 'entry' ? (entryFirst ? 0 : 1) : item.atOwnFill ? 2 : entryFirst ? 1 : 0;
      const byRank = rank(a) - rank(b);
      if (byRank !== 0 || a.role !== 'stop' || b.role !== 'stop') return byRank;
      return worstExitFirst(a, b);
    };
  const walkOrder = ordering(() => false);
  walkItems.sort(walkOrder);
  // A flat cancels position-scoped stops, and any resting entry may be cancelled or fill in part: the trade may go flat
  // at the first stop that closes what is surely held. Past it those stops close nothing an entry filling there opens
  // (TEAL-575: cancelling a buy at 82 lets a stop for 1.5 flatten 1 and strand a buy at 65 below two Partial stops).
  const sureWalk = walkToFlat<WalkItem>(
    { size: position.nativeSize + heardSize, entryPrice: reference },
    walkItems.filter((item) => item.role === 'stop'),
    (item) => item.remaining,
  ).at(-1);
  const sureFlat = sureWalk && sureWalk.sizeAfter <= EPSILON ? sureWalk.order : undefined;
  // a stop fires on a touch, so an entry at its price fills after it
  const fillsAtOrPast = (price: number) => sureFlat !== undefined && !reachedAfter(sureFlat.price, price);
  const entryPastFlat =
    walkItems.some((item) => item.role === 'entry' && fillsAtOrPast(item.price)) ||
    variants.some(({ places }) => places.some((place) => place !== undefined && fillsAtOrPast(place)));
  const perOrderItems =
    sureFlat === undefined || !entryPastFlat
      ? walkItems
      : walkItems.filter((item) => item.role !== 'stop' || !item.position || walkOrder(sureFlat, item) >= 0);
  const flatDroppedStops = perOrderItems.length < walkItems.length;
  /** A stop of `size` at `price`, or at `from` where that is past it (a bracket through its fill fires there). */
  const bracketStop = (price: number, size: number, from: number, atOwnFill = false): WalkStop => {
    const at = fartherOf(side, price, from) as number;
    return {
      role: 'stop',
      exitPrice: at,
      marketExit: true,
      type: OrderType.StopLoss,
      price: at,
      amount: size,
      filled: 0,
      remaining: size,
      reduceOnly: true,
      ...(atOwnFill && at === from ? { atOwnFill: true as const } : {}),
    };
  };
  /** Each entry's own bracket as a stop of its size, never before its fill (one through the fill fires there). */
  const ownBracketsOf = (items: readonly WalkItem[]) =>
    new Map(
      items.flatMap((item): [WalkItem, WalkStop][] =>
        item.role === 'entry' && item.bracket !== undefined
          ? [[item, bracketStop(item.bracket, item.remaining, item.price, true)]]
          : [],
      ),
    );
  const floorStart = floor.lots.reduce((total, lot) => total + lot.size, 0);
  type FlatWalk = LossWalkStep<WalkItem>[];
  /** Walks by the orders they took from the start (`walkOnce`): one that ended before its list did, or took it all. */
  type WalkedPrefix = { readonly next: Map<WalkItem, WalkedPrefix>; ended?: FlatWalk; whole?: FlatWalk };
  const walkedPrefixes = new Map<number, WalkedPrefix>();
  /**
   * `walkToFlat` from `size`, once per prefix: a walk that ends before its list does depends only on the orders it took,
   * so every list starting with them walks the same (the tie walks differ only past most of their walks' ends).
   */
  const walkOnce = (size: number, list: readonly WalkItem[]): FlatWalk => {
    if (Object.is(size, -0))
      return walkToFlat<WalkItem>({ size, entryPrice: reference }, list, (item) => item.remaining);
    let root = walkedPrefixes.get(size);
    if (root === undefined) walkedPrefixes.set(size, (root = { next: new Map() }));
    for (let node: WalkedPrefix | undefined = root, i = 0; node !== undefined; node = node.next.get(list[i++])) {
      if (node.ended) return node.ended;
      if (i === list.length) {
        if (node.whole) return node.whole;
        break;
      }
    }
    const walked = walkToFlat<WalkItem>({ size, entryPrice: reference }, list, (item) => item.remaining);
    // a walk takes its list's orders in turn, one step each
    let node = root;
    for (let i = 0; i < walked.length; i++) {
      let next = node.next.get(list[i]);
      if (next === undefined) node.next.set(list[i], (next = { next: new Map() }));
      node = next;
    }
    if (walked.length < list.length) node.ended = walked;
    else node.whole = walked;
    return walked;
  };
  const phaseIds = new Map<FlatWalk, number>();
  const walksByPhases = new Map<string, ReturnType<typeof walkPhasesOnce>>();
  /**
   * The chart's walk ends once the stops flatten the trade. Price walks on, so a later entry opens a new position: only
   * the stops still beyond it cover that, and with none its loss is unbounded. `brackets`: each entry's own bracket,
   * which joins once the trade has first gone flat; none where `sorted` holds them already (the venue floor's world).
   * The same phases make the same walk, so it is one object: what is read off a walk is read once (the tie walks).
   */
  const walkPhases = (
    sorted: readonly WalkItem[],
    start: number,
    order: WalkOrder,
    brackets?: ReadonlyMap<WalkItem, WalkStop>,
  ) => {
    const walk = walkPhasesOnce(sorted, start, order, brackets);
    const key = [
      start,
      ...walk.phases.map((phase) => {
        let id = phaseIds.get(phase);
        if (id === undefined) phaseIds.set(phase, (id = phaseIds.size));
        return id;
      }),
    ].join();
    const known = walksByPhases.get(key);
    if (known) return known;
    walksByPhases.set(key, walk);
    return walk;
  };
  /** `walkPhases` without the sharing. */
  const walkPhasesOnce = (
    sorted: readonly WalkItem[],
    start: number,
    order: WalkOrder,
    brackets?: ReadonlyMap<WalkItem, WalkStop>,
  ) => {
    const live = start <= EPSILON ? sorted.filter((item) => item.role !== 'stop' || !item.position) : sorted;
    const firstPhase = walkOnce(start, live);
    const phases = [firstPhase];
    const steps = [...firstPhase];
    let laterPhase: typeof firstPhase = [];
    let pending = live;
    let bracketed = brackets === undefined;
    for (let phase = firstPhase; phase.length > 0 && phase[phase.length - 1].sizeAfter <= EPSILON;) {
      pending = pending.slice(pending.indexOf(phase[phase.length - 1].order) + 1);
      pending = pending.filter((item) => item.role !== 'stop' || !item.position);
      // flat, a stop closes nothing until the next entry fills
      const nextEntry = pending.findIndex((item) => item.role === 'entry');
      if (nextEntry < 0) break;
      pending = pending.slice(nextEntry);
      // an entry filling once the trade is flat opens a new one, which its own bracket closes (review B F1)
      if (!bracketed) {
        pending = mergeSorted(
          pending,
          pending.flatMap((item) => brackets?.get(item) ?? []),
          order,
        );
        bracketed = true;
      }
      phase = walkOnce(0, pending);
      phases.push(phase);
      steps.push(...phase);
      laterPhase = phase;
    }
    const last = steps[steps.length - 1];
    return { firstPhase, steps, laterPhase, remaining: last ? last.sizeAfter : start, phases };
  };
  /**
   * What the walked steps lose, lot by lot from the position's (and at-once entries') lots. `bounding` (the bound past
   * `MAX_TERM_WORLDS`): each stop's size exits no better than the market at its trigger, nor than the reference.
   */
  const priceSteps = (
    walked: readonly LossWalkStep<WalkItem>[],
    startLots: readonly Lot[],
    startLoss: number,
    bounding = false,
  ) => {
    const held = startLots.map((lot) => ({ ...lot }));
    let total = startLoss;
    const slices: EnforcedRiskStopSlice[] = [];
    let lastStopExit: number | undefined;
    for (const step of walked) {
      const item = step.order;
      if (item.role === 'entry') {
        const added = step.sizeAfter - step.sizeBefore;
        held.push({ size: added, price: item.fillPrice });
        total += fee(added, item.fillPrice);
        continue;
      }
      const own = exitFill(item.exitPrice, item.marketExit);
      const exit = bounding ? worseExit(worseExit(own, exitFill(item.price, true)), reference) : own;
      lastStopExit = own;
      let toClose = step.realized;
      let sliceLoss = fee(toClose, exit);
      while (toClose > EPSILON && held.length > 0) {
        const lot = held[0];
        const take = Math.min(lot.size, toClose);
        sliceLoss += loss(take, lot.price, exit);
        lot.size -= take;
        toClose -= take;
        if (lot.size <= EPSILON) held.shift();
      }
      total += sliceLoss;
      slices.push({ orderId: item.orderId, price: item.price, closedSize: step.realized, loss: sliceLoss });
    }
    return { total, slices, lastStopExit };
  };
  /**
   * The per-order walk of one world: the venue's stops, the entries every world shares, and `entries` and `worldLots`,
   * where this world places the entries with more than one place.
   */
  const walkWorld = (
    entries: readonly WalkEntry[],
    worldLots: readonly Lot[],
    worldCommitted: number,
    bounding = false,
  ) => {
    const items = [...perOrderItems, ...entries].sort(walkOrder);
    const ownBrackets = ownBracketsOf(items);
    const startSize = worldLots.reduce((total, lot) => total + lot.size, 0);
    const phases = (order: WalkOrder, sorted: readonly WalkItem[] = [...items].sort(order)) =>
      walkPhases(sorted, startSize, order, ownBrackets);
    const { firstPhase, steps, laterPhase, remaining } = phases(walkOrder);
    const { slices, lastStopExit, total: stopFirstLoss } = priceSteps(steps, worldLots, worldCommitted, bounding);
    // the prices where an entry ties with a stop or another entry's bracket, and the orders of the events at each; past
    // `MAX_TIE_PRICES` such prices or `MAX_TIE_ORDERS` orders in all they are not walked, and the trade reads as
    // unbounded (fail closed)
    const tieStops = [...items, ...ownBrackets.values()].filter((item): item is WalkStop => item.role === 'stop');
    const tieOrders: WalkItem[][][] = [];
    const tiePrices: number[] = [];
    let tiesListed = true;
    // the most orders walked in all: each is a whole walk (round 6)
    const maxOrders = Math.min(MAX_TIE_ORDERS, Math.floor(MAX_TIE_WORK / Math.max(1, items.length)));
    let tieCount = 1;
    for (const price of new Set(items.flatMap((item) => (item.role === 'entry' ? [item.price] : [])))) {
      const stops = tieStops.filter((stop) => stop.price === price);
      if (stops.length === 0) continue;
      const orders = ordersAtTie(
        items.filter((item) => item.role === 'entry' && item.price === price),
        stops.sort(worstExitFirst),
        ownBrackets,
        exitOf,
        Math.floor(maxOrders / tieCount),
      );
      if (orders === undefined || (orders.length > 1 && tieOrders.length >= MAX_TIE_PRICES)) {
        tiesListed = false;
        break;
      }
      if (orders.length > 1) {
        tieOrders.push(orders);
        tiePrices.push(price);
        tieCount *= orders.length;
      }
    }
    // a tie walk's order is the walk order with each tied price's events in its order there: every event at a listed
    // price is ranked, so that sort moves nothing else and is built in place of sorting
    const tieBlocks = tiePrices.map((price, k) => {
      const start = items.findIndex((item) => item.price === price);
      let end = start;
      while (end < items.length && items[end].price === price) end++;
      const block = new Set(items.slice(start, end));
      const orders = tieOrders[k].map((order) => order.filter((item) => block.has(item)));
      return { start, orders, ranked: orders[0].length === block.size };
    });
    const tieWalks =
      !tiesListed || tieCount > maxOrders
        ? undefined
        : Array.from({ length: tieOrders.length === 0 ? 0 : tieCount }, (_, index) => {
            const rank = new Map<WalkItem, number>();
            const sorted = [...items];
            for (let k = 0, rest = index; k < tieOrders.length; rest = Math.floor(rest / tieOrders[k].length), k++) {
              const chosen = rest % tieOrders[k].length;
              tieOrders[k][chosen].forEach((item, at) => rank.set(item, at));
              tieBlocks[k].orders[chosen].forEach((item, at) => (sorted[tieBlocks[k].start + at] = item));
            }
            const order: WalkOrder = (a, b) => {
              if (a.price === b.price) {
                const ra = rank.get(a);
                const rb = ra === undefined ? undefined : rank.get(b);
                if (ra !== undefined && rb !== undefined) return ra - rb;
              }
              return walkOrder(a, b);
            };
            return tieBlocks.every((block) => block.ranked) ? phases(order, sorted) : phases(order);
          });
    // an order at a tie the walk does not price, or one that leaves the trade open: unbounded, naming no entry
    const worldsUnpriced =
      remaining <= EPSILON && (tieWalks === undefined || tieWalks.some((walk) => walk.remaining > EPSILON));
    const walkedLoss =
      tieWalks === undefined || tieWalks.some((walk) => walk.remaining > EPSILON)
        ? Infinity
        : Math.max(
            stopFirstLoss,
            ...[...new Set(tieWalks)].map((walk) => priceSteps(walk.steps, worldLots, worldCommitted, bounding).total),
          );

    // The stop state is the trade's own: what its stops do before it first goes flat.
    const visited = new Set(firstPhase.map((step) => step.order));
    const first = firstPhase[firstPhase.length - 1];
    const firstRemaining = first ? first.sizeAfter : startSize;
    const fullStopBeyond = items.some((item) => item.role === 'stop' && item.remaining === 0 && !visited.has(item));
    let tradeStopState: EnforcedRiskStopState = stopState;
    if (stopState !== 'none') {
      if (first?.kind === 'fullStop' || (firstRemaining <= EPSILON && fullStopBeyond)) tradeStopState = 'fully';
      else if (firstRemaining <= EPSILON) tradeStopState = 'sizedLadder';
      else tradeStopState = 'partially';
    }
    // entries of a later phase that ends open fill past every stop that could close them
    const beyond =
      laterPhase.length > 0 && remaining > EPSILON
        ? laterPhase.flatMap((step) => (step.order.role === 'entry' ? [step.order] : []))
        : [];
    const unbounded = remaining > EPSILON || (stopState === 'none' && (startSize > 0 || items.length > 0));
    // the later phase ends open through an entry with no bracket of its own; a bracketed one closes what it opens
    const strandedRows = beyond.filter((item) => !item.candidate);
    const unbracketed = strandedRows.filter((item) => item.bracket === undefined);
    const causes = (unbracketed.length > 0 ? unbracketed : strandedRows).flatMap((item) =>
      item.resting ? [item.resting] : [],
    );
    // never flat, the trade ends open: every entry it fills opens into a position nothing closes
    const openRows =
      laterPhase.length === 0 && remaining > EPSILON
        ? steps.flatMap((step) => (step.order.role === 'entry' && !step.order.candidate ? [step.order] : []))
        : [];
    const openUnbracketed = openRows.filter((item) => item.bracket === undefined);
    return {
      ownBrackets,
      steps,
      tieWalks,
      slices,
      lastStopExit,
      worldsUnpriced,
      tradeStopState,
      loss: unbounded ? Infinity : walkedLoss + attachedLoss,
      beyondCount: strandedRows.length,
      candidateBeyond: beyond.some((item) => item.candidate),
      causes,
      view:
        openRows.length > 0
          ? (openUnbracketed.length > 0 ? openUnbracketed : openRows).flatMap((item) =>
              item.resting ? [item.resting] : [],
            )
          : causes,
    };
  };
  type Masses = readonly (readonly number[])[];
  /** Each entry with more than one place, and how much of it each place holds: a walk entry, held, or nothing. */
  type World = ReturnType<typeof walkWorld> & {
    readonly portions: readonly (readonly (WalkEntry | 'held' | undefined)[])[];
  };
  /**
   * `bounding` prices the bound past `MAX_TERM_WORLDS`: a lot held from the start pays no better than the market, one
   * filled on the walk no better than its place, and every stop exits no better than the market at its trigger
   * (`priceSteps`). Then no size it holds beyond a world's exits better than that size entered, nor than an earlier
   * bracket of that world closed it.
   */
  const worldOf = (masses: Masses, bounding = false): World => {
    const entries: WalkEntry[] = [];
    const worldLots = [...lots];
    let worldCommitted = committed;
    const portions = variants.map((variant, k) =>
      variant.places.map((at, p) => {
        const size = masses[k][p];
        if (!(size > 0)) return undefined;
        if (at === undefined) {
          const price = bounding ? worseEntry(variant.fillPrice, reference) : variant.fillPrice;
          worldLots.push({ size, price });
          worldCommitted += fee(size, price);
          return 'held' as const;
        }
        const item: WalkEntry = {
          ...walkEntry(
            { ...variant.leg, nativeSize: size },
            variant.candidate,
            { price: at, fillPrice: bounding ? worseEntry(variant.fillPrice, at) : variant.fillPrice },
            variant.bracket,
          ),
          ...(variant.resting ? { resting: variant.resting } : {}),
        };
        entries.push(item);
        return item;
      }),
    );
    return { ...walkWorld(entries, worldLots, worldCommitted, bounding), portions };
  };
  /**
   * Where moving `x` of an entry's size between two of its places (`a` holding x, `b` the rest) changes the walk's shape:
   * the split at which some sized stop is left exactly flat, read off each walk's steps, whose sizes are linear in the
   * split until that stop. Between two such splits the loss is linear in the split.
   */
  const splitsOf = (world: World, k: number, a: number, b: number, x: number): number[] => {
    const [atA, atB] = [world.portions[k][a], world.portions[k][b]];
    const bracketA = atA && atA !== 'held' ? world.ownBrackets.get(atA) : undefined;
    const bracketB = atB && atB !== 'held' ? world.ownBrackets.get(atB) : undefined;
    const splits: number[] = [];
    for (const walked of [world.steps, ...(world.tieWalks ?? []).map((walk) => walk.steps)]) {
      // how the size moves with x: held from the start at `a`, or once its entry fills
      let rate = (atA === 'held' ? 1 : 0) - (atB === 'held' ? 1 : 0);
      for (const step of walked) {
        const item = step.order;
        if (item.role === 'entry') {
          rate += item === atA ? 1 : item === atB ? -1 : 0;
          continue;
        }
        if (item.remaining === 0) {
          rate = 0;
          continue;
        }
        // a portion's own bracket closes that portion's size
        const after = rate - (item === bracketA ? 1 : item === bracketB ? -1 : 0);
        if (after !== 0) splits.push(x - (step.sizeBefore - item.remaining) / after);
        rate = step.sizeAfter <= EPSILON ? 0 : after;
      }
    }
    return splits;
  };
  /**
   * Every world the count walks (TEAL-504): each entry with more than one place at each of them, and at every split of
   * its size between two of them where the walk's shape changes (`splitsOf`), found from a split just either side of
   * each. Between those the loss is linear in the split, so its worst is at one of them. The first world is the base:
   * each such entry wholly at its latest place. Past `MAX_TERM_WORLDS` worlds, or `MAX_TIE_WORK` walks over the orders
   * they hold, it adds one world holding each such entry in full at every place, priced so no lot books a gain
   * (`worldOf`'s `bounding`): every world's size is no more than its at each step, so that bounds every split unless
   * position-stop cancellation depends on that size; then the loss is unpriced. Unpriced lots never book a gain.
   */
  const searchWorlds = (): World[] => {
    const whole = (k: number, p: number) =>
      variants[k].places.map((_, q) => (q === p ? variants[k].leg.nativeSize : 0));
    const baseMasses: Masses = variants.map((_, k) => whole(k, 0));
    if (variants.length === 0) return [worldOf(baseMasses)];
    const evaluated = new Map<string, World>();
    // masses within float noise of one another are one world: a split read off another split's walk differs from it in
    // the last bits, and keyed exactly each such copy was walked anew until the budget ran out (review A B1)
    const keyOf = (masses: Masses) =>
      masses
        .map((row, k) => row.map((m) => Math.round(m / (variants[k].leg.nativeSize * MASS_GRAIN))).join(','))
        .join('|');
    let over = false;
    // the walks over the orders they hold, each world's about the first's; ties too many to price cost their listing
    let work = 0;
    let perWorld = 0;
    const evaluate = (masses: Masses): World | undefined => {
      const key = keyOf(masses);
      const known = evaluated.get(key);
      if (known || over) return known;
      if (evaluated.size >= MAX_TERM_WORLDS || work + perWorld > MAX_TIE_WORK) {
        over = true;
        return undefined;
      }
      const world = worldOf(masses);
      const walked = (walkItems.length + variants.length) * (1 + (world.tieWalks?.length ?? MAX_TIE_ORDERS));
      work += walked;
      perWorld ||= walked;
      evaluated.set(key, world);
      return world;
    };
    evaluate(baseMasses);
    const march = (masses: Masses, k: number, a: number, b: number, total: number): Masses[] => {
      const at = (x: number): Masses =>
        masses.map((row, i) => (i === k ? row.map((m, p) => (p === a ? x : p === b ? total - x : m)) : row));
      const delta = Math.min(total / 4, Math.max(total * 1e-6, 1e-8));
      const near = total * 1e-12;
      const seen: number[] = [];
      const ends: Masses[] = [];
      const queue = [
        { x: 0, end: true },
        { x: total, end: true },
      ];
      while (queue.length > 0 && !over) {
        const { x, end } = queue.pop() as { x: number; end: boolean };
        if (seen.some((s) => Math.abs(s - x) <= near)) continue;
        seen.push(x);
        const world = evaluate(at(x));
        if (!world) break;
        if (end) {
          ends.push(at(x));
          for (const beside of [x - delta, x + delta])
            if (beside > 0 && beside < total) queue.push({ x: beside, end: false });
          continue;
        }
        // just beside a split: the nearest splits on either side bound the piece this one lies in
        const splits = splitsOf(world, k, a, b, x).filter((s) => s > delta / 2 && s < total - delta / 2);
        const below = splits.filter((s) => s < x - near).reduce((nearest, s) => Math.max(nearest, s), -Infinity);
        const above = splits.filter((s) => s > x + near).reduce((nearest, s) => Math.min(nearest, s), Infinity);
        for (const split of [below, above]) if (Number.isFinite(split)) queue.push({ x: split, end: true });
      }
      return ends;
    };
    // every whole placement is a world of its own: past the budget, none is listed
    if (variants.reduce((count, variant) => count * variant.places.length, 1) > MAX_TERM_WORLDS) over = true;
    const frontier: Masses[] = over
      ? []
      : variants.reduce<Masses[]>(
          (worlds, variant, k) =>
            worlds.flatMap((masses) =>
              variant.places.map((_, p) => masses.map((row, i) => (i === k ? whole(k, p) : row))),
            ),
          [baseMasses],
        );
    const marched = new Set<string>();
    while (frontier.length > 0 && !over) {
      const masses = frontier.pop() as Masses;
      if (!evaluate(masses)) break;
      variants.forEach((variant, k) => {
        for (let a = 0; a < variant.places.length; a++) {
          for (let b = a + 1; b < variant.places.length; b++) {
            const total = masses[k][a] + masses[k][b];
            if (!(total > EPSILON)) continue;
            const merged = masses.map((row, i) =>
              i === k ? row.map((m, p) => (p === a ? total : p === b ? 0 : m)) : row,
            );
            const segment = `${k}:${a}:${b}:${keyOf(merged)}`;
            if (marched.has(segment)) continue;
            marched.add(segment);
            frontier.push(...march(masses, k, a, b, total));
          }
        }
      });
    }
    const walked = [...evaluated.values()];
    if (!over) return walked;
    // Extra size can prevent a flat and retain position stops that a smaller world cancels.
    // Without every world, neither a finite loss nor a stopped-part bound is established.
    if (walkItems.some((item) => item.role === 'stop' && item.position)) {
      return [...walked, { ...walked[0], loss: Infinity, worldsUnpriced: true }];
    }
    return [
      ...walked,
      worldOf(
        variants.map((variant) => variant.places.map(() => variant.leg.nativeSize)),
        true,
      ),
    ];
  };
  const worlds = searchWorlds();
  const [baseWorld] = worlds;
  const worstWorld = worlds.reduce((worst, world) => (world.loss > worst.loss ? world : worst));
  const { slices, tradeStopState } = baseWorld;
  const { lastStopExit } = worstWorld;
  const perOrderLoss = worstWorld.loss;
  const worldsUnpriced = worlds.some((world) => world.worldsUnpriced);
  const perOrderBeyond = Math.max(...worlds.map((world) => world.beyondCount));
  const perOrderCandidateBeyond = worlds.some((world) => world.candidateBeyond);
  const perOrderCauses = [...new Set(worlds.flatMap((world) => world.causes))];
  const perOrderView = [...new Set(worlds.flatMap((world) => world.view))];
  /** What every world holds from the start: the position and the entries with one place that fill at once. */
  const startSize = lots.reduce((total, lot) => total + lot.size, 0);
  /** Every walk of every world, which the whole-position walk's sized flatten starts again from. */
  const allSteps = worlds.flatMap((world) => [world.steps, ...(world.tieWalks ?? []).map((walk) => walk.steps)]);
  /**
   * A floor under the venue's worst case (rounds 5 and 6): the venue's stops, every entry at its own terms with its own
   * bracket (an at-once entry's one at or through the market fires at once), closing its own size from its fill on.
   * Where an entry may hold any of several brackets, the least over each choice; past `MAX_FLOOR_BRACKETS` choices none
   * is priced (-Infinity).
   */
  const floorLoss = () => {
    const choices = [...floor.entries.map(({ brackets }) => brackets), ...floor.atOnce.map(({ brackets }) => brackets)];
    const count = choices.reduce((total, brackets) => total * brackets.length, 1);
    if (count > MAX_FLOOR_BRACKETS) return -Infinity;
    let least = Infinity;
    for (let index = 0; index < count; index++) {
      let rest = index;
      const chosen = choices.map((brackets) => {
        const bracket = brackets[rest % brackets.length];
        rest = Math.floor(rest / brackets.length);
        return bracket;
      });
      const entries = floor.entries.map(({ entry }, i) =>
        chosen[i] === undefined ? entry : { ...entry, bracket: chosen[i] as number },
      );
      const items = [
        ...walkItems.filter((item) => item.role === 'stop'),
        ...entries,
        ...ownBracketsOf(entries).values(),
        ...floor.atOnce.flatMap(({ size }, i) => {
          const bracket = chosen[floor.entries.length + i];
          return bracket === undefined ? [] : [bracketStop(bracket, size, reference)];
        }),
      ].sort(walkOrder);
      const walked = walkPhases(items, floorStart, walkOrder);
      least = Math.min(
        least,
        walked.remaining > EPSILON ? Infinity : priceSteps(walked.steps, floor.lots, floor.committed).total,
      );
    }
    return least;
  };
  // a candidate's own stop is no part of the floor's world
  const venueFloor = (options.candidateLegs ?? []).length > 0 ? -Infinity : floorLoss();

  /**
   * Open, a venue may apply an attached stop to the whole position, replacing its stop (Bybit's default Full
   * mode): once an entry with a bracket fills, that bracket can govern every lot, as when flat. While any known
   * bracket is in play (this order's `attachedStop`, a working or reserved entry's, or one an amend may not yet
   * have removed) the whole position, its lots and every entry that fills included, prices at the farthest of the
   * position's stops and those brackets. Sized and laddered stops read fail-closed: a bracket may replace any of
   * them, so only the farthest bounds the trade. An entry with no bracket of its own (riding, unknown, or one that
   * may be gone) that fills after a bracket may have flattened the trade has nothing to close it: beyond. An entry
   * whose bracket cannot be read may carry the host's record, any nearer bracket (flattening the trade at its fill)
   * or none; with no record for the side it refuses every opening (`unknownBracket`), as when flat. Once a bracket
   * has replaced the full stops, the sized ones may flatten the trade too, from the start or again from any flat, and an
   * entry with no bracket of its own that fills after that is beyond as well.
   */
  const wholePosition = () => {
    if (!hasVenueStop) return undefined;
    if (bracketUnknown.length > 0 && !validPrice(recorded)) {
      refuseUnknownBracket();
      return undefined;
    }
    const counts = (leg: WalkedLeg) => leg.nativeSize !== 0;
    const items = [
      ...restingEntries.filter(counts).map((leg) => {
        const unreadable = isBracketUnknown(leg);
        return {
          leg,
          resting: leg as BeyondCause | undefined,
          named: leg.named as EnforcedRiskUnknownBracketEntry | undefined,
          candidate: false,
          unreadable,
          own: validOrUndefined(leg.stop),
          known: [
            ...(validPrice(leg.stop) ? [leg.stop] : []),
            ...(leg.knownStops ?? []),
            ...(unreadable ? [recorded as number] : []),
          ].filter((stop) => validPrice(stop)),
        };
      }),
      ...(options.candidateLegs ?? []).filter(counts).map((leg) => {
        // a resting rider is sent with the riding bracket attached: priced exactly as its reservation reads next
        const own = ownBracket ?? carriedBracket;
        return {
          leg,
          resting: undefined,
          named: undefined,
          candidate: true,
          unreadable: false,
          own,
          known: own === undefined ? [] : [own],
        };
      }),
    ];
    if (!items.some((item) => item.known.length > 0)) return undefined;
    const worse = (a: number, b: number) => (isLong ? Math.min(a, b) : Math.max(a, b));
    /** `a` is reached after `b` as price walks toward the stops. */
    const after = (a: number, b: number) => (isLong ? a < b : a > b);
    const venueStops = walkItems.filter((item): item is WalkStop => item.role === 'stop');
    const venueFar = venueStops.reduce<number | undefined>((far, stop) => fartherOf(side, stop.price, far), undefined);
    const brackets = items.flatMap((item) => item.known);
    const farthest = brackets.reduce<number | undefined>((far, stop) => fartherOf(side, stop, far), venueFar) as number;
    const worstExit = [
      ...venueStops.map((stop) => exitFill(stop.exitPrice, stop.marketExit)),
      ...brackets.map((stop) => exitFill(stop, true)),
    ].reduce(worse);
    const placed = items.flatMap((item) => {
      const at = placeEntry(item.leg);
      if ('unknown' in at) {
        unknown ??= at.unknown;
        return [];
      }
      return [{ ...item, ...at }];
    });
    // where each entry's nearest possible bracket may flatten the trade: once price reaches it, or at its fill when
    // the fill is already past it. `tieStrands`: an entry filling at that very price may fill after it (a stop fires on
    // a touch, TEAL-485)
    type Flatten = { item?: (typeof placed)[number]; point: number; tieStrands: boolean };
    // at every place it may fill (TEAL-504, review A F2: an amend that landed fills it at its own terms, earlier than
    // the older ones, and its bracket may flatten the trade there)
    const flattens: Flatten[] = placed.flatMap((item): Flatten[] => {
      if (item.known.length === 0) return [];
      const nearest = item.known.reduce((near, stop) => (after(near, stop) ? stop : near));
      return item.places.map((place) => {
        const fill = place ?? reference;
        // an unread bracket may sit just past the fill; venues refuse a stop at or through a limit entry's price, so an
        // entry filling at the same price fills first (review B F3: pricing that as beyond would lock same-price ladders)
        if (item.unreadable) return { item, point: fill, tieStrands: false };
        return { item, point: after(nearest, fill) ? nearest : fill, tieStrands: true };
      });
    });
    // A Full bracket can appear even when every venue stop is sized; surviving sized stops may flatten it and cancel it.
    // Walk from the surely held size and every flat, allowing optional at-once and unheard fills.
    if (venueStops.length > 0) {
      const hasFullStop = venueStops.some((stop) => stop.remaining === 0);
      const sureSize = position.nativeSize + heardSize;
      const heldAtStart =
        sureSize > EPSILON ||
        startSize > EPSILON ||
        attachedAtOnce ||
        placed.some((item) => item.places.length > 1 && item.places.includes(undefined));
      const sizedStops = walkItems.filter((item) => item.role === 'stop' && item.remaining > 0);
      const minimumFill = (item: (typeof placed)[number]) =>
        item.places.length > 1 || !validPrice(book.lotStep)
          ? item.leg.nativeSize * 1e-6
          : Math.min(item.leg.nativeSize, book.lotStep);
      // A bracketed resting entry may fill only one lot, the rest cancelled; that part flattens soonest at a sized stop.
      const bracketedFills = placed.flatMap((item): WalkEntry[] =>
        item.known.length === 0
          ? []
          : item.places.flatMap((place) =>
              place === undefined
                ? []
                : [...new Set([item.leg.nativeSize, minimumFill(item)])].map((size): WalkEntry => ({
                    role: 'entry',
                    candidate: item.candidate,
                    type: OrderType.Limit,
                    price: place,
                    fillPrice: item.fillPrice,
                    amount: size,
                    filled: 0,
                    remaining: size,
                    reduceOnly: false,
                  })),
            ),
      );
      // each flat once: the tie walks repeat most of them, and a flat walked again finds no new point (round 5); each
      // shared walk once too
      const flatSet = new Set<WalkItem | undefined>([undefined, ...venueStops.filter((stop) => stop.remaining === 0)]);
      for (const walked of new Set(allSteps)) {
        for (const step of walked) if (step.order.role === 'stop' && step.sizeAfter <= EPSILON) flatSet.add(step.order);
      }
      const flats = [...flatSet];
      const points = new Set<number>();
      // both orders are weak orders and sort stably, so every phase takes its stops in order from one sort
      const phaseOrders = [walkOrder, ordering(() => true)].map((order) => ({
        order,
        stops: [...sizedStops].sort(order),
      }));
      for (let i = 0; i < flats.length; i++) {
        const flat = flats[i];
        // a stop at the flat's own trigger may fire after it, once an entry there has filled (review A B2, round 4)
        const later = (item: WalkItem) =>
          flat === undefined || (item !== flat && item.price === flat.price) || walkOrder(flat, item) < 0;
        const fromHeld = flat === undefined && heldAtStart;
        const laterOrders = phaseOrders.map(({ order, stops }) => ({ order, stops: stops.filter(later) }));
        // Without a visible Full stop, a witness must include the fill that installs one, including its added size.
        const starts = fromHeld
          ? hasFullStop
            ? [{ size: sureSize, filled: [] as WalkEntry[] }]
            : [
                ...bracketedFills.map((fill) => ({ size: sureSize, filled: [fill] })),
                ...placed
                  .filter((item) => item.known.length > 0 && item.places.includes(undefined))
                  .map((item) => ({
                    size: sureSize + ('filled' in item.leg && item.leg.filled ? 0 : minimumFill(item)),
                    filled: [] as WalkEntry[],
                  })),
              ]
          : bracketedFills.filter(later).map((fill) => ({ size: 0, filled: [fill] }));
        for (const { size, filled } of starts) {
          for (const { order, stops } of laterOrders) {
            // a phase from a fill starts at it; a stop tied with the fill sorts before it, as it is listed first
            const from = fromHeld ? 0 : stops.findIndex((stop) => order(stop, filled[0]) > 0);
            const items = fromHeld
              ? [...stops, ...filled].sort(order)
              : [filled[0], ...(from === -1 ? [] : stops.slice(from))];
            const phase = walkToFlat<WalkItem>({ size, entryPrice: reference }, items, (item) => item.remaining);
            const end = phase[phase.length - 1];
            if (end && end.sizeAfter <= EPSILON && end.order.role === 'stop') {
              // A flat before the bracket's fill still starts a later phase that can install and lose it.
              if (!flatSet.has(end.order)) {
                flatSet.add(end.order);
                flats.push(end.order);
              }
              if (
                (filled.length === 0 || phase.some((step) => step.order === filled[0])) &&
                !points.has(end.order.price)
              ) {
                points.add(end.order.price);
                flattens.push({ point: end.order.price, tieStrands: true });
              }
            }
          }
        }
      }
    }
    let total = 0;
    let beyondEntries = 0;
    let candidateBeyond = false;
    // entries beyond only through unread brackets, which cancelling them clears; anything else leaves it standing
    const unreadCauses = new Set<(typeof placed)[number]>();
    let otherCause = false;
    const causes: BeyondCause[] = [];
    for (const lot of position.lots) {
      const exit = worse(worstExit, exitFill(reference, true));
      total += loss(lot.size, lot.price, exit) + fee(lot.size, exit);
    }
    for (const item of placed) {
      const { walkAt, fillPrice, leg } = item;
      let past = false;
      if (walkAt !== undefined) {
        if (after(walkAt, farthest)) past = true;
        else if (item.own !== undefined) past = after(walkAt, fartherOf(side, item.own, venueFar) as number);
        else {
          // with no bracket of its own, another entry's bracket may have closed everything before it fills
          const causes = flattens.filter(
            (flat) => flat.item !== item && (after(walkAt, flat.point) || (walkAt === flat.point && flat.tieStrands)),
          );
          past = causes.length > 0;
          if (past && !item.unreadable) {
            if (causes.every((flat) => flat.item?.unreadable)) for (const flat of causes) unreadCauses.add(flat.item!);
            else otherCause = true;
          }
        }
        if (past && item.unreadable) unreadCauses.add(item);
        else if (past && (item.own !== undefined || after(walkAt, farthest))) otherCause = true;
      }
      if (past) {
        if (item.candidate) candidateBeyond = true;
        else beyondEntries++;
        if (item.resting) causes.push(item.resting);
        continue;
      }
      // a stop already through the fill fires at once and exits where the market stood then, less the buffer: at the
      // worst of its places
      const exit = item.places.reduce<number>((worst, place) => {
        const marketAt = place ?? (validPrice(leg.price) ? leg.price : reference);
        return worse(worst, exitFill(isLong ? Math.min(marketAt, fillPrice) : Math.max(marketAt, fillPrice), true));
      }, worstExit);
      const size = leg.nativeSize;
      total += loss(size, fillPrice, exit) + fee(size, fillPrice) + fee(size, exit);
    }
    const beyondUnknown = otherCause ? [] : [...unreadCauses].flatMap((item) => (item.named ? [item.named] : []));
    return { loss: total, beyondEntries, candidateBeyond, exit: worstExit, beyondUnknown, causes };
  };
  const wide = wholePosition();
  // With independently stopped held size and a known bracket on every resting fill, every scope closes the trade. An
  // opening with the trader's own stop is one more such fill, priced as it will read once it rests. Under Auto SL
  // openings stay as they were: a bare resting entry and one with its stop attached count the same (TEAL-1181).
  // The whole-position price bounds each lot, including brackets that close size before the first flat.
  const ownStopRests =
    options.ownStop === true &&
    attachedStop !== undefined &&
    (options.candidateLegs ?? []).every((leg) =>
      // strictly past where it fills: a stop that would fire at once covers nothing
      [leg.price, leg.trigger ?? (leg.marketFilled ? reference : leg.price)].every((fill) =>
        isLong ? attachedStop < fill : attachedStop > fill,
      ),
    );
  const bracketCoverage =
    wide !== undefined &&
    wide.beyondEntries === 0 &&
    !wide.candidateBeyond &&
    feeRate <= 1 &&
    buffer < 1 &&
    !worldsUnpriced &&
    variants.length === 0 &&
    lots.length === position.lots.length &&
    ((options.candidateLegs ?? []).length === 0 || ownStopRests) &&
    restingEntries.length > 0 &&
    restingEntries.every(
      (leg) =>
        validPrice(leg.stop) &&
        !leg.bracketUnread &&
        !leg.alternateTerms &&
        !leg.worstFill &&
        leg.latestRest === undefined &&
        (leg.knownStops ?? []).every((stop) => stop === leg.stop),
    ) &&
    (() => {
      const stops = walkItems.filter((item): item is WalkStop => item.role === 'stop');
      if (stops.some((stop) => !stop.marketExit || stop.exitPrice !== stop.price)) return false;
      const walk = walkOnce(position.nativeSize, stops);
      return (walk[walk.length - 1]?.sizeAfter ?? position.nativeSize) <= EPSILON;
    })();
  const perOrderBound = bracketCoverage ? wide.loss : perOrderLoss;
  const wideWorse =
    wide !== undefined &&
    (bracketCoverage || wide.beyondEntries > 0 || wide.candidateBeyond || wide.loss > perOrderBound);
  const committedLoss =
    wide === undefined
      ? perOrderBound
      : wide.beyondEntries > 0 || wide.candidateBeyond
        ? Infinity
        : Math.max(perOrderBound, wide.loss);
  const beyondCauses = [...new Set([...perOrderCauses, ...(wide?.causes ?? [])])];
  const conversionPrice =
    wideWorse && Number.isFinite(committedLoss)
      ? wide.exit
      : (lastStopExit ?? attachedExit ?? (validPrice(planned) ? exitFill(planned, true) : reference));
  return {
    side,
    stopState: bracketCoverage && tradeStopState === 'partially' ? 'sizedLadder' : tradeStopState,
    committedLoss,
    maxLoss: resolveMaxLoss(book, side, policy.maxLoss, conversionPrice),
    slices,
    entriesBeyondLastStop: Math.max(perOrderBeyond, wide?.beyondEntries ?? 0),
    candidateBeyondLastStop: perOrderCandidateBeyond || (wide?.candidateBeyond ?? false),
    overrideStopPriced,
    ...(overrideStopProtectsNothing ? { overrideStopProtectsNothing: true as const } : {}),
    ...unknownOutput(),
    // cancelling the named entries clears it only when the per-order walk finds nothing beyond as well
    ...(wide?.beyondUnknown.length && perOrderBeyond === 0 && !perOrderCandidateBeyond
      ? { beyondUnknownEntries: wide.beyondUnknown }
      : {}),
    ...(ridingBracket === undefined ? {} : { ridingBracket }),
    ...(beyondCauses.length > 0 ? { beyondCauses } : {}),
    ...(restingEntries.length > 0 ? { resting: restingEntries } : {}),
    beyondByView: { perOrder: perOrderView, wholePosition: wide?.causes ?? [] },
    ...(mixedBrackets ? { mixedBrackets } : {}),
    ...(worldsUnpriced ? { worldsUnpriced } : {}),
    ...(flatDroppedStops ? { flatDroppedStops } : {}),
    venueFloor,
    ...(entryFills.length > 0 ? { entryFills } : {}),
  };
};

const scaleLegs = (legs: readonly EnforcedRiskLeg[], factor: number): EnforcedRiskLeg[] =>
  legs.map((leg) => ({ ...leg, nativeSize: leg.nativeSize * factor }));

const refusal = (
  reason: EnforcedRiskRefusal,
  exposure: Pick<EnforcedRiskExposure, 'reducingSize' | 'openingSize'>,
  model?: Pick<TradeModel, 'committedLoss' | 'maxLoss'>,
  unknownBracketEntries?: readonly EnforcedRiskUnknownBracketEntry[],
): Extract<EnforcedRiskDecision, { kind: 'refuse' }> => ({
  kind: 'refuse',
  reason,
  reducingSize: exposure.reducingSize,
  openingSize: exposure.openingSize,
  ...(model && Number.isFinite(model.committedLoss)
    ? { committedLoss: model.committedLoss, maxLoss: model.maxLoss }
    : {}),
  ...((reason === 'unknownBracket' || reason === 'beyondLastStop') && unknownBracketEntries?.length
    ? { unknownBracketEntries }
    : {}),
});

/**
 * The single admission decision (§5): allow, fits, cap or refuse. Reducing orders return
 * before any size check (R3). An opening order may only keep the trade's committed loss
 * within the max loss; an over-risked trade admits no opening order (R1, R5). The available
 * size is solved from the forward function's linearity and then re-verified on the floored
 * size; the forward function, not the solve, is what admits.
 */
export const decideEnforcedRisk = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate): EnforcedRiskDecision =>
  decideWithBracket(book, candidate).decision;

const canSendOpening = (decision: EnforcedRiskDecision, mode: EnforcedRiskGateMode) =>
  decision.kind === 'allow' ||
  decision.kind === 'fits' ||
  (mode === 'cap' && decision.kind === 'cap' && decision.availableSize > 0);

/** Every leg executes at once (market, no trigger): it is part of the position before anything can flatten it. */
const executesAtOnce = (candidate: EnforcedRiskCandidate) =>
  candidate.legs.every((leg) => leg.marketFilled && leg.trigger === undefined);

/** Where the leg fills: at the market or its trigger, or at its limit where that is nearer the stop. */
const fillNearestStop = ({ price, trigger, marketFilled }: EnforcedRiskLeg, reference: number, isLong: boolean) => {
  const from = trigger ?? reference;
  if (marketFilled) return from;
  return isLong ? Math.min(from, price) : Math.max(from, price);
};

/**
 * Whether `stop` sits strictly on the loss side of the market, as a planned stop must (`onLossSide`): one at or past it
 * fires at once and protects nothing (TEAL-1281). A trigger still ahead of the market is judged where its order fills.
 */
const isOnLossSide = (stop: number, reference: number, legs: readonly EnforcedRiskLeg[], isLong: boolean) =>
  legs.every((leg) => {
    const fill = fillNearestStop(leg, reference, isLong);
    return isLong ? stop < Math.max(reference, fill) : stop > Math.min(reference, fill);
  });

/**
 * Whether a leg fills only at or past the order's own stop. The walk sees that flat; beside an open position's stop it
 * prices the leg at the farther of the two, though the order's own stop closes nothing (TEAL-1281).
 */
const fillsPastOwnStop = (stop: number, reference: number, legs: readonly EnforcedRiskLeg[], isLong: boolean) =>
  legs.some((leg) => {
    const fill = fillNearestStop(leg, reference, isLong);
    return leg.nativeSize !== 0 && (isLong ? fill <= stop : fill >= stop);
  });

/**
 * Flat, the planned stop of an entry whose trigger is ahead of the market, where it sits past the market yet on the loss
 * side of the fill: the walk judges a plan at the market only, but nothing is held there before the entry fills.
 */
const plannedAtFill = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate): number | undefined => {
  const side = sideOfOrder(candidate.side);
  const isLong = side === PositionSide.Long;
  const planned = isLong ? book.plannedStops?.long : book.plannedStops?.short;
  const reference = book.referencePrice;
  if (validPrice(candidate.attachedStop) || !validPrice(planned) || !validPrice(reference)) return undefined;
  if (sidePosition(book, side)?.nativeSize !== 0 || (isLong ? planned < reference : planned > reference))
    return undefined;
  return isOnLossSide(planned, reference, candidate.legs, isLong) ? planned : undefined;
};

/** Such a plan is sent attached to the order, so it is decided as the order's own stop (TEAL-1281). */
const withPlannedAtFill = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate): EnforcedRiskCandidate => {
  const planned = book.attachedStopOnResting === true ? plannedAtFill(book, candidate) : undefined;
  return planned === undefined ? candidate : { ...candidate, attachedStop: planned };
};

/**
 * The decision, and an admitted opening part's own bracket: its attached stop, flat the planned stop, open beside a
 * venue stop the riding bracket for a resting part, or null for an at-once part riding an open position's stops.
 */
const decideWithBracketOnly = (
  book: EnforcedRiskBook,
  asked: EnforcedRiskCandidate,
  mode: EnforcedRiskGateMode = 'cap',
  /**
   * Only whether the order fits as it is: an order too big is refused `exceedsMaxLoss` without solving the size it
   * caps to, which costs a bisection of walks (auto stop loss's search asks this of every price and size it tries).
   */
  verdictOnly = false,
): {
  readonly decision: EnforcedRiskDecision;
  readonly bracketStop?: number | null;
  readonly refusalAdvice?: string;
} => {
  const candidate = withPlannedAtFill(book, asked);
  const decision = exactOpening(book, candidate, decideOpening(book, candidate, mode, verdictOnly), verdictOnly);
  if (decision.kind !== 'fits' && decision.kind !== 'cap') return { decision };
  if (validPrice(candidate.attachedStop)) return { decision, bracketStop: candidate.attachedStop };
  const side = sideOfOrder(candidate.side);
  const position = sidePosition(book, side);
  if (book.policy.kind !== 'enforced' || position === null) return { decision };
  const planned = side === PositionSide.Long ? book.plannedStops?.long : book.plannedStops?.short;
  const model = modelTrade(book, side, book.policy, position);
  const plannedBracket = model.stopState === 'planned' && validPrice(planned) ? planned : undefined;
  if (model.stopState === 'none') return { decision };
  // an at-once rider is part of the position before anything can flatten it; a resting one carries the riding bracket
  if (executesAtOnce(candidate)) return { decision, bracketStop: plannedBracket ?? null };
  const carried = plannedBracket ?? model.ridingBracket;
  if (validPrice(carried)) {
    const deepest = candidate.legs.reduce(
      (price, leg) => (side === PositionSide.Long ? Math.min(price, leg.price) : Math.max(price, leg.price)),
      candidate.legs[0].price,
    );
    if (side === PositionSide.Long ? carried >= deepest : carried <= deepest) {
      const bracket = firstTickPast(deepest, book.ctx.market.precision.price, side === PositionSide.Long);
      if (!validPrice(bracket)) return { decision: refusal('noPrice', pickSizes(exposureOf(book, candidate))) };
      const priced = { ...candidate, attachedStop: bracket };
      const corrected = decideWithBracketOnly(book, priced, mode);
      if (corrected.decision.kind !== 'refuse') return corrected;
      return {
        ...corrected,
        refusalAdvice: `${book.autoStopLoss ? '' : 'A resting entry needs a stop loss strictly past its limit. '}${refusalText(corrected.decision.reason, corrected.decision.unknownBracketEntries, book.autoStopLoss)}`,
      };
    }
    return { decision, bracketStop: carried };
  }
  // unreachable (a rider rides a venue stop, which sets the bracket); never send a resting entry with no stop
  return { decision: refusal('noStop', pickSizes(exposureOf(book, candidate))) };
};

/** `checkAdds` false for probes that keep only the decision: the warning's checked add costs a gate decision. */
const decideWithBracket = (
  book: EnforcedRiskBook,
  asked: EnforcedRiskCandidate,
  mode: EnforcedRiskGateMode = 'cap',
  checkAdds = true,
) => {
  const candidate = withPlannedAtFill(book, asked);
  const outcome = decideWithBracketOnly(book, candidate, mode);
  if (outcome.refusalAdvice !== undefined || outcome.decision.kind !== 'refuse') return outcome;
  const strict = outcome.decision;
  // Add advice only at the public boundary; repair and cancel probes run the same decision without re-entering advice.
  const decision =
    strict.unknownBracketEntries && book.entryStopReplacementOf && !book.autoStopLoss
      ? {
          ...strict,
          unknownBracketEntries: entryStopAdvice(
            book,
            sideOfOrder(candidate.side),
            strict.unknownBracketEntries,
            candidate,
          ),
        }
      : strict;
  const blockerAdvice =
    decision.reason === 'beyondLastStop'
      ? openingBlockerAdvice(book, candidate, mode, !!decision.unknownBracketEntries?.length)
      : undefined;
  const advice =
    blockerAdvice?.cancel || blockerAdvice?.repair ? undefined : checkedOpeningAdvice(book, candidate, decision);
  const waiting = advice?.message === WAITING_FILL_TEXT || advice?.message === WAITING_ORDER_TEXT;
  const side = sideOfOrder(candidate.side);
  const flat = (sidePosition(book, side)?.nativeSize ?? 1) <= 0;
  // Flat, the decision names only the cancellation its message offers; heard-fill wait metadata stays.
  const unverified =
    flat && decision.reason === 'beyondLastStop' && !!decision.unknownBracketEntries?.some((entry) => !entry.filled);
  const named = blockerAdvice?.cancel ?? advice?.entries ?? (unverified ? undefined : decision.unknownBracketEntries);
  const { unknownBracketEntries: _walked, ...rest } = decision;
  const published: typeof decision = named ? { ...rest, unknownBracketEntries: named } : rest;
  // a checked cancel, or waiting for a fill or send, is the one instruction for this order: the warning would add another
  const { warning: _warning, ...withoutWarning } = published;
  const single = blockerAdvice?.cancel?.length || advice?.entries?.length || waiting;
  const warned = single ? withoutWarning : checkAdds ? checkedWarning(book, candidate, published) : published;
  if (blockerAdvice && !advice?.entries && !waiting) {
    // auto stop loss offers no repair: a checked cancel words the refusal instead, and the decision stays the same
    const cancel = blockerAdvice.repair && book.autoStopLoss && checkedOpeningAdvice(book, candidate, decision);
    if (cancel && cancel.entries) return { ...outcome, refusalAdvice: cancel.message, decision: warned };
    return { ...outcome, decision: warned, blockerAdvice: blockerAdvice.message };
  }
  return advice ? { ...outcome, refusalAdvice: advice.message, decision: warned } : { ...outcome, decision: warned };
};

/** At the public boundary only, the refusal's warning offers the entry stops the gate admits as adds. */
const checkedWarning = <D extends Extract<EnforcedRiskDecision, { kind: 'refuse' }>>(
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  decision: D,
): D => {
  if (!decision.warning || book.policy.kind !== 'enforced') return decision;
  const side = exposureOf(book, candidate).openingSide;
  const position = sidePosition(book, side);
  if (position === null) return decision;
  // the same model decideOpening warned from
  let before = modelTrade(book, side, book.policy, position);
  if (
    before.stopState === 'none' &&
    validPrice(candidate.attachedStop) &&
    !before.unknown &&
    !Number.isFinite(before.committedLoss)
  ) {
    before = modelTrade(book, side, book.policy, position, { attachedStop: candidate.attachedStop });
  }
  const warning = unboundedTradeWarning(before, book, side, true, cancellableNow(book, side));
  return warning ? { ...decision, warning } : decision;
};

const decideOpening = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  mode: EnforcedRiskGateMode = 'cap',
  verdictOnly = false,
): EnforcedRiskDecision => {
  const { policy, ctx } = book;
  if (policy.kind === 'off') return { kind: 'allow', why: 'modeOff' };
  if (policy.kind === 'exempt') return { kind: 'allow', why: 'exempt' };
  if (ctx.market.isSpot || ctx.market.option) return { kind: 'allow', why: 'notEnforcedMarket' };
  // R3 needs no size; anything else with an unreadable leg is never sized, sent or dropped
  const sized = candidate.legs.length > 0 && candidate.legs.every((leg) => validSize(leg.nativeSize));
  if (!sized && !candidate.reduceOnly && !candidate.closesPosition) {
    return refusal('unknownSize', { reducingSize: 0, openingSize: 0 });
  }

  const exposure = exposureOf(book, candidate);
  if (exposure.openingSize <= 0 && !exposure.unknown) return { kind: 'allow', why: 'reducing' };
  if (!book.positionsLoaded) return refusal('positionsNotLoaded', exposure);
  if (exposure.unknown) return refusal('unknownSize', exposure);
  if (
    !validPrice(book.referencePrice) ||
    !conversionReady(ctx) ||
    candidate.legs.some((leg) => !validPrice(leg.price) || (leg.trigger !== undefined && !validPrice(leg.trigger)))
  ) {
    return refusal('noPrice', exposure);
  }
  if (!costsReady(ctx, policy)) return refusal('invalidFeeOrBuffer', exposure);
  const position = sidePosition(book, exposure.openingSide);
  if (position === null) return refusal('unknownSize', exposure);

  const hasAttached = validPrice(candidate.attachedStop);
  let before = modelTrade(book, exposure.openingSide, policy, position);
  // flat with no stop, resting entries are priced only beside a bracket: the one this order brings
  const attachedBefore =
    before.stopState === 'none' && hasAttached && !before.unknown && !Number.isFinite(before.committedLoss);
  if (attachedBefore) {
    before = modelTrade(book, exposure.openingSide, policy, position, { attachedStop: candidate.attachedStop });
  }
  if (before.unknown) return refusal(before.unknown, exposure, undefined, before.unknownBracketEntries);
  // what the budget reads (TEAL-525): the venue's listed worst where the strict walk reads over and they are listed
  const beforeRead = attachedBefore
    ? before
    : {
        committedLoss: listedCommittedLoss(book, exposure.openingSide, policy, position, before),
        maxLoss: before.maxLoss,
      };
  const listedBelow = beforeRead.committedLoss < before.committedLoss;
  // a resting entry no stop covers makes the trade's loss unbounded, as if it had no stop; where every listed world is
  // bounded, the opening's own walk below decides
  if (before.entriesBeyondLastStop > 0 && !listedBelow) {
    let entries = before.beyondUnknownEntries;
    if (position.nativeSize <= 0 && entries?.some((entry) => !entry.filled)) {
      // Check exactly the named set, every layer of each named order, and only orders the trader can cancel.
      const named = entries;
      const ids = new Set(named.flatMap((entry) => (entry.orderId === undefined ? [] : [entry.orderId])));
      const layers = (before.resting ?? []).filter(
        (leg) =>
          named.some((entry) => sameEntry(entry, leg.named)) ||
          (leg.named.orderId !== undefined && ids.has(leg.named.orderId)),
      );
      const cancellable = cancellableEntries(book, exposure.openingSide);
      const actionable = named.every(
        (entry) =>
          entry.filled ||
          (entry.orderId !== undefined &&
            layers.some(
              (leg) =>
                sameEntry(entry, leg.named) &&
                mayRest(book, leg) &&
                cancellable.some((other) => sameEntry(other, entry)),
            )),
      );
      const projected = withoutCancelledRemainders(book, layers);
      // Every recursive recheck must remove an entry; possible fills may leave the projection unchanged.
      const removed =
        projected.orders.length < book.orders.length ||
        (projected.extraEntries?.length ?? 0) < (book.extraEntries?.length ?? 0);
      if (!actionable || !removed || !canSendOpening(decideOpening(projected, candidate, mode), mode)) {
        entries = undefined;
      }
    } else if (
      position.nativeSize <= 0 &&
      entries?.length &&
      decideOpening(withoutEntries(book, before.beyondCauses ?? []), candidate).kind === 'refuse'
    ) {
      // Heard fills carry reconciliation advice, not an instruction to cancel them.
      entries = undefined;
    }
    return {
      ...refusal('beyondLastStop', exposure, undefined, entries),
      warning: unboundedTradeWarning(
        before,
        book,
        exposure.openingSide,
        false,
        cancellableNow(book, exposure.openingSide),
      ),
    };
  }
  if (before.stopState === 'none') {
    // flat, an order bringing its own stop is priced with every entry at the farthest bracket among them
    if (!(hasAttached && Number.isFinite(before.committedLoss)))
      return refusal(plannedAtFill(book, candidate) === undefined ? 'noStop' : 'restingNeedsStop', exposure);
  }
  const isLong = exposure.openingSide === PositionSide.Long;
  if (hasAttached && !isOnLossSide(candidate.attachedStop!, book.referencePrice!, candidate.legs, isLong)) {
    return refusal('ownStopWrongSide', exposure);
  }
  if (before.stopState === 'partially') return refusal('notFullyStopped', exposure);
  if (beforeRead.committedLoss > before.maxLoss + LOSS_EPSILON) return refusal('overRisked', exposure, beforeRead);
  // a resting order with no stop of its own is sent with a bracket the host attaches (flat the planned stop, open
  // the riding bracket); where it cannot attach one, only an at-once order may go without its own
  const rests = !executesAtOnce(candidate);
  const carryBracket = !hasAttached && rests;
  if ((carryBracket && book.attachedStopOnResting !== true) || (rests && book.entryStopRefused?.resting))
    return refusal('restingNeedsStop', exposure, beforeRead);

  const openingLegs = scaleLegs(candidate.legs, exposure.openingSize / sumSizes(candidate.legs));
  const withCandidate = (legs: readonly EnforcedRiskLeg[]) =>
    modelTrade(book, exposure.openingSide, policy, position, {
      candidateLegs: legs,
      attachedStop: candidate.attachedStop,
      ownStop: candidate.ownStop,
      carryBracket,
    });
  const after = withCandidate(openingLegs);
  // an entry the walk cannot place is never priced as anything, whatever the candidate's close leaves open
  if (after.unknown) return refusal(after.unknown, exposure, beforeRead, after.unknownBracketEntries);
  if (hasAttached && fillsPastOwnStop(candidate.attachedStop!, book.referencePrice!, candidate.legs, isLong)) {
    return refusal('ownStopWrongSide', exposure, beforeRead);
  }
  // the candidate's own bracket may also leave a resting entry with nothing to close it
  if (after.candidateBeyondLastStop || after.entriesBeyondLastStop > 0) {
    return refusal('beyondLastStop', exposure, beforeRead, after.beyondUnknownEntries);
  }
  if (!Number.isFinite(after.committedLoss)) {
    return refusal(before.stopState === 'sizedLadder' ? 'needsAttachedStop' : 'notFullyStopped', exposure, beforeRead);
  }
  if (after.committedLoss <= after.maxLoss + LOSS_EPSILON) {
    return { kind: 'fits', ...pickSizes(exposure), committedLoss: after.committedLoss, maxLoss: after.maxLoss };
  }

  const lotStep = book.lotStep;
  if (!validPrice(lotStep)) return refusal('unknownSize', exposure, beforeRead);
  if (verdictOnly) return refusal('exceedsMaxLoss', exposure, beforeRead);
  const availableSize = solveAvailableSize(exposure.openingSize, lotStep, after.maxLoss, before.committedLoss, (size) =>
    withCandidate(scaleLegs(openingLegs, size / exposure.openingSize)),
  );
  if (availableSize < lotStep - EPSILON) return refusal('exceedsMaxLoss', exposure, beforeRead);
  return {
    kind: 'cap',
    ...pickSizes(exposure),
    availableSize,
    committedLoss: beforeRead.committedLoss,
    maxLoss: after.maxLoss,
  };
};

/** Opening refusals the venue's listed worlds may clear: the strict walk read the loss, or an entry stranded, too high. */
const EXACT_OPENING_CLEARS = new Set<EnforcedRiskRefusal>([
  'beyondLastStop',
  'overRisked',
  'exceedsMaxLoss',
  'notFullyStopped',
  'needsAttachedStop',
]);

/**
 * An opening the strict walk refuses or caps fits where the venue's worlds can be listed (`exactVenueWorlds`) and every
 * one with it is bounded within the max loss (TEAL-491), it and every send in flight filling wholly or only in part. One
 * that fills at once is held from the start; a limit with a stop rests, on the loss side, as the next book reads it.
 * Otherwise the cap is the most lots that fit in either reading. Each size it admits is walked: the venue's worst loss
 * need not grow with the size, so no size is inferred from another.
 */
const exactOpening = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  decision: EnforcedRiskDecision,
  verdictOnly = false,
): EnforcedRiskDecision => {
  const { policy, ctx } = book;
  if (decision.kind !== 'cap' && !(decision.kind === 'refuse' && EXACT_OPENING_CLEARS.has(decision.reason))) {
    return decision;
  }
  const rests = !executesAtOnce(candidate);
  if (policy.kind !== 'enforced' || (rests && !validPrice(candidate.attachedStop)) || !book.positionsLoaded)
    return decision;
  if (!validPrice(book.referencePrice) || !conversionReady(ctx) || !costsReady(ctx, policy)) return decision;
  const exposure = exposureOf(book, candidate);
  if (exposure.unknown || !(exposure.openingSize > 0)) return decision;
  const position = sidePosition(book, exposure.openingSide);
  if (position === null) return decision;
  const openingLegs = scaleLegs(candidate.legs, exposure.openingSize / sumSizes(candidate.legs));
  const budget: ExactBudget = { steps: MAX_EXACT_STEPS };
  const { attachedStop } = candidate;
  // under auto stop loss a bare resting order and one with its stop attached count the same (TEAL-1181)
  const brackets = rests && !candidate.ownStop ? [attachedStop, undefined] : [attachedStop];
  const worstWith = (legs: readonly EnforcedRiskLeg[]) => {
    let worst: { readonly loss: number; readonly maxLoss: number } | undefined;
    for (const bracket of brackets) {
      const opening = { legs, attachedStop: bracket };
      const exact = exactVenueWorlds(book, exposure.openingSide, policy, position, undefined, opening, budget);
      if (exact === undefined) return undefined;
      const loss = Math.max(worst?.loss ?? -Infinity, ...exact.worlds.map((world) => world.loss));
      worst = { loss, maxLoss: Math.min(worst?.maxLoss ?? Infinity, exact.maxLoss) };
    }
    return worst;
  };
  const whole = worstWith(openingLegs);
  if (whole && whole.loss <= whole.maxLoss + LOSS_EPSILON) {
    return { kind: 'fits', ...pickSizes(exposure), committedLoss: whole.loss, maxLoss: whole.maxLoss };
  }
  // a cap or an order too big stays one at every size the walk below could find; another refusal may become a cap
  const tooBig = decision.kind === 'cap' || (decision.kind === 'refuse' && decision.reason === 'exceedsMaxLoss');
  if ((verdictOnly && tooBig) || budget.steps <= 0) return decision;
  const lotStep = book.lotStep;
  if (!validPrice(lotStep)) return decision;
  const sizeOf = (lots: number) => roundToNearestMultipleDown(lots * lotStep, lotStep);
  let maxLoss = whole?.maxLoss;
  /** Undefined once the budget is spent: no size past `lo` is then walked. */
  const fitsAt = (lots: number) => {
    const at = worstWith(scaleLegs(openingLegs, sizeOf(lots) / exposure.openingSize));
    if (at && at.loss <= at.maxLoss + LOSS_EPSILON) {
      maxLoss = at.maxLoss;
      return true;
    }
    return budget.steps <= 0 ? undefined : false;
  };
  // lo: the most lots known to fit, the strict cap's included; hi: the most that might
  let lo =
    decision.kind === 'cap' ? Math.round(roundToNearestMultipleDown(decision.availableSize, lotStep) / lotStep) : 0;
  let hi = Math.round(roundToNearestMultipleDown(exposure.openingSize, lotStep) / lotStep);
  while (lo < hi) {
    const mid = Math.ceil((lo + hi) / 2);
    const fits = fitsAt(mid);
    if (fits === undefined) break;
    if (fits) lo = mid;
    else hi = mid - 1;
  }
  const availableSize = lo > 0 ? sizeOf(lo) : 0;
  if (
    maxLoss === undefined ||
    availableSize < lotStep - EPSILON ||
    (decision.kind === 'cap' && availableSize <= decision.availableSize)
  ) {
    return decision;
  }
  const before = exactVenueWorlds(book, exposure.openingSide, policy, position, undefined, undefined, budget);
  const committedLoss =
    before === undefined ? (decision.committedLoss ?? Infinity) : Math.max(...before.worlds.map((world) => world.loss));
  return { kind: 'cap', ...pickSizes(exposure), availableSize, committedLoss, maxLoss };
};

/**
 * The gate's split: in one-way mode, closing credit goes only to what the venue takes reduce-only, and
 * credit already taken by orders working on the order's side is not given twice.
 */
const exposureOf = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate) =>
  classifyExposure(candidate, book.positions, book.ctx.market, {
    pendingCloses: isHedged(book.positions) ? 0 : pendingCloseSize(book, candidate.side),
    reduceOnlyMarket: book.reduceOnlyMarket === true,
  });

const pickSizes = ({ reducingSize, openingSize }: EnforcedRiskExposure) => ({ reducingSize, openingSize });

/**
 * The request's average cost seeds a bisection over whole lots (§4.2). Sized stops ahead of the
 * full stop make the cost convex, so the largest fitting size can sit above the seed as well as
 * below it; the forward function decides every lot count.
 */
const solveAvailableSize = (
  requested: number,
  lotStep: number,
  maxLoss: number,
  committedBefore: number,
  evaluate: (size: number) => TradeModel,
): number => {
  const sizeOf = (lots: number) => roundToNearestMultipleDown(lots * lotStep, lotStep);
  const lotsOf = (size: number) => Math.round(roundToNearestMultipleDown(size, lotStep) / lotStep);
  const fitsAt = (lots: number) => {
    const model = evaluate(sizeOf(lots));
    return (
      !model.unknown && Number.isFinite(model.committedLoss) && model.committedLoss <= model.maxLoss + LOSS_EPSILON
    );
  };
  const budget = maxLoss - committedBefore;
  const cost = evaluate(requested).committedLoss - committedBefore;
  if (!(cost > 0)) return 0;
  // A zero raw budget can still fit whole lots within LOSS_EPSILON; only fitsAt decides.
  const seed = lotsOf(Math.min(requested, (requested * Math.max(0, budget)) / cost));
  // lo: the most lots known to fit (0 for none); hi: the most that might
  let lo = 0;
  let hi = lotsOf(requested);
  // a seed that floors to no lots bounds nothing: the cap can still sit above it
  if (seed > 0) {
    if (fitsAt(seed)) lo = seed;
    else hi = seed - 1;
  }
  while (lo < hi) {
    const mid = Math.ceil((lo + hi) / 2);
    if (fitsAt(mid)) lo = mid;
    else hi = mid - 1;
  }
  return lo > 0 ? sizeOf(lo) : 0;
};

export type EnforcedRiskGateMode = 'cap' | 'refuse';

/**
 * One order the host sends for an admitted candidate. A multi-leg candidate scales each leg of a part by
 * `nativeSize / sum of its legs`. Each part is reserved in the same synchronous step as the gate (§4.4): each
 * scaled leg of it its own reservation, with its own id, size, price and trigger.
 */
export interface EnforcedRiskSend {
  readonly nativeSize: number;
  /**
   * Send it reduce-only (a close path stays a close path). True for a one-way closer's credited closing
   * part: reduce-only, it cannot open if anything else closes the position first.
   */
  readonly reduceOnly: boolean;
  /**
   * How the host reserves it. `'send'`: `reserveSend`, for every governed opening part. `'close'`:
   * `reserveSend` with `closeOnly: true`, for a one-way reduce-only part or close path that executes at once
   * (no trigger, market or marketable), a credited closing part included. Absent: nothing (a resting
   * reduce-only order, a hedge-mode order on the leg it closes, or a mode that does not govern the account).
   */
  readonly reserve?: 'send' | 'close';
  /**
   * The opening part's own bracket: the candidate's `attachedStop`; flat, the planned stop; open, for a resting part
   * riding the position's stops, the farthest stop it was priced at (the venue's farthest stop and every bracket in
   * play, an unread one at the record). The host sends it attached, reserves it as `bracketStop` and folds it into
   * `farthestBrackets`. The gate priced the part no nearer than this: flat, at the farthest bracket among the side's
   * entries; open, with the whole position at the farthest of its stops and every bracket. A resting part's is never
   * null: a take profit or close can flatten the position first, and the entry must then carry its own stop. Null
   * only for an at-once (market) part riding an open position's stops, which is part of the position before anything
   * can flatten it: the host sends no stop with it and reserves it with `bracketStop: null`.
   */
  readonly bracketStop?: number | null;
}

export type EnforcedRiskOutcome =
  | {
      readonly send: true;
      /** Everything sent: the sum of `sends`. */
      readonly nativeSize: number;
      readonly capped: boolean;
      readonly decision: EnforcedRiskDecision;
      /**
       * What the host sends, each its own order and reservation. A one-way flip is two: its credited closing
       * part reduce-only, then its admitted opening part plain, gated as if from flat; either may execute
       * first. A plain closer wholly within its credit is one reduce-only order.
       */
      readonly sends: readonly EnforcedRiskSend[];
    }
  | {
      readonly send: false;
      readonly decision: Extract<EnforcedRiskDecision, { kind: 'cap' | 'refuse' }>;
      /** What the host shows the trader; shared so every client says the same thing. */
      readonly message: string;
      /** Additive localization metadata; unknown kinds fall back to `message`. */
      readonly messageInfo?: EnforcedRiskMessageInfo;
    };

const REFUSAL_TEXT: Record<EnforcedRiskRefusal, string> = {
  noStop: 'The trade has no stop loss.',
  notFullyStopped: 'Part of the position has no stop loss.',
  needsAttachedStop: 'Every stop is sized, so new size needs its own stop loss.',
  overRisked: 'The trade already risks more than the max loss.',
  exceedsMaxLoss: 'Even the smallest size would take this trade past its max loss.',
  beyondLastStop: 'This order or a resting entry would fill past the last stop loss, with no stop to close it.',
  // adding a stop to it cannot clear it: a host attaches none to a resting order where `attachedStopOnResting` is
  // not true. `restingNeedsStopAdvice` adds only what the gate admits instead (TEAL-482)
  restingNeedsStop: "This venue can't attach a stop loss to a resting order of this type.",
  unknownSize: 'A position or order size cannot be read. Retry when the data returns.',
  positionsNotLoaded: 'Positions have not loaded. Retry when they have.',
  noPrice: 'There is no price to measure the risk at. Retry when prices return.',
  invalidFeeOrBuffer:
    "The market's taker fee or the safety buffer is invalid. Check the safety buffer in Trading settings.",
  unknownBracket: "A resting entry's stop loss cannot be read, so its risk cannot be measured. Cancel that entry.",
  pastMarket: 'A stop loss on this side is past the market and fires at once. Retry when the position updates.',
  ownStopWrongSide: "Your stop loss is on the wrong side of the entry price, so it doesn't protect this trade.",
};

/** What replaces `REFUSAL_TEXT` where auto stop loss places the stops, for each reason that reads as asking for one. */
const AUTO_STOP_REFUSAL_TEXT: Partial<Record<EnforcedRiskRefusal, string>> = {
  noStop: 'Auto stop loss hasn’t placed this trade’s stop yet. Try again once it’s placed.',
  notFullyStopped: 'Auto stop loss is still covering the rest of the position. Try again once it’s covered.',
  needsAttachedStop:
    'Every stop is sized, and this order can’t carry auto stop loss’s stop. Turn auto stop loss off to manage this order’s stop yourself.',
  restingNeedsStop: 'Auto stop loss can’t attach its stop to this resting order yet.',
};

const describeEntry = ({ side, nativeSize, price }: EnforcedRiskUnknownBracketEntry) =>
  `${side} ${nativeSize} at ${price}`;
const listed = (named: readonly string[]) =>
  named.length === 1 ? named[0] : `${named.slice(0, -1).join(', ')} and ${named[named.length - 1]}`;

/** A market send in flight, or a market row: it fills or fails on its own, and a cancel cannot reach it. */
const inFlight = (source: EntrySource) =>
  'marketFilled' in source ? source.marketFilled && source.trigger === undefined : source.type === OrderType.Market;

/** The order a cause belongs to: a reserved layer carries no id, only its reservation's (as `cancellableEntries`). */
const causeOrderId = (book: EnforcedRiskBook, { source, named }: BeyondCause) =>
  'status' in source ? source.id : (named.orderId ?? book.reservationOf?.(source)?.orderId);

/** A row whose cancel is in flight, or a reserved layer of that order: the trader waits, never cancels again. */
const cancelling = (book: EnforcedRiskBook, cause: BeyondCause) => {
  if ('status' in cause.source) return cause.source.status === OrderStatus.Canceling;
  const orderId = causeOrderId(book, cause);
  return (
    orderId !== undefined && book.orders.some((order) => order.id === orderId && order.status === OrderStatus.Canceling)
  );
};

/**
 * The stop one tick past a resting row's fill that the entry-stop gate admits as an add, if any, judged on the book
 * the host sends while the amend is unanswered (its old stop may still stand): only a proven order-scoped replacement
 * can pass there, as `entryStopAdvice` checks. Advice names an add only after the gate verifies it (TEAL-551 review).
 */
const checkedEntryStopAdd = (
  book: EnforcedRiskBook,
  side: PositionSide,
  { orderId }: EnforcedRiskUnknownBracketEntry,
): number | undefined => {
  // on `(book, book)` the strict path never admits an add to a stopless entry: only a proven replacement can
  if (book.autoStopLoss || !book.entryStopReplacementOf) return undefined;
  const tick = book.ctx.market.precision.price;
  const row = book.orders.find((order) => order.id === orderId && isWorkingOpeningOrder(order, entrySideOf(side)));
  if (!row || validPrice(row.stopLoss) || !validPrice(tick)) return undefined;
  const isLong = side === PositionSide.Long;
  const fill = validPrice(row.extra?.conditionalOrderPrice)
    ? isLong
      ? Math.min(row.price, row.extra.conditionalOrderPrice)
      : Math.max(row.price, row.extra.conditionalOrderPrice)
    : row.price;
  const toStop = isLong ? roundDownToMultiple(fill - tick, tick) : roundUpToMultiple(fill + tick, tick);
  return decideEntryStopAmend(book, book, side, { orderId: row.id, toStop }).kind === 'allow' ? toStop : undefined;
};

/**
 * A truthful warning for a known unbounded book, shared by budget displays and admission messages. With `checkAdds`,
 * a lone resting cause gets the stop the gate admits as an add: with any other cause left, no single add bounds the
 * trade. Stop edits pass false, as their book may not show the edit, and so do the gate's internal probes. Given the
 * entries the trader can cancel now, it never offers to cancel one outside them (TEAL-540).
 */
const unboundedTradeWarning = (
  model: TradeModel,
  book: EnforcedRiskBook,
  side: PositionSide,
  checkAdds = false,
  cancellable?: (entry: EnforcedRiskUnknownBracketEntry) => boolean,
): EnforcedRiskWarning | undefined => {
  if (model.committedLoss !== Infinity || model.unknown) return undefined;
  const causes = (model.beyondCauses ?? []).filter(
    (cause, i, all) => all.findIndex((other) => other.named === cause.named) === i,
  );
  if (causes.length === 0) return undefined;
  const fills = causes.filter((cause) => cause.named.filled).map((cause) => cause.named);
  // a reserved layer names its order, so a translated host can map it and see it beside its row
  const open = causes
    .filter((cause) => !cause.named.filled)
    .map((cause) => {
      const orderId = causeOrderId(book, cause);
      return orderId === undefined || cause.named.orderId !== undefined
        ? cause
        : { ...cause, named: { orderId, ...cause.named } };
    });
  const pending = open
    .filter((cause) => inFlight(cause.source))
    .map((cause): EnforcedRiskUnknownBracketEntry => ({ ...cause.named, pending: true }));
  const leaving = open
    .filter((cause) => !inFlight(cause.source) && cancelling(book, cause))
    .map((cause): EnforcedRiskUnknownBracketEntry => ({ ...cause.named, cancelling: true }));
  const resting = open
    .filter((cause) => !inFlight(cause.source) && !cancelling(book, cause))
    .map((cause) => {
      const addStopAt = checkAdds && causes.length === 1 ? checkedEntryStopAdd(book, side, cause.named) : undefined;
      return addStopAt === undefined ? cause.named : { ...cause.named, addStopAt };
    });
  const plural = (items: readonly unknown[], one: string, many: string) => (items.length === 1 ? one : many);
  const alone = resting.length === causes.length;
  const add =
    resting.length === 1 && validPrice(resting[0].addStopAt) ? `, or add a stop loss at ${resting[0].addStopAt}` : '';
  // a resting entry the trader cannot cancel now (an anonymous reservation) leaves only a stop to offer (TEAL-540)
  const stuck = cancellable !== undefined && resting.some((entry) => !cancellable(entry));
  const stopOnly =
    resting.length === 1 && validPrice(resting[0].addStopAt)
      ? `To protect the trade, add a stop loss at ${resting[0].addStopAt}.`
      : 'To protect the trade, add a readable stop loss for the unprotected size.';
  const auto = book.autoStopLoss === true;
  const sentences = [
    ...(resting.length
      ? [
          `The resting ${plural(resting, 'entry', 'entries')} ${listed(resting.map(describeEntry))} may fill without a stop loss.`,
        ]
      : []),
    ...(pending.length
      ? [
          `The market ${plural(pending, 'order', 'orders')} ${listed(pending.map(describeEntry))} ${plural(pending, 'is', 'are')} still pending and may fill without a stop loss; wait for ${plural(pending, 'its outcome', 'their outcomes')}.`,
        ]
      : []),
    ...(leaving.length
      ? [
          `The ${plural(leaving, 'entry', 'entries')} ${listed(leaving.map(describeEntry))} ${plural(leaving, 'is', 'are')} being cancelled and may fill before the ${plural(leaving, 'cancel lands; wait for it', 'cancels land; wait for them')}.`,
        ]
      : []),
    ...(fills.length
      ? [
          `The ${plural(fills, 'fill', 'fills')} ${listed(fills.map(describeEntry))} may be left without a stop loss. ${auto ? `Auto stop loss covers ${plural(fills, 'it', 'them')} once the position updates.` : 'To protect the trade, add a readable stop loss for the unprotected size.'}`,
        ]
      : []),
    ...(auto && resting.length
      ? [
          stuck
            ? `Auto stop loss covers ${plural(resting, 'it once it fills', 'each one once it fills')}.`
            : `Cancel ${alone ? plural(resting, 'it', 'them') : `the resting ${plural(resting, 'entry', 'entries')}`}, or wait: auto stop loss covers ${plural(resting, 'it once it fills', 'each one once it fills')}.`,
        ]
      : []),
    ...(!auto && resting.length && !stuck
      ? [
          `${alone ? 'To protect the trade, cancel' : 'Cancel'} ${alone ? plural(resting, 'it', 'them') : `the resting ${plural(resting, 'entry', 'entries')}`}${add}.`,
        ]
      : []),
    ...(!auto && stuck && !fills.length ? [stopOnly] : []),
  ];
  const entries = [...resting, ...pending, ...leaving, ...fills];
  return {
    ...riskMessage(
      {
        kind: 'unboundedTrade',
        params: { entries, ...(stuck ? { cancellable: false } : {}), ...(auto ? { autoStop: true } : {}) },
      },
      `${auto ? '' : 'The trade is still unbounded. '}${sentences.join(' ')}`,
    ),
    entries,
  };
};

/**
 * How the named entries unblock the side: a row reports the stop, or an accepted replacement resolves it. Advice
 * offers a replacement only after the gate verifies it and the requested opening; a fill clears once held.
 */
const namedEntriesText = (
  entries: readonly EnforcedRiskUnknownBracketEntry[],
  why: (plural: boolean) => string,
  cancel = true,
): string => {
  const repairable = cancel ? entries.filter((entry) => !entry.filled && validPrice(entry.addStopAt)) : [];
  if (repairable.length > 0) {
    const remaining = entries.filter((entry) => !repairable.includes(entry));
    return [
      ...repairable.map(
        (entry) =>
          `The resting entry ${describeEntry(entry)} has no stop loss this app can read, ${why(false)} Add a stop loss at ${entry.addStopAt}, or cancel it.`,
      ),
      ...(remaining.length > 0 ? [namedEntriesText(remaining, why, cancel)] : []),
    ].join(' ');
  }
  const resting = entries.filter((entry) => !entry.filled).map(describeEntry);
  const fills = entries.filter((entry) => entry.filled).map(describeEntry);
  return [
    ...(resting.length === 0
      ? []
      : [
          `The resting ${resting.length === 1 ? 'entry' : 'entries'} ${listed(resting)} ${resting.length === 1 ? 'has' : 'have'} no stop loss this app can read, ${why(resting.length > 1)}${cancel ? ` Cancel ${resting.length === 1 ? 'it' : 'them'}.` : ''}`,
        ]),
    ...(fills.length === 0
      ? []
      : [
          `The ${fills.length === 1 ? 'fill' : 'fills'} ${listed(fills)}, not in the position yet, ${fills.length === 1 ? 'has' : 'have'} no stop loss this app can read, ${why(fills.length > 1)} Retry when the position updates.`,
        ]),
  ].join(' ');
};

/** The `unknownBracket` text, naming each entry the trader must cancel (or, for a fill, wait out). */
export const unknownBracketMessage = (entries?: readonly EnforcedRiskUnknownBracketEntry[]): string =>
  entries?.length
    ? namedEntriesText(entries, (plural) => `so ${plural ? 'their' : 'its'} risk cannot be measured.`)
    : REFUSAL_TEXT.unknownBracket;

/** The `beyondLastStop` text when unread stops cause it, naming each entry the trader must cancel to clear it. */
export const beyondUnknownMessage = (entries?: readonly EnforcedRiskUnknownBracketEntry[]): string =>
  entries?.length
    ? namedEntriesText(entries, () => 'so an entry may fill after the trade has closed, with no stop to close it.')
    : REFUSAL_TEXT.beyondLastStop;

const refusalMessage = (
  reason: ModelUnknown | EnforcedRiskRefusal,
  entries?: readonly EnforcedRiskUnknownBracketEntry[],
  /** The book's `autoStopLoss`: only the reasons `AUTO_STOP_REFUSAL_TEXT` words read differently. */
  autoStopLoss?: true,
): EnforcedRiskMessage => {
  const autoText = autoStopLoss ? AUTO_STOP_REFUSAL_TEXT[reason] : undefined;
  if (autoText !== undefined) return riskMessage({ kind: 'riskReason', params: { reason, autoStop: true } }, autoText);
  return riskMessage(
    { kind: 'riskReason', params: { reason, ...(entries?.length ? { entries } : {}) } },
    reason === 'unknownBracket'
      ? unknownBracketMessage(entries)
      : reason === 'beyondLastStop'
        ? beyondUnknownMessage(entries)
        : REFUSAL_TEXT[reason],
  );
};

const refusalText = (
  reason: ModelUnknown | EnforcedRiskRefusal,
  entries?: readonly EnforcedRiskUnknownBracketEntry[],
  autoStopLoss?: true,
) => refusalMessage(reason, entries, autoStopLoss).message;

type ClosingDenied = 'taken' | 'resting' | 'noReduceOnly';

/** Sizes summed from a position and a lot multiple, without float noise in the text. */
const sizeText = (size: number) => `${Number(size.toPrecision(12))}`;

/** A whole-position stop at the farthest stop the side already prices at, on the loss side of the market. */
const coveringWholeStop = (book: EnforcedRiskBook, side: PositionSide): Order | undefined => {
  const position = sidePosition(book, side);
  if (book.policy.kind !== 'enforced' || position === null) return undefined;
  const price = modelTrade(book, side, book.policy, position).ridingBracket;
  const reference = book.referencePrice as number;
  if (!validPrice(price) || (side === PositionSide.Long ? price >= reference : price <= reference)) return undefined;
  return {
    id: 'enforced-risk:covering-stop',
    status: OrderStatus.Open,
    symbol: book.ctx.market.symbol,
    type: OrderType.StopLoss,
    side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
    price,
    amount: 0,
    filled: 0,
    remaining: 0,
    reduceOnly: true,
    lastUpdate: 0,
  };
};

/**
 * What a `restingNeedsStop` refusal offers instead, each checked against the same gate on the same book (TEAL-482):
 * the same size as a market order at the reference price, or the part of it that fits; beside sized stops, where new
 * size at the market rides no stop, a whole-position stop at the farthest stop already priced (a reduce-only stop is
 * never gated); otherwise the market order's own refusal. Undefined where the gate admits the market order with a stop
 * the venue refuses on it (`entryStopRefused`): the refusal then stands alone.
 */
const restingNeedsStopAdvice = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
): EnforcedRiskMessage | undefined => {
  const size = sumSizes(candidate.legs);
  const atMarket = (on: EnforcedRiskBook) =>
    decideWithBracket(
      on,
      { ...candidate, legs: [{ price: book.referencePrice as number, nativeSize: size, marketFilled: true }] },
      'cap',
      false,
    );
  /** Of an admitted decision: undefined when all of it fits, else the part that does. */
  const fitting = (decision: Exclude<EnforcedRiskDecision, { kind: 'refuse' }>) =>
    decision.kind === 'cap' ? sizeText(decision.reducingSize + decision.availableSize) : undefined;
  const marketResult = atMarket(book);
  const market = marketResult.decision;
  if (market.kind !== 'refuse') {
    if (book.entryStopRefused?.market && validPrice(marketResult.bracketStop)) return undefined;
    const fits = fitting(market);
    return riskMessage(
      { kind: 'marketAlternative', params: fits === undefined ? {} : { size: fits } },
      fits === undefined
        ? 'Send it as a market order instead.'
        : `Send a market order of ${fits} instead; that size fits within the max loss.`,
    );
  }
  // under auto stop loss the trader is never offered a stop to add
  const stop =
    market.reason === 'needsAttachedStop' && !book.autoStopLoss
      ? coveringWholeStop(book, sideOfOrder(candidate.side))
      : undefined;
  const covered = stop && atMarket({ ...book, orders: [...book.orders, stop] }).decision;
  if (stop && covered && covered.kind !== 'refuse') {
    const fits = fitting(covered);
    const send = fits === undefined ? 'it as a market order' : `a market order of ${fits}`;
    return riskMessage(
      {
        kind: 'marketAlternativeWithStop',
        params: { stopPrice: stop.price, ...(fits === undefined ? {} : { size: fits }) },
      },
      `A market order needs a stop loss for the whole position: add one at ${stop.price}, then send ${send}.`,
    );
  }
  const why =
    marketResult.refusalAdvice === undefined
      ? refusalMessage(market.reason, market.unknownBracketEntries, book.autoStopLoss)
      : riskMessage({ kind: 'checkedAdvice', params: {} }, marketResult.refusalAdvice);
  return riskMessage(
    { kind: 'marketAlternativeRefused', params: { why: why.messageInfo } },
    `A market order would not be sent either. ${why.message}`,
  );
};

const openingRefusalMessage = (
  decision: Extract<EnforcedRiskDecision, { kind: 'cap' | 'refuse' }>,
  closingDenied: ClosingDenied | undefined,
  restingAdvice?: EnforcedRiskMessage,
  blockerAdvice?: EnforcedRiskMessage,
  checkedAdvice?: string,
  holdsPosition = false,
  autoStopLoss?: true,
) => {
  const standard =
    decision.kind === 'cap'
      ? riskMessage(
          { kind: 'openingSizeCap', params: { availableSize: decision.availableSize } },
          `Only ${decision.availableSize} fits within the max loss.`,
        )
      : decision.reason === 'beyondLastStop' && blockerAdvice
        ? blockerAdvice
        : decision.reason === 'restingNeedsStop' && restingAdvice
          ? riskMessage(
              {
                kind: 'restingOrderUnsupported',
                params: { advice: restingAdvice.messageInfo, ...(autoStopLoss ? { autoStop: true } : {}) },
              },
              `${refusalText('restingNeedsStop', undefined, autoStopLoss)} ${restingAdvice.message}`,
            )
          : refusalMessage(decision.reason, decision.unknownBracketEntries, autoStopLoss);
  const checked =
    checkedAdvice === undefined || checkedAdvice === standard.message
      ? standard
      : riskMessage(
          {
            kind: 'checkedAdvice',
            params:
              decision.kind === 'refuse'
                ? {
                    reason: decision.reason,
                    ...(decision.unknownBracketEntries?.length ? { entries: decision.unknownBracketEntries } : {}),
                  }
                : {},
          },
          checkedAdvice,
        );
  const warning = decision.kind === 'refuse' ? decision.warning : undefined;
  const why = warning
    ? riskMessage(
        {
          kind: 'unboundedTrade',
          params: {
            ...(warning.messageInfo?.kind === 'unboundedTrade' ? warning.messageInfo.params : {}),
            entries: warning.entries,
            preceding: checked.messageInfo,
          },
        },
        `${checked.message} ${warning.message}`,
      )
    : checked;
  // refuse mode sends no part of a flip; the close on its own is never refused (R3)
  if (decision.reducingSize > 0) {
    return riskMessage(
      { kind: 'openingRefused', params: { closing: 'flip', why: why.messageInfo } },
      `Not sent: this order would flip the position, and its opening part is refused. ${why.message} A reduce-only close of the existing position goes through.`,
    );
  }
  if (closingDenied === 'taken') {
    return riskMessage(
      { kind: 'openingRefused', params: { closing: 'taken', why: why.messageInfo } },
      `Not sent: orders already working close the position first, so this order would open. ${why.message} A reduce-only close goes through.`,
    );
  }
  if (closingDenied === 'resting') {
    return riskMessage(
      { kind: 'openingRefused', params: { closing: 'resting', why: why.messageInfo } },
      `Not sent: an order that rests and is not reduce-only opens if anything else closes the position first. ${why.message} A reduce-only order goes through.`,
    );
  }
  if (closingDenied === 'noReduceOnly') {
    return riskMessage(
      { kind: 'openingRefused', params: { closing: 'noReduceOnly', why: why.messageInfo } },
      `Not sent: this market takes no reduce-only market order, so this order would open if anything else closes the position first. ${why.message} Closing the position goes through.`,
    );
  }
  // the branches above already name the close that goes through, and a side whose risk is all resting entries has
  // nothing to reduce or close: only a plain refusal over a held position says so (TEAL-629)
  const reduceStillWorks = holdsPosition && decision.kind === 'refuse' && decision.reason === 'overRisked';
  return riskMessage(
    { kind: 'openingRefused', params: { closing: 'none', why: why.messageInfo } },
    checked.message === WAITING_FILL_TEXT || checked.message === WAITING_ORDER_TEXT
      ? `Not sent: ${why.message}`
      : `Not sent. ${why.message}${reduceStillWorks ? ` ${OVER_RISKED_WAY_OUT}` : ''}`,
  );
};

const OVER_RISKED_WAY_OUT = 'Reducing or closing the position still works.';
const WAITING_FILL_TEXT = 'a fill is waiting for the position to update; retry once it does.';
const WAITING_ORDER_TEXT = 'an order is still pending; retry once its outcome arrives.';

/** Check an opening's proposed cancel against the whole gate, including the order's own refusal. */
const checkedOpeningAdvice = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  decision: Extract<EnforcedRiskDecision, { kind: 'cap' | 'refuse' }>,
): { message: string; entries?: readonly EnforcedRiskUnknownBracketEntry[] } | undefined => {
  if (decision.kind !== 'refuse' || !['beyondLastStop', 'unknownBracket'].includes(decision.reason)) return undefined;
  const side = sideOfOrder(candidate.side);
  const position = sidePosition(book, side);
  if (position?.nativeSize === 0) {
    const waiting = (book.extraEntries ?? []).filter(
      (entry) => entry.side === candidate.side && !entry.closeOnly && entry.nativeSize > 0 && entry.stop === null,
    );
    if (waiting.some((entry) => entry.filled)) return { message: WAITING_FILL_TEXT };
    if (waiting.some((entry) => entry.marketFilled && entry.trigger === undefined))
      return { message: WAITING_ORDER_TEXT };
  }
  const entries = decision.unknownBracketEntries ?? [];
  const sources: BeyondCause[] = [
    ...book.orders
      .filter((order) => isWorkingOpeningOrder(order, candidate.side, book.legOf))
      .map((source) => ({
        source,
        named: { orderId: source.id, side: source.side, price: source.price, nativeSize: book.nativeRemaining(source) },
      })),
    ...(book.extraEntries ?? [])
      .filter((entry) => entry.side === candidate.side && !entry.closeOnly)
      .map((source) => ({
        source,
        named: {
          orderId: source.id ?? book.reservationOf?.(source)?.orderId,
          side: source.side,
          price: source.trigger ?? source.price,
          nativeSize: source.nativeSize,
          ...(source.filled ? { filled: true as const } : {}),
        },
      })),
  ];
  const named = sources.filter((cause) => entries.some((entry) => sameEntry(entry, cause.named)));
  const canCancel = (cause: BeyondCause) =>
    cause.named.orderId !== undefined &&
    mayRest(book, cause) &&
    !book.orders.some((order) => order.id === cause.named.orderId && order.status === OrderStatus.Canceling);
  const at = (cancelled: readonly BeyondCause[]) => {
    const resting = cancelled.filter(canCancel);
    const ids = new Set(resting.map((cause) => cause.named.orderId));
    const removed = sources.filter(
      (cause) => canCancel(cause) && (resting.includes(cause) || ids.has(cause.named.orderId)),
    );
    // A cancelled remainder cannot erase possible fills, heard fills or market sends sharing its id.
    return decideWithBracketOnly(withoutCancelledRemainders(book, removed), candidate).decision;
  };
  const passes = (result: EnforcedRiskDecision) => result.kind === 'allow' || result.kind === 'fits';
  const cleared = at(named);
  if (entries.length > 0 && named.every((cause) => cause.named.filled || canCancel(cause)) && passes(cleared)) {
    const checked = [
      ...cancellableEntries(book, side)
        .filter((entry) => named.some((cause) => canCancel(cause) && sameEntry(entry, cause.named)))
        .map((entry) => ({ ...entries.find((own) => !own.filled && sameEntry(own, entry)), ...entry })),
      ...entries.filter((entry) => entry.filled),
    ];
    return { message: refusalText(decision.reason, checked), entries: checked };
  }
  const cancellable = sources.filter(canCancel);
  if (passes(at(cancellable))) {
    const trimmed = minimalCancel(cancellable, new Set(), (excluded) =>
      passes(at(cancellable.filter((cause) => excluded.has(cause.source)))),
    );
    const cancel = trimmed
      .map((cause) => cause.named)
      .filter((entry, i, all) => all.findIndex((other) => sameEntry(entry, other)) === i);
    return {
      message: `Cancel the resting ${cancel.length === 1 ? 'entry' : 'entries'} ${listed(cancel.map(describeEntry))}, then retry this order.`,
      entries: cancel,
    };
  }
  if (entries.length === 0) return undefined;
  const withoutAll = decideWithBracketOnly(withoutEntries(book, sources), candidate).decision;
  const own =
    withoutAll.kind === 'cap'
      ? `Only ${withoutAll.availableSize} fits within the max loss.`
      : withoutAll.kind === 'refuse'
        ? refusalText(withoutAll.reason, undefined, book.autoStopLoss)
        : '';
  const cause = namedEntriesText(
    entries,
    (plural) =>
      decision.reason === 'unknownBracket'
        ? `so ${plural ? 'their' : 'its'} risk cannot be measured.`
        : 'so an entry may fill after the trade has closed, with no stop to close it.',
    false,
  );
  const pending = named.some((entry) => !entry.named.filled && !canCancel(entry))
    ? ' An order update is pending; retry once it arrives.'
    : '';
  return { message: `${own} ${cause}${pending}`.trim() };
};

/** Why a one-way order gets less closing credit than the position offers, for its message. */
const closingDeniedOf = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  reducingSize: number,
): ClosingDenied | undefined => {
  const asMarket = {
    ...candidate,
    legs: candidate.legs.map(({ trigger: _t, ...leg }) => ({ ...leg, marketFilled: true })),
  };
  const offered = classifyExposure(asMarket, book.positions, book.ctx.market, { reduceOnlyMarket: true });
  if (offered.reducingSize <= reducingSize) return undefined;
  if (!candidate.legs.every((leg) => leg.marketFilled && leg.trigger === undefined)) return 'resting';
  return book.reduceOnlyMarket === true ? 'taken' : 'noReduceOnly';
};

/** A one-way reduce-only part or close path that executes at once takes closing credit until released. */
const reducingReserve = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate, credited: boolean) => {
  if (isHedged(book.positions)) return {};
  if (credited) return { reserve: 'close' as const };
  // a resting reduce-only order executes only once price reaches it, like any stop or take profit
  const reference = book.referencePrice;
  const atOnce = (leg: EnforcedRiskLeg) =>
    leg.trigger === undefined &&
    (leg.marketFilled ||
      !validPrice(reference) ||
      (candidate.side === OrderSide.Buy ? leg.price >= reference : leg.price <= reference));
  return candidate.legs.every(atOnce) ? { reserve: 'close' as const } : {};
};

/**
 * The orders a governed admission sends: the reducing part (reduce-only, or the candidate as it is where
 * it is already reducing), then the admitted opening part, plain, priced at `bracketStop`.
 */
const sendsOf = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  decision: EnforcedRiskDecision,
  opening: number,
  bracketStop: number | null | undefined,
): EnforcedRiskSend[] => {
  const total = sumSizes(candidate.legs);
  if (decision.kind === 'allow' && decision.why !== 'reducing') {
    return [{ nativeSize: total, reduceOnly: Boolean(candidate.reduceOnly || candidate.closesPosition) }];
  }
  if (candidate.reduceOnly || candidate.closesPosition) {
    return [{ nativeSize: total, reduceOnly: true, ...reducingReserve(book, candidate, false) }];
  }
  const hedged = isHedged(book.positions);
  const closesLeg = candidate.positionSide !== undefined && candidate.positionSide !== sideOfOrder(candidate.side);
  // hedge mode: on the leg it closes it cannot open the other one, so it goes as it is
  if (hedged && closesLeg) return [{ nativeSize: total, reduceOnly: false }];
  const reducing = decision.kind === 'allow' ? total : decision.reducingSize;
  return [
    ...(reducing > 0 ? [{ nativeSize: reducing, reduceOnly: true, ...reducingReserve(book, candidate, true) }] : []),
    ...(opening > 0
      ? [
          {
            nativeSize: opening,
            reduceOnly: false,
            reserve: 'send' as const,
            ...(validPrice(bracketStop) || bracketStop === null ? { bracketStop } : {}),
          },
        ]
      : []),
  ];
};

/** Identify flat-book blockers independently of the verified cancellation list; advice never changes admission. */
const openingBlockerAdvice = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  mode: EnforcedRiskGateMode,
  hasCancellationMetadata: boolean,
): { message: EnforcedRiskMessage; cancel?: readonly EnforcedRiskUnknownBracketEntry[]; repair?: true } | undefined => {
  if (book.policy.kind !== 'enforced') return undefined;
  const side = sideOfOrder(candidate.side);
  const position = sidePosition(book, side);
  if (position === null || position.nativeSize > 0) return undefined;
  let model = modelTrade(book, side, book.policy, position);
  if (
    model.stopState === 'none' &&
    validPrice(candidate.attachedStop) &&
    !model.unknown &&
    !Number.isFinite(model.committedLoss)
  ) {
    model = modelTrade(book, side, book.policy, position, { attachedStop: candidate.attachedStop });
  }
  const blockers = (model.beyondCauses ?? []).filter(
    (cause) => !cause.filled && (cause.bracketUnread === true || (cause.stop !== null && !validPrice(cause.stop))),
  );
  if (blockers.length === 0) {
    const entries = model.beyondUnknownEntries;
    if (hasCancellationMetadata || !entries?.some((entry) => !entry.filled)) return undefined;
    return {
      message: riskMessage(
        { kind: 'openingUnreadBlockers', params: { entries } },
        `${REFUSAL_TEXT.beyondLastStop} Blocking entries with no readable stop loss: ${listed(entries.map(describeEntry))}.`,
      ),
    };
  }
  const admits = (projected: EnforcedRiskBook) =>
    canSendOpening(decideWithBracketOnly(projected, candidate, mode).decision, mode);
  const cancellable = cancellableEntries(book, side);
  // Only an order the trader can name: an anonymous reservation has nothing to cancel yet (review K).
  const toCancel = blockers.filter(
    (cause) =>
      cause.named.orderId !== undefined &&
      mayRest(book, cause) &&
      cancellable.some((entry) => sameEntry(entry, cause.named)),
  );
  const named = toCancel.map((cause) => cause.named);
  const stops = book.entryStopReplacementOf ? entryStopAdvice(book, side, named, candidate) : named;
  const repairs: readonly EnforcedRiskUnknownBracketEntry[] = stops.map((entry) => {
    if (!validPrice(entry.addStopAt)) return entry;
    const projected = projectEntryStopReplacement(book, book, side, {
      orderId: entry.orderId,
      toStop: entry.addStopAt as number,
    });
    if (projected && admits(projected)) return entry;
    const { addStopAt: _stop, ...unrepaired } = entry;
    return unrepaired;
  });
  if (toCancel.length > 0) {
    const projected = withoutCancelledRemainders(book, toCancel);
    if (admits(projected)) {
      const cancel = book.autoStopLoss ? named : repairs;
      return { message: refusalMessage('beyondLastStop', cancel), cancel };
    }
  }
  const repair = repairs.find((entry) => validPrice(entry.addStopAt));
  if (repair && !book.autoStopLoss) {
    return {
      message: riskMessage(
        { kind: 'openingEntryStopRepair', params: { entry: repair, stopPrice: repair.addStopAt as number } },
        `The entry ${describeEntry(repair)} has no stop loss this app can read. Add a stop loss at ${repair.addStopAt} to it.`,
      ),
      repair: true,
    };
  }
  const entries = listed(blockers.map((cause) => describeEntry(cause.named)));
  return {
    message: riskMessage(
      { kind: 'openingUnreadBlockers', params: { entries: blockers.map((cause) => cause.named) } },
      `${REFUSAL_TEXT.beyondLastStop} Blocking entries with no readable stop loss: ${entries}.`,
    ),
    ...(repair && { repair: true as const }),
  };
};

/**
 * What a primitive sends (§5.3). Every opening entry point gates in `cap` (Sam, 2026-12-11, superseding the
 * per-source routing of TEAL-462/TEAL-471): a UI click, hotkey, module, custom or hotkey script, the Agent
 * executor (`HostBindings.admitOpeningOrders`). An order too big for the max loss is sized down to the largest
 * size that fits and refused only when that is zero; the host reports requested size, sent size and why, so a
 * program is never sized down silently. `refuse` is for re-checks that must not cap twice (a ladder's rounded
 * rungs, a confirm card's pinned sizes). A one-way closer's credited part goes reduce-only, so another close
 * reaching the venue first can never make it open; a capped flip whose opening part does not fit at all still
 * sends that part, which always goes through (R3). A refused flip sends nothing, and its message says a
 * reduce-only close would go through.
 */
export const enforceOpeningRisk = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  mode: EnforcedRiskGateMode,
): EnforcedRiskOutcome => {
  const result = decideWithBracket(book, candidate, mode);
  const { decision, bracketStop } = result;
  const sent = (opening: number, capped: boolean): EnforcedRiskOutcome => {
    const sends = sendsOf(book, candidate, decision, opening, bracketStop);
    return {
      send: true,
      nativeSize: sends.reduce((total, part) => total + part.nativeSize, 0),
      capped,
      decision,
      sends,
    };
  };
  if (decision.kind === 'allow') return sent(0, false);
  if (decision.kind === 'fits') return sent(decision.openingSize, false);
  const refused = () => ({
    send: false as const,
    decision,
    ...openingRefusalMessage(
      decision,
      closingDeniedOf(book, candidate, decision.reducingSize),
      decision.kind === 'refuse' && decision.reason === 'restingNeedsStop'
        ? restingNeedsStopAdvice(book, candidate)
        : undefined,
      'blockerAdvice' in result ? result.blockerAdvice : undefined,
      'refusalAdvice' in result ? result.refusalAdvice : undefined,
      holdsPositionOn(book, classifyExposure(candidate, book.positions, book.ctx.market).openingSide),
      book.autoStopLoss,
    ),
  });
  if (mode === 'refuse') return refused();
  const opening = decision.kind === 'cap' ? decision.availableSize : 0;
  return decision.reducingSize + opening > 0 ? sent(opening, true) : refused();
};

export interface EnforcedRiskBudget {
  readonly side: PositionSide;
  readonly stopState: EnforcedRiskStopState;
  /** Infinity while the trade is unbounded (no stop, or part of it unstopped). */
  readonly committedLoss: number;
  readonly maxLoss: number;
  readonly remaining: number;
  /** > 0 when over-risked. */
  readonly overBy: number;
  /** What resting entries add to the committed loss if they fill. */
  readonly restingEntriesRisk: number;
  readonly entriesBeyondLastStop: number;
  readonly slices: readonly EnforcedRiskStopSlice[];
  /** Present when named entries leave the trade unbounded; hosts show this beside the budget. */
  readonly warning?: EnforcedRiskWarning;
  /** The largest new opening order at `assumedFill`, when one was given and the policy is enforced. */
  readonly availableSize?: number;
  /**
   * Set with `availableSize`. True when even the billion-lot probe fits: `availableSize` is then
   * the probe's size, a verified lower bound, and larger orders may fit too.
   */
  readonly availableSizeIsLowerBound?: boolean;
}

/**
 * The over-risked state and everything a UI renders for one trade (§6, §9.2). Null when the
 * mode does not govern the account, the market is not enforced, or the inputs are not ready.
 */
export const readEnforcedRiskBudget = (
  book: EnforcedRiskBook,
  side: PositionSide,
  assumedFill?: Omit<EnforcedRiskLeg, 'nativeSize'>,
  /** Auto stop loss keeps the side's stop: the available size is the one `autoStopOpening` sends (TEAL-621). */
  autoStop?: Omit<EnforcedRiskAutoStopOptions, 'candidateLegs'>,
): EnforcedRiskBudget | null => {
  const { policy, ctx } = book;
  if (policy.kind !== 'enforced' || ctx.market.isSpot || ctx.market.option) return null;
  if (!book.positionsLoaded || !validPrice(book.referencePrice) || !conversionReady(ctx)) return null;
  if (!costsReady(ctx, policy)) return null;
  const position = sidePosition(book, side);
  if (position === null) return null;
  const model = modelTrade(book, side, policy, position);
  if (model.unknown) return null;
  const withoutEntries = modelTrade(book, side, policy, position, { withoutWorkingEntries: true });
  const committedLoss = listedCommittedLoss(book, side, policy, position, model);
  const bounded = Number.isFinite(committedLoss);
  let available: Pick<EnforcedRiskBudget, 'availableSize' | 'availableSizeIsLowerBound'> = {};
  if (assumedFill && validPrice(assumedFill.price)) {
    const probe = (book.lotStep ?? 1) * 1e9;
    const leg = { ...assumedFill, nativeSize: probe };
    if (autoStop) {
      const auto = autoStopOpening(book, side, [leg], autoStop);
      available = {
        availableSize: auto.kind === 'price' ? auto.sentSize : 0,
        availableSizeIsLowerBound: auto.kind === 'price' && auto.sentSize >= probe,
      };
    } else {
      const { decision } = decideWithBracket(
        book,
        { side: entrySideOf(side), legs: [leg], positionSide: side },
        'cap',
        false,
      );
      available = {
        availableSize: decision.kind === 'cap' ? decision.availableSize : decision.kind === 'fits' ? probe : 0,
        availableSizeIsLowerBound: decision.kind === 'fits',
      };
    }
  }
  return {
    side,
    stopState: model.stopState,
    committedLoss,
    maxLoss: model.maxLoss,
    remaining: model.maxLoss - committedLoss,
    overBy: bounded ? Math.max(0, committedLoss - model.maxLoss) : 0,
    restingEntriesRisk:
      bounded && Number.isFinite(withoutEntries.committedLoss)
        ? committedLoss === model.committedLoss
          ? committedLoss - withoutEntries.committedLoss
          : Math.max(0, committedLoss - withoutEntries.committedLoss)
        : 0,
    // bounded in every listed world, no entry fills past the last stop in any
    entriesBeyondLastStop: bounded ? 0 : model.entriesBeyondLastStop,
    slices: model.slices,
    ...(bounded ? {} : { warning: unboundedTradeWarning(model, book, side, true) }),
    ...available,
  };
};

/** The book with one stop row at new terms; undefined where it cannot be shown so (no such row, or sized to nothing). */
const withStopAt = (
  book: EnforcedRiskBook,
  {
    orderId,
    price,
    nativeSize,
  }: { readonly orderId: string; readonly price: number; readonly nativeSize?: EnforcedRiskStopSize },
): EnforcedRiskBook | undefined => {
  const original = book.orders.find((order) => order.id === orderId);
  if (!original || (typeof nativeSize === 'number' && !(nativeSize > 0))) return undefined;
  const moved: Order = {
    ...original,
    price,
    ...(nativeSize === 'whole'
      ? { amount: 0 }
      : typeof nativeSize === 'number'
        ? { close: false, amount: nativeSize }
        : {}),
  };
  return {
    ...book,
    orders: book.orders.map((order) => (order === original ? moved : order)),
    nativeRemaining: (order) =>
      order !== moved
        ? book.nativeRemaining(order)
        : typeof nativeSize === 'number'
          ? nativeSize
          : book.nativeRemaining(original),
  };
};

/**
 * The committed loss the gate's decisions act on (TEAL-525). Where the strict walk reads the trade over the max loss
 * or unbounded, the decisions consult the venue's listed worlds (`exactVenueWorlds`, TEAL-491), so the reading does
 * too: their worst, where listed and below the strict reading. Otherwise, or outside the listing's scope, the strict.
 * The budget reads it, and an over-risked refusal needs it over the max loss: no refusal says the trade is already
 * over while the budget reads it within.
 */
const listedCommittedLoss = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  model: TradeModel,
  override?: { readonly orderId: string; readonly price: number; readonly nativeSize?: EnforcedRiskStopSize },
): number => {
  if (model.committedLoss <= model.maxLoss + LOSS_EPSILON) return model.committedLoss;
  // the book as it stands once the edit lands, as the budget will read it: the listing declines an override past the
  // market, though it lists that stop in place (PR #4291 round 7)
  const landed = override === undefined ? book : withStopAt(book, override);
  if (landed === undefined) return model.committedLoss;
  const exact = exactVenueWorlds(landed, side, policy, position);
  if (exact === undefined || exact.worlds.length === 0) return model.committedLoss;
  const worst = Math.max(...exact.worlds.map((world) => world.loss));
  return worst < model.committedLoss ? worst : model.committedLoss;
};

/**
 * The trade's venue floor as the book stands (`TradeModel.venueFloor`): a lower bound on the venue's worst loss over
 * every world the gate models, Infinity where it is surely unbounded and -Infinity where the walk prices no such world.
 * Null where the trade cannot be modelled.
 */
export const readEnforcedRiskVenueFloor = (book: EnforcedRiskBook, side: PositionSide): number | null => {
  const { policy, ctx } = book;
  if (policy.kind !== 'enforced' || !book.positionsLoaded || !validPrice(book.referencePrice)) return null;
  if (!conversionReady(ctx) || !costsReady(ctx, policy)) return null;
  const position = sidePosition(book, side);
  if (position === null) return null;
  const model = modelTrade(book, side, policy, position);
  return model.unknown ? null : model.venueFloor;
};

/**
 * Partially stopped, R5 applies to the stopped part: the slices its stops close (§5.5). Unbounded through tied prices
 * the walk does not price, term worlds that exceed the search without a bound, or position stops a flat may cancel
 * first (TEAL-575, reviews A and B of #4302), nothing is: Infinity.
 */
const stoppedLoss = (model: TradeModel) =>
  Number.isFinite(model.committedLoss) || model.worldsUnpriced || model.flatDroppedStops
    ? model.committedLoss
    : model.slices.reduce((total, s) => total + s.loss, 0);

/**
 * What an edit is held to besides the max loss: the venue's loss before it, never more than its floor (round 5: the
 * committed loss may read the venue high, and an edit within it may raise the venue). Where the venue is surely
 * unbounded before, `unbounded`. Unpriced term worlds or ties bound nothing (review B B2), nor a reading that
 * cannot find or read the edited stop.
 */
const boundBefore = (model: TradeModel, unbounded: number) =>
  // a stop the walk cannot find or read before is no part of the floor's world; a stop-limit left on the wrong side
  // protects nothing there, so the walk without it is that world (TEAL-493)
  model.worldsUnpriced || !(model.overrideStopPriced || model.overrideStopProtectsNothing)
    ? -Infinity
    : model.venueFloor === Infinity
      ? unbounded
      : Math.min(model.venueFloor, model.committedLoss);

/**
 * A trigger for `stopOrderId` that keeps committed loss within the max loss (§5.6, row 19): a
 * bisection over the forward function, rounded toward the market to the price tick. It is the
 * farthest fitting tick wherever loss grows monotonically with distance; where it does not, it
 * is a fitting tick, never one past the max loss. Null when no price on the stop's side of the
 * market fits, or the walk cannot price that stop. `nativeSize` prices the stop at a size it is being
 * edited to, rather than the book's.
 */
export const maxLossStopPrice = (
  book: EnforcedRiskBook,
  side: PositionSide,
  stopOrderId: string,
  nativeSize?: EnforcedRiskStopSize,
): number | null => {
  const { policy } = book;
  if (policy.kind !== 'enforced' || !validPrice(book.referencePrice) || !conversionReady(book.ctx)) return null;
  if (!costsReady(book.ctx, policy)) return null;
  const position = sidePosition(book, side);
  if (position === null) return null;
  const tick = book.ctx.market.precision.price;
  const reference = book.referencePrice;
  const isLong = side === PositionSide.Long;
  // the override replaces the book's copy of the stop's price, whichever price that copy holds
  const fitsAt = (price: number) => {
    const model = modelTrade(book, side, policy, position, {
      stopOverride: { orderId: stopOrderId, price, nativeSize },
    });
    return !model.unknown && model.overrideStopPriced && stoppedLoss(model) <= model.maxLoss + LOSS_EPSILON;
  };
  const near = firstTickPast(reference, tick, isLong);
  // rounded toward the market, so the far bound is itself a tick
  const far = isLong ? tick : roundDownToMultiple(reference * 100, tick);
  return searchStopTick(near, far, tick, isLong, fitsAt);
};

/** The first tick strictly on the stop's side of `price`, whether or not `price` is on a tick. */
const firstTickPast = (price: number, tick: number, isLong: boolean) => {
  const nearestLong = roundDownToMultiple(price, tick);
  const nearestShort = roundUpToMultiple(price, tick);
  return isLong
    ? nearestLong < price
      ? nearestLong
      : roundToNearestMultiple(nearestLong - tick, tick)
    : nearestShort > price
      ? nearestShort
      : roundToNearestMultiple(nearestShort + tick, tick);
};

/**
 * The farthest tick from `near` toward `far` where `fitsAt` holds, by bisection: exactly that wherever the fit is
 * monotonic in distance, otherwise a fitting tick, never one that does not fit. Null when `near` does not fit.
 */
const searchStopTick = (
  nearBound: number,
  farBound: number,
  tick: number,
  isLong: boolean,
  fitsAt: (price: number) => boolean,
  /** The answer is expected next to `near` (a size just maximised): gallop out from it instead of in from `far`. */
  fromNear = false,
): number | null => {
  let near = nearBound;
  let far = farBound;
  if (!(near > 0) || !fitsAt(near)) return null;
  if (fromNear) {
    // whole ticks out from `near`, doubling, until one does not fit; then bisect between the last fit and it
    const ticksToFar = Math.round(Math.abs(far - near) / tick);
    const at = (ticks: number) =>
      roundToNearestMultiple(isLong ? nearBound - ticks * tick : nearBound + ticks * tick, tick);
    let fit = 0;
    let fail = -1;
    for (let step = 1; fail < 0; step *= 2) {
      const ticks = Math.min(fit + step, ticksToFar);
      if (fitsAt(at(ticks))) {
        fit = ticks;
        if (ticks === ticksToFar) return at(ticks);
      } else fail = ticks;
    }
    while (fail - fit > 1) {
      const mid = Math.floor((fit + fail) / 2);
      if (fitsAt(at(mid))) fit = mid;
      else fail = mid;
    }
    return at(fit);
  }
  if (fitsAt(far)) return far;
  for (let i = 0; i < 100 && Math.abs(near - far) > tick / 10; i++) {
    const mid = (near + far) / 2;
    if (fitsAt(mid)) near = mid;
    else far = mid;
  }
  let price = isLong ? roundUpToMultiple(near, tick) : roundDownToMultiple(near, tick);
  if (!fitsAt(price)) price = isLong ? roundUpToMultiple(price + tick, tick) : roundDownToMultiple(price - tick, tick);
  if (!fitsAt(price)) return null;
  // rounding toward the market can step past the farthest fitting tick: take it when it fits too
  const farther = roundToNearestMultiple(isLong ? price - tick : price + tick, tick);
  return farther > 0 && fitsAt(farther) ? farther : price;
};

/** The order id `autoStopPrice` gives the whole-position stop it walks when the side has none of its own yet. */
export const AUTO_STOP_ORDER_ID = 'enforced-risk-auto-stop';

/** How far short of liquidation the auto stop stays, in basis points of the liquidation price. */
export const DEFAULT_AUTO_STOP_LIQUIDATION_BUFFER_BPS = 50;

export interface EnforcedRiskAutoStopOptions {
  /** The side's whole-position stop auto stop loss already keeps, walked at each searched price in place of its own. */
  readonly stopOrderId?: string;
  /** Opening legs about to be sent, each carrying the auto stop as its own: tighten before adding risk. */
  readonly candidateLegs?: readonly EnforcedRiskLeg[];
  /**
   * The order `candidateLegs` belong to, as the gate reads it: a one-way order on the other side closes before it
   * opens (TEAL-621). Absent, a plain opening on the side.
   */
  readonly candidate?: Omit<EnforcedRiskCandidate, 'legs' | 'attachedStop' | 'ownStop'>;
  /** The side's liquidation price, when the venue reports one: the stop stays short of it. */
  readonly liquidationPrice?: number;
  readonly liquidationBufferBps?: number;
  /**
   * Which loss-side stops auto stop loss owns, besides `stopOrderId` (its tag, TEAL-645). Every other stop is the
   * trader's, never moved, and walked at its own trigger and size. Omitted, every loss-side stop is owned.
   */
  readonly ownsStop?: (order: Order) => boolean;
  /** Which working entries carry the price as their own stop; the rest keep their own bracket. Omitted, every one. */
  readonly ownsEntryBracket?: (entry: Order | EnforcedRiskWorkingEntry) => boolean;
}

export type EnforcedRiskAutoStop =
  | {
      readonly kind: 'price';
      readonly price: number;
      /** The max-loss price lay at or past liquidation, so the stop sits short of it and loses less than the max. */
      readonly clampedByLiquidation: boolean;
      /**
       * The max-loss price lay past the venue band (`AUTO_STOP_MAX_ADVERSE_MOVE_BPS`, or the book's nearer
       * `autoStopMaxAdverseMoveBps`), so the stop sits at its edge (or, with an entry resting past the band, one tick
       * past the deepest entry) and loses less than the max. Present only when true; `clampedByLiquidation` is then
       * false.
       */
      readonly clampedByVenueBand?: true;
    }
  | {
      readonly kind: 'none';
      /**
       * `notEnforced`: the mode does not govern this market. `flat`: no position and no entry, so no stop is needed.
       * `unknown`: the book cannot be modelled. `pastMaxLoss`: the trade without `candidateLegs` (the position and its
       * working entries) already has no stop within its max loss, so no new size can fit. `noFit`: the trade alone
       * has one, but not with `candidateLegs` added: the order is too big. `liquidation`: only a stop at or past
       * liquidation would cover every entry. `stopLimit`: the side holds a stop-limit the host cannot move, and a market
       * stop in its place would fit; the trader cancels it and auto stop loss places that stop (TEAL-614). A side no
       * stop fits reports `pastMaxLoss` or `noFit` whatever stop it holds.
       */
      readonly reason: 'notEnforced' | 'flat' | 'unknown' | 'pastMaxLoss' | 'noFit' | 'liquidation' | 'stopLimit';
      /**
       * Why no stop fits, on `noFit` and `pastMaxLoss` (TEAL-736), where the bound is what binds: even with every stop
       * and entry bracket on the side at the nearest tick the trade loses more than the max. Absent otherwise.
       */
      readonly blockedBy?: EnforcedRiskAutoStopBlock;
    };

/**
 * What keeps the stop from sitting nearer, where even its nearest tick loses more than the max: one tick past the
 * market (`market`), or past the deepest entry on the side (`entry`: a resting entry or the order's own leg), since a
 * stop fires on a touch before an entry at its price fills. `price` is that market or entry price.
 */
export interface EnforcedRiskAutoStopBlock {
  readonly kind: 'market' | 'entry';
  readonly price: number;
}

/** A search's `noFit`, with the nearest tick a stop could sit at, where even that failed. Never returned. */
interface NoFitAt {
  readonly kind: 'none';
  readonly reason: 'noFit';
  /** Absent where the binding floor itself rounds to no price: there is no tick to refuse at. */
  readonly nearest?: number;
  readonly minStopDistancePct?: number;
  readonly blockedBy?: EnforcedRiskAutoStopBlock;
}

/**
 * Auto stop loss's one stop price for a side (TEAL-517): the farthest tick where the trade loses no more than its max
 * loss in the world auto stop loss keeps, with the position and every working entry on the side (and `candidateLegs`)
 * filling, the side's whole-position stop at that price and every entry carrying that price as its own stop. It is
 * `maxLossStopPrice`'s search over the same forward function, started past the deepest entry (a stop fires on a
 * touch, before an entry at its price fills) rather than at the market. Flat with entries, the price is the one each
 * entry carries. The max loss is the book's, so a host passes `frozenMaxLoss` to hold it from trade open. With
 * `candidateLegs` each price is the gate's own decision on `autoStopBook` (TEAL-621), so the gate sends what fits here,
 * and where the gate refuses for a reason no size changes, that refusal is returned (`refused`).
 */
export const autoStopPrice = (
  book: EnforcedRiskBook,
  side: PositionSide,
  options: EnforcedRiskAutoStopOptions = {},
): EnforcedRiskAutoStop | EnforcedRiskAutoStopRefused => {
  const asMarket = ownedStopLimitsAsMarket(book, side, options);
  if (asMarket) {
    const answer = autoStopPrice(asMarket.book, side, asMarket.options);
    return answer.kind === 'price' ? STOP_LIMIT : answer;
  }
  return withNoFitReason(book, side, options, searchAutoStop(book, side, options));
};

/**
 * A `noFit` search names whose it is (TEAL-608): the trade's own (`pastMaxLoss`) when the side has no stop within its
 * max loss even without the order, else the order's. One more search, run only when the order did not fit. The gate
 * refusing an order because the trade is over its max loss, or has no stop yet, is checked the same way (TEAL-621).
 */
const TRADE_ROOM_REFUSALS = new Set<EnforcedRiskRefusal>([
  'overRisked',
  'noStop',
  'notFullyStopped',
  'needsAttachedStop',
]);

const withNoFitReason = <R extends EnforcedRiskAutoStop | EnforcedRiskAutoStopRefused>(
  book: EnforcedRiskBook,
  side: PositionSide,
  options: EnforcedRiskAutoStopOptions,
  result: R,
): R | Extract<EnforcedRiskAutoStop, { kind: 'none' }> => {
  const ownRoom =
    (result.kind === 'none' && result.reason === 'noFit') ||
    (result.kind === 'refused' && TRADE_ROOM_REFUSALS.has(result.reason));
  // a search's `nearest` and binding floor stay inside the core
  const blockOf = (of: EnforcedRiskAutoStop | EnforcedRiskAutoStopRefused) =>
    of.kind === 'none' && of.blockedBy ? { blockedBy: of.blockedBy } : {};
  const bare = (): R =>
    result.kind === 'none'
      ? ({ kind: 'none', reason: result.reason, ...blockOf(result) } as R)
      : result.kind === 'refused'
        ? ({ kind: 'refused', price: result.price, reason: result.reason } as R)
        : result;
  if (!ownRoom) return bare();
  if ((options.candidateLegs ?? []).length === 0) return { kind: 'none', reason: 'pastMaxLoss', ...blockOf(result) };
  // whether the trade alone has room, not where its stop is: its nearest tick settles it
  const alone = searchAutoStop(book, side, { ...options, candidateLegs: undefined }, true);
  return alone.kind === 'none' && alone.reason === 'noFit'
    ? { kind: 'none', reason: 'pastMaxLoss', ...blockOf(alone) }
    : bare();
};

/** `autoStopPrice`'s search, whose every failure to fit is `noFit`: the reason is named by `withNoFitReason`. */
const searchAutoStop = (
  book: EnforcedRiskBook,
  side: PositionSide,
  options: EnforcedRiskAutoStopOptions,
  /**
   * Whether any stop fits, not where the farthest one is: only the nearest tick is tried, so a `price` answer is that
   * tick. Where the fit is monotonic in distance it answers `price` exactly when the full search does.
   */
  nearestOnly = false,
  /** The farthest stop is expected next to the nearest tick (a size just maximised), so the search starts there. */
  fromNear = false,
  applyAddFloor = true,
): EnforcedRiskAutoStop | EnforcedRiskAutoStopRefused => {
  const none = (reason: Extract<EnforcedRiskAutoStop, { kind: 'none' }>['reason']): EnforcedRiskAutoStop => ({
    kind: 'none',
    reason,
  });
  const { policy, ctx } = book;
  if (policy.kind !== 'enforced' || ctx.market.isSpot || ctx.market.option) return none('notEnforced');
  if (!book.positionsLoaded || !validPrice(book.referencePrice) || !conversionReady(ctx)) return none('unknown');
  if (!costsReady(ctx, policy)) return none('unknown');
  const position = sidePosition(book, side);
  const tick = ctx.market.precision.price;
  if (position === null || !validPrice(tick)) return none('unknown');
  const reference = book.referencePrice;
  const isLong = side === PositionSide.Long;
  const entrySide = entrySideOf(side);
  const legs = options.candidateLegs ?? [];
  // every price an entry on the side may fill or activate at
  const entryPrices: number[] = [];
  for (const order of book.orders) {
    if (!isWorkingOpeningOrder(order, entrySide, book.legOf) || book.nativeRemaining(order) === 0) continue;
    entryPrices.push(order.price);
    const limit = order.extra?.conditionalOrderPrice;
    if (order.type !== OrderType.Limit && order.type !== OrderType.Market && validPrice(limit)) entryPrices.push(limit);
  }
  for (const entry of book.extraEntries ?? []) {
    if (entry.side !== entrySide || entry.closeOnly || entry.nativeSize === 0) continue;
    entryPrices.push(entry.price, ...(entry.trigger === undefined ? [] : [entry.trigger]));
  }
  for (const leg of legs) entryPrices.push(leg.price, ...(leg.trigger === undefined ? [] : [leg.trigger]));
  if (position.nativeSize <= 0 && entryPrices.length === 0) return none('flat');
  if (entryPrices.some((price) => !validPrice(price))) return none('unknown');
  const deepest = entryPrices.reduce(
    (deep, price) => (isLong ? Math.min(deep, price) : Math.max(deep, price)),
    reference,
  );
  const open = position.nativeSize > 0;
  // An opening is priced by the gate's own decision on the book the gate reads once the host has tightened the side's
  // stops (`autoStopBook`, TEAL-621): its exposure split, each entry's real, unread or recorded bracket, its exact
  // rounding. A second pricing could return a size the gate then caps or refuses. With no order, the walk prices the
  // world the maintainer keeps: one whole stop at the price, every entry's bracket there.
  const candidate: EnforcedRiskCandidate | undefined =
    legs.length > 0 ? { side: entrySide, ...options.candidate, legs } : undefined;
  if (candidate) {
    const exposure = exposureOf(book, candidate);
    // an order that only closes needs no stop of its own: it is not priced (the gate sends it)
    if (!exposure.unknown && !(exposure.openingSize > 0)) return none('flat');
  }
  const decisions = new Map<number, EnforcedRiskDecision>();
  const unknownAt = new Set<number>();
  const fitsWith = (price: number, owners: EnforcedRiskAutoStopOptions) => {
    if (candidate) {
      const { decision } = decideWithBracketOnly(
        autoStopBook(book, side, price, owners),
        { ...candidate, attachedStop: price },
        'cap',
        true,
      );
      return { fits: decision.kind === 'allow' || decision.kind === 'fits', decision, unknown: false };
    }
    const held = autoStopHeld(book, side, price, options.stopOrderId, open, owners.ownsStop);
    const model = modelTrade(held, side, policy, position, {
      entryBracketsAt: price,
      ...(owners.ownsEntryBracket ? { entryBracketsFor: owners.ownsEntryBracket } : {}),
    });
    const fits =
      coversEveryEntry(model) &&
      Number.isFinite(model.committedLoss) &&
      model.committedLoss <= model.maxLoss + LOSS_EPSILON;
    return { fits, decision: undefined, unknown: Boolean(model.unknown) };
  };
  const fitsAt = (price: number) => {
    const { fits, decision, unknown } = fitsWith(price, options);
    if (decision) decisions.set(price, decision);
    if (unknown) unknownAt.add(price);
    return fits;
  };
  // The bound is named only where it is what binds (reviews of NX #11708 and #4348): with every stop and every entry
  // bracket on the side at the nearest tick, the trader's and the ones the tighten cannot move (a partly filled or
  // unread entry) too, it still loses more than the max. Where that fits, it is a stop or bracket left where it rests
  // that binds, and moving or cancelling an entry for its price is no fix.
  const fitsWithEveryBracket = (price: number) => {
    if (!candidate) return fitsWith(price, {}).fits;
    const extraEntries = book.extraEntries?.map((entry) => {
      if (entry.side !== entrySide || entry.closeOnly) return entry;
      const brackets = [entry.stop, ...(entry.knownStops ?? [])].filter((stop): stop is number => validPrice(stop));
      if (
        brackets.length > 0 &&
        !entry.bracketUnread &&
        !brackets.some((stop) => (isLong ? stop < price : stop > price))
      )
        return entry;
      const { bracketUnread: _unread, ...known } = entry;
      return { ...known, stop: price, knownStops: [price] };
    });
    const diagnostic = {
      ...book,
      extraEntries,
      ...(book.reservationOf && extraEntries
        ? {
            reservationOf: (entry: EnforcedRiskWorkingEntry) =>
              book.reservationOf!(book.extraEntries![extraEntries.indexOf(entry)] ?? entry),
          }
        : {}),
    };
    const { decision } = decideWithBracketOnly(
      autoStopBookWith(diagnostic, side, price, {}, true),
      { ...candidate, attachedStop: price },
      'cap',
      true,
    );
    // An unpriceable diagnostic cannot identify the binding price.
    return decision.kind !== 'refuse' || decision.reason !== 'exceedsMaxLoss';
  };
  const blockedAt = (at: number): EnforcedRiskAutoStopBlock | undefined => {
    // under a binding add floor the nearest tick is the floor's, not the market's or an entry's
    if (bindingFloor || at !== near || fitsWithEveryBracket(at)) return undefined;
    return { kind: deepest === reference ? 'market' : 'entry', price: deepest };
  };
  const entryBound = firstTickPast(deepest, tick, isLong);
  const floor = candidate && applyAddFloor ? autoStopAddFloor(book, side) : undefined;
  const bindingFloor = floor && (isLong ? floor.price < entryBound : floor.price > entryBound) ? floor : undefined;
  const near = bindingFloor?.price ?? entryBound;
  // Only the price that decides the answer names why nothing fit. A gate refusal no size changes is returned as the
  // gate's, so the host shows the gate's own message and actions rather than "too big" or "data not loaded".
  const failed = (at: number): EnforcedRiskAutoStop | EnforcedRiskAutoStopRefused => {
    const decision = decisions.get(at);
    if (decision?.kind === 'refuse' && decision.reason !== 'exceedsMaxLoss') {
      // the binding floor rides inside the core (TEAL-844), only at its own price: a clamped price may fail too
      return {
        kind: 'refused',
        price: at,
        reason: decision.reason,
        ...(bindingFloor && at === bindingFloor.price && { minStopDistancePct: bindingFloor.percent }),
      };
    }
    if (unknownAt.has(at)) return none('unknown');
    const blockedBy = blockedAt(at);
    const noFit: NoFitAt = {
      kind: 'none',
      reason: 'noFit',
      nearest: at,
      ...(bindingFloor && { minStopDistancePct: bindingFloor.percent }),
      ...(blockedBy && { blockedBy }),
    };
    return noFit;
  };
  // a floor that rounds to no price still names itself (TEAL-844), without a tick to stand at
  if (bindingFloor && !validPrice(near)) {
    const noFit: NoFitAt = { kind: 'none', reason: 'noFit', minStopDistancePct: bindingFloor.percent };
    return noFit;
  }
  // rounded toward the market, so the far bound is itself a tick
  const far = isLong ? tick : roundDownToMultiple(reference * 100, tick);
  const found = nearestOnly ? (fitsAt(near) ? near : null) : searchStopTick(near, far, tick, isLong, fitsAt, fromNear);
  if (found === null) return failed(near);
  // nearer to the market is nearer on both sides: a long's stop is higher, a short's lower
  const past = (at: number, bound: number) => (isLong ? at < bound : at > bound);
  let price = found;
  let clampedByLiquidation = false;
  const liquidation =
    open && candidate && validPrice(options.liquidationPrice)
      ? liquidationAfter(book, candidate, position, options.liquidationPrice, isLong)
      : options.liquidationPrice;
  if (open && validPrice(liquidation)) {
    const buffer = (options.liquidationBufferBps ?? DEFAULT_AUTO_STOP_LIQUIDATION_BUFFER_BPS) / 10_000;
    // the nearest tick that stays the buffer short of liquidation, toward the market
    const bound = isLong
      ? roundUpToMultiple(liquidation * (1 + buffer), tick)
      : roundDownToMultiple(liquidation * (1 - buffer), tick);
    if (past(price, bound)) {
      if (past(near, bound)) return none('liquidation');
      price = bound;
      clampedByLiquidation = true;
    }
  }
  // Sentry F9H: a max loss larger than the trade can lose sends the search to its far bound (one tick for a long),
  // which every venue refuses as outside its price band, so the side is left with no stop at all.
  // An entry resting past the band needs its stop past it too: then the nearest stop the entries allow, one tick past
  // the deepest, so the side is never left silently without one (the venue answers that stop visibly).
  const band = autoStopVenueBand(reference, tick, isLong, book.autoStopMaxAdverseMoveBps?.[isLong ? 'long' : 'short']);
  const bandBound = past(near, band) ? near : band;
  let clampedByVenueBand = false;
  if (past(price, bandBound)) {
    price = bandBound;
    clampedByVenueBand = true;
    // the band, not liquidation, sets the price: the stop sits short of the liquidation clamp, not at it
    clampedByLiquidation = false;
  }
  if (price !== found && !fitsAt(price)) return failed(price);
  return { kind: 'price', price, clampedByLiquidation, ...(clampedByVenueBand ? { clampedByVenueBand } : {}) };
};

/**
 * The maintainer's world (TEAL-517): every stop auto stop loss owns is moved to the price, so none is walked at its own
 * trigger (a closer one would let the search run past the max loss once the host moves it too, review of #4207); open,
 * they are one whole stop there, flat the planned stop is. Without `ownsStop` every loss-side stop on the side is owned;
 * with it only the host's loss-side ones are, and the trader's are walked where they rest (TEAL-645).
 */
const autoStopOwns = (
  book: EnforcedRiskBook,
  side: PositionSide,
  stopOrderId: string | undefined,
  ownsStop?: (order: Order) => boolean,
) => {
  const isLong = side === PositionSide.Long;
  const exitSide = isLong ? OrderSide.Sell : OrderSide.Buy;
  const reference = book.referencePrice ?? NaN;
  return (order: Order) =>
    order.id === stopOrderId ||
    (order.side === exitSide &&
      order.type !== OrderType.Limit &&
      order.type !== OrderType.Market &&
      (order.reduceOnly || order.close === true || order.amount === 0) &&
      // loss-side only, tag or not: an owned take profit's limit would otherwise read as an owned stop-limit
      !(validPrice(order.price) && !(isLong ? order.price < reference : order.price > reference)) &&
      (ownsStop === undefined || ownsStop(order)));
};

/**
 * The book once auto stop loss's own stop-limits are market stops at their triggers, or undefined where the side holds
 * none. A host move changes only a trigger, so a stop-limit would keep its limit, exit there or rest unfilled past the
 * market (review of #4207): it is never priced as it rests. The trade is priced on this book instead, and a price there
 * means cancelling the stop-limit helps (`stopLimit`, TEAL-614); every other answer is the trade's own.
 */
const ownedStopLimitsAsMarket = <O extends EnforcedRiskAutoStopOptions>(
  book: EnforcedRiskBook,
  side: PositionSide,
  options: O,
): { readonly book: EnforcedRiskBook; readonly options: O } | undefined => {
  const { ownsStop } = options;
  const owned = autoStopOwns(book, side, options.stopOrderId, ownsStop);
  const originals = new Map<Order, Order>();
  const original = (order: Order) => originals.get(order) ?? order;
  const orders = book.orders.map((order) => {
    if (!owned(order) || !validPrice(order.extra?.conditionalOrderPrice)) return order;
    const market = { ...order, extra: { ...order.extra, conditionalOrderPrice: undefined } };
    originals.set(market, order);
    return market;
  });
  if (originals.size === 0) return undefined;
  return {
    book: { ...book, orders, ...hooksByRow(book, original) },
    options: ownsStop ? { ...options, ownsStop: (order: Order) => ownsStop(original(order)) } : options,
  };
};

const STOP_LIMIT: Extract<EnforcedRiskAutoStop, { kind: 'none' }> = { kind: 'none', reason: 'stopLimit' };

const autoStopHeld = (
  book: EnforcedRiskBook,
  side: PositionSide,
  price: number,
  stopOrderId: string | undefined,
  open: boolean,
  ownsStop?: (order: Order) => boolean,
): EnforcedRiskBook => {
  const owned = autoStopOwns(book, side, stopOrderId, ownsStop);
  const isLong = side === PositionSide.Long;
  const kept = book.orders.filter((order) => !owned(order));
  return {
    ...book,
    // flat, no whole-position stop can rest: each entry's own stop at the price is what the venue holds
    orders: open
      ? [
          ...kept,
          {
            id: stopOrderId ?? AUTO_STOP_ORDER_ID,
            status: OrderStatus.Open,
            symbol: book.ctx.market.symbol,
            type: OrderType.StopLoss,
            side: isLong ? OrderSide.Sell : OrderSide.Buy,
            price,
            amount: 0,
            filled: 0,
            remaining: 0,
            reduceOnly: true,
            close: true,
            lastUpdate: 0,
          },
        ]
      : kept,
    plannedStops: open ? book.plannedStops : { ...book.plannedStops, [isLong ? 'long' : 'short']: price },
  };
};

/**
 * The farthest auto stop from the reference price, as a fraction of it in basis points. Venues refuse a trigger far
 * from their reference (Bybit: a long's stop under 10% of the base price; Hyperliquid: more than 80% from the
 * oracle), and market metadata publishes no band, so the stop stays within a 75% adverse move on every venue. A
 * nearer stop only loses less, so the clamp never takes the trade past its max loss.
 */
export const AUTO_STOP_MAX_ADVERSE_MOVE_BPS = 7_500;

/**
 * The farthest tick an auto stop may sit at: `AUTO_STOP_MAX_ADVERSE_MOVE_BPS` from `reference`, or a nearer learned
 * band, toward the market.
 */
const autoStopVenueBand = (reference: number, tick: number, isLong: boolean, learnedBps?: number) => {
  const bps =
    typeof learnedBps === 'number' && learnedBps > 0 && learnedBps < AUTO_STOP_MAX_ADVERSE_MOVE_BPS
      ? learnedBps
      : AUTO_STOP_MAX_ADVERSE_MOVE_BPS;
  const move = bps / 10_000;
  return isLong ? roundUpToMultiple(reference * (1 - move), tick) : roundDownToMultiple(reference * (1 + move), tick);
};

/** A protective stop guarding `side`: a stop-loss or trailing stop that closes, or an entry's attached child. */
const guardsSide = (order: Order, side: PositionSide) =>
  order.status === OrderStatus.Open &&
  (order.type === OrderType.StopLoss || order.type === OrderType.TrailingStopLoss) &&
  (order.reduceOnly || order.close === true || order.amount === 0 || order.parentId !== undefined) &&
  order.side === (side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy);

/**
 * Whether the host's tighten moves a resting entry's own bracket with its stops (TEAL-736): an unfilled entry whose
 * attached stop its row shows (`stopLoss`, Bybit's leg folded in), whose bracket is read, and which may carry only one:
 * after a hand edit the row can be the edit's own ghost. An entry shown only by a child stop row keeps its terms, since
 * the send reads the row. One that may have filled, or whose bracket an amend may have removed or nobody read, does
 * too (fail closed). Which entries are auto stop loss's is the host's (`ownsEntryBracket`); a host pricing an entry at
 * the stop the tighten moved it to asks this, so it moves exactly the entries `autoStopBook` does.
 */
export const autoStopEntryBracketMovable = (book: EnforcedRiskBook, _side: PositionSide, order: Order): boolean => {
  if (validOrUndefined(order.stopLoss) === undefined || new Set(book.knownStopsOf?.(order) ?? []).size > 1)
    return false;
  if (book.bracketStopOf?.(order) === null || book.bracketUnreadOf?.(order) || book.worstFillOf?.(order)) {
    return false;
  }
  return order.filled === 0 || order.filled === undefined;
};

/**
 * An entry's own bracket the tighten moves to `price`: a movable one (`autoStopEntryBracketMovable`) whose shown,
 * reserved or known stop is looser. Left at the old bracket, every whole-position pricing of the side kept the old
 * stop, so no add fit at any price.
 */
const movesEntryBracket = (book: EnforcedRiskBook, side: PositionSide, price: number, order: Order) => {
  if (!autoStopEntryBracketMovable(book, side, order)) return false;
  const brackets = [
    validOrUndefined(order.stopLoss),
    book.bracketStopOf?.(order),
    ...(book.knownStopsOf?.(order) ?? []),
  ];
  return brackets.some((stop) => validPrice(stop) && (side === PositionSide.Long ? stop < price : stop > price));
};

/** An entry bracket the blame check moves: none shown or read, one maybe removed, or one looser than `price`. */
const bracketLooserOrUnshown = (book: EnforcedRiskBook, side: PositionSide, price: number, order: Order) => {
  const brackets = [
    validOrUndefined(order.stopLoss),
    book.bracketStopOf?.(order) ?? undefined,
    ...(book.knownStopsOf?.(order) ?? []),
  ].filter((stop): stop is number => validPrice(stop));
  return (
    brackets.length === 0 ||
    book.bracketStopOf?.(order) === null ||
    book.bracketUnreadOf?.(order) === true ||
    brackets.some((stop) => (side === PositionSide.Long ? stop < price : stop > price))
  );
};

/**
 * The book's row hooks for rows copied from it, each asked about the row it replaced. A hook the book lacks stays
 * absent: some readers branch on whether the host supplied one.
 */
const hooksByRow = (book: EnforcedRiskBook, original: (order: Order) => Order) => {
  const byRow =
    <T>(hook: (order: Order) => T) =>
    (order: Order) =>
      hook(original(order));
  const { bracketStopOf, knownStopsOf, bracketUnreadOf, worstFillOf, entryStopReplacementOf, legOf } = book;
  return {
    nativeRemaining: byRow(book.nativeRemaining),
    ...(bracketStopOf ? { bracketStopOf: byRow(bracketStopOf) } : {}),
    ...(knownStopsOf ? { knownStopsOf: byRow(knownStopsOf) } : {}),
    ...(bracketUnreadOf ? { bracketUnreadOf: byRow(bracketUnreadOf) } : {}),
    ...(worstFillOf ? { worstFillOf: byRow(worstFillOf) } : {}),
    ...(entryStopReplacementOf ? { entryStopReplacementOf: byRow(entryStopReplacementOf) } : {}),
    ...(legOf ? { legOf: byRow(legOf) } : {}),
  };
};

/**
 * The stops the host's tighten moves (TEAL-693): its whole stop, and every other one `ownsStop` accepts unless it is
 * the attached stop of an entry, working or reserved, that keeps its own bracket (`ownsEntryBracket`). The trader's
 * are never moved, so they are priced where they rest.
 */
const autoStopMoves = (book: EnforcedRiskBook, options: EnforcedRiskAutoStopOptions) => (order: Order) => {
  const { stopOrderId, ownsStop, ownsEntryBracket } = options;
  if (order.id === stopOrderId) return true;
  if (ownsStop && !ownsStop(order)) return false;
  if (!ownsEntryBracket || order.parentId === undefined || order.parentId === order.id) return true;
  // an entry and its reserved layers share its id: one refused keeps the bracket
  return [...book.orders, ...(book.extraEntries ?? [])].every(
    (entry) => entry.id !== order.parentId || ownsEntryBracket(entry),
  );
};

const autoStopTightened = (
  book: EnforcedRiskBook,
  side: PositionSide,
  price: number,
  options: EnforcedRiskAutoStopOptions,
  /** Every working entry's bracket looser than `price`, or unshown, is moved, movable or not: the blame check's world. */
  everyEntry = false,
): EnforcedRiskBook => {
  const isLong = side === PositionSide.Long;
  const looser = (order: Order) => !validPrice(order.price) || (isLong ? order.price < price : order.price > price);
  const entrySide = entrySideOf(side);
  const { ownsEntryBracket } = options;
  const moves = autoStopMoves(book, options);
  // each moved row answers the book's hooks as the row it replaced, its moved bracket aside
  const originals = new Map<Order, Order>();
  const movedEntries = new Set<Order>();
  const original = (order: Order) => originals.get(order) ?? order;
  const orders = book.orders.map((order) => {
    if (order.symbol !== book.ctx.market.symbol) return order;
    if (guardsSide(order, side) && looser(order) && moves(order)) {
      const moved = { ...order, price };
      originals.set(moved, order);
      return moved;
    }
    if (!isWorkingOpeningOrder(order, entrySide, book.legOf)) return order;
    if (
      everyEntry
        ? !bracketLooserOrUnshown(book, side, price, order)
        : (ownsEntryBracket !== undefined && !ownsEntryBracket(order)) || !movesEntryBracket(book, side, price, order)
    )
      return order;
    const moved = { ...order, stopLoss: price };
    originals.set(moved, order);
    movedEntries.add(moved);
    return moved;
  });
  if (originals.size === 0) return book;
  const { bracketUnreadOf } = book;
  return {
    ...book,
    orders,
    ...hooksByRow(book, original),
    ...(book.bracketStopOf || movedEntries.size > 0
      ? { bracketStopOf: (order: Order) => (movedEntries.has(order) ? price : book.bracketStopOf?.(original(order))) }
      : {}),
    ...(book.knownStopsOf || movedEntries.size > 0
      ? { knownStopsOf: (order: Order) => (movedEntries.has(order) ? [price] : book.knownStopsOf?.(original(order))) }
      : {}),
    ...(bracketUnreadOf
      ? { bracketUnreadOf: (order: Order) => !movedEntries.has(order) && bracketUnreadOf(original(order)) }
      : {}),
  };
};

/** The stop a host's tighten places for the part of an open position its sized stops leave uncovered. */
export const AUTO_STOP_REMAINDER_ORDER_ID = 'enforced-risk-auto-stop-remainder';

/**
 * The book an opening is priced on (TEAL-621): the book as the send gate reads it once the host's tighten has landed.
 * Every working loss stop on the side looser than `price` that the host moves (`autoStopMoves`: all of them, an entry's
 * attached child included, without `ownsStop`/`ownsEntryBracket`) sits at `price`, at its own size; a tighter one, and
 * the trader's own, stay where they are (TEAL-693). An open side its standalone stops only partly cover, with no whole stop,
 * gets a position stop at `price` for the rest when every one is a sized position stop: the host stops that part before
 * the send (its gap stop), and without it every add there would be refused as not fully stopped (re-review of #11614). `enforceOpeningRisk` on
 * it, with the legs `autoStopOpening` returned and `price` as their `attachedStop`, sends them unchanged. A host's
 * previews decide on it.
 */
export const autoStopBook = (
  book: EnforcedRiskBook,
  side: PositionSide,
  price: number,
  options: EnforcedRiskAutoStopOptions = {},
): EnforcedRiskBook => autoStopBookWith(book, side, price, options, false);

const autoStopBookWith = (
  book: EnforcedRiskBook,
  side: PositionSide,
  price: number,
  options: EnforcedRiskAutoStopOptions,
  everyEntry: boolean,
): EnforcedRiskBook => {
  const tightened = autoStopTightened(book, side, price, options, everyEntry);
  const position = sidePosition(book, side);
  if (!position || !(position.nativeSize > 0)) return tightened;
  const standalone = tightened.orders.filter(
    (order) => order.symbol === book.ctx.market.symbol && guardsSide(order, side) && !isAttachedOrder(order),
  );
  // the host stops the rest only beside sized position stops (its gap stop); a side with no stop yet, a whole stop, a
  // native conditional stop or one of unknown scope gets none, and the gate judges it as it stands
  if (
    standalone.length === 0 ||
    !standalone.every((order) => order.extra?.stopScope === 'position' && order.close !== true && order.amount !== 0)
  )
    return tightened;
  let covered = 0;
  for (const order of standalone) {
    const size = tightened.nativeRemaining(order);
    // an unreadable size is left to the gate, which refuses it as unknown
    if (!(Number.isFinite(size) && size >= 0)) return tightened;
    covered += size;
  }
  const rest = position.nativeSize - covered;
  if (!(rest > EPSILON)) return tightened;
  const remainder: Order = {
    id: AUTO_STOP_REMAINDER_ORDER_ID,
    status: OrderStatus.Open,
    symbol: book.ctx.market.symbol,
    type: OrderType.StopLoss,
    side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
    price,
    amount: rest,
    filled: 0,
    remaining: rest,
    reduceOnly: true,
    lastUpdate: 0,
    // it goes with the position, as the host's gap stop does: it protects no entry that fills after a flat
    extra: { stopScope: 'position' },
  } as Order;
  return {
    ...tightened,
    orders: [...tightened.orders, remainder],
    nativeRemaining: (order) => (order.id === AUTO_STOP_REMAINDER_ORDER_ID ? rest : tightened.nativeRemaining(order)),
  };
};

/**
 * Where liquidation sits once the order's opening part fills (TEAL-621), assuming the add posts margin at the
 * position's leverage: today's distance to liquidation, as a share of the average entry, kept from the new average
 * entry. Never farther from the market than today's: a resting add's stop rests before the add fills.
 */
const liquidationAfter = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  position: SidePosition,
  liquidation: number,
  isLong: boolean,
): number => {
  const exposure = exposureOf(book, candidate);
  if (exposure.unknown || !(exposure.openingSize > 0)) return liquidation;
  const added = scaleLegs(candidate.legs, exposure.openingSize / sumSizes(candidate.legs));
  const averageOf = (lots: readonly { readonly size: number; readonly price: number }[]) =>
    lots.reduce((total, lot) => total + lot.size * lot.price, 0) / lots.reduce((total, lot) => total + lot.size, 0);
  const before = averageOf(position.lots);
  const after = averageOf([...position.lots, ...added.map((leg) => ({ size: leg.nativeSize, price: leg.price }))]);
  if (!validPrice(before) || !validPrice(after)) return liquidation;
  const moved = after * (liquidation / before);
  return isLong ? Math.max(liquidation, moved) : Math.min(liquidation, moved);
};

/**
 * `autoStopOpening`'s answer where the gate refuses the order for a reason no size changes (TEAL-621): an entry it
 * cannot price, a stop past the market, a trade not fully stopped, a fee or buffer it cannot read. Sent with `price`
 * attached, the gate refuses it with its own message and actions (`enforceOpeningRisk`), which the host shows.
 */
export interface EnforcedRiskAutoStopRefused {
  readonly kind: 'refused';
  /** The nearest price a stop can sit at, where the gate refused. */
  readonly price: number;
  readonly reason: EnforcedRiskRefusal;
}

export type EnforcedRiskAutoStopOpening =
  | (Extract<EnforcedRiskAutoStop, { kind: 'price' }> & {
      /** The candidate's legs as they may be sent: scaled down by the same factor, each a whole number of lots. */
      readonly legs: readonly EnforcedRiskLeg[];
      /** The legs' total before and after sizing; equal when the whole order fits. */
      readonly requestedSize: number;
      readonly sentSize: number;
      readonly minStopDistancePct?: number;
    })
  | {
      readonly kind: 'none';
      readonly reason: Exclude<Extract<EnforcedRiskAutoStop, { kind: 'none' }>['reason'], 'noFit'>;
    }
  | {
      readonly kind: 'none';
      readonly reason: 'noFit';
      /** The add floor alone kept every whole lot out: the smallest size fits without it (TEAL-844). */
      readonly minStopDistancePct?: number;
    }
  | (EnforcedRiskAutoStopRefused & {
      /**
       * The trade is over its max loss at the add floor's own price, and the smallest size fits without the floor
       * (TEAL-844). The host still decides the order at `price` on the real book; only a refusal there is the floor's.
       */
      readonly minStopDistancePct?: number;
    });

/**
 * The most `autoStopOpening` probes: whole-lot bisection over a size up to a billion lots takes 30, and each probe is
 * one `autoStopPrice` search. Past it the largest size found so far is sent, which fits but may not be the largest.
 */
const MAX_AUTO_STOP_CAP_PROBES = 32;

/** Where Auto SL's add floor puts the stop on `side`, or `undefined` when it does not bind past the market tick. */
export const autoStopAddFloor = (book: EnforcedRiskBook, side: PositionSide) => {
  if (book.policy.kind !== 'enforced') return undefined;
  const configured = book.policy.minStopDistancePct;
  const percent = isValidMinStopDistancePct(configured) ? configured : DEFAULT_MIN_STOP_DISTANCE_PCT;
  const reference = book.referencePrice;
  const tick = book.ctx.market.precision.price;
  if (!validPrice(reference) || !validPrice(tick) || !holdsPositionOn(book, side)) return undefined;
  const distance = reference * (percent / 100);
  const isLong = side === PositionSide.Long;
  const bound = isLong ? reference - distance : reference + distance;
  const nearest = roundToNearestMultiple(bound, tick);
  const tolerance = Math.min(tick / 8, 2 * Number.EPSILON * Math.max(reference, bound));
  // A decimal floor on the grid can land a couple of floating-point steps off it.
  const rounded = isLong ? roundDownToMultiple(bound, tick) : roundUpToMultiple(bound, tick);
  const price =
    Math.abs(nearest - bound) <= tolerance
      ? nearest
      : isLong && rounded > bound
        ? firstTickPast(rounded, tick, true)
        : rounded;
  const marketTick = firstTickPast(reference, tick, isLong);
  return (isLong ? price < marketTick : price > marketTick) ? { price, percent } : undefined;
};

/**
 * Auto stop loss's opening order (TEAL-517): the auto stop price with the candidate's legs included, and where no stop
 * fits the whole order (`noFit`), the largest whole-lot size that does fit, every leg scaled by the same factor. This
 * is the gate's "every entry point caps" rule (2026-12-11) for an auto stop side, where the stop moves with the size:
 * the size-down is asked of `autoStopPrice` itself, never priced by the host. A fit is monotone in size (more size
 * needs a closer stop), so the search is a bisection over lots. `liquidation`, `stopLimit` and `unknown` are not sized
 * down: the first two do not depend on the order's size, the last cannot be priced at any size.
 */
export const autoStopOpening = (
  book: EnforcedRiskBook,
  side: PositionSide,
  legs: readonly EnforcedRiskLeg[],
  options: Omit<EnforcedRiskAutoStopOptions, 'candidateLegs'> = {},
): EnforcedRiskAutoStopOpening => {
  // a size that fits once the stop-limit is cancelled makes cancelling it the action, not a smaller order (TEAL-614)
  const asMarket = ownedStopLimitsAsMarket(book, side, options);
  if (asMarket) {
    const answer = autoStopOpening(asMarket.book, side, legs, asMarket.options);
    return answer.kind === 'price' ? STOP_LIMIT : answer;
  }
  const requestedSize = legs.reduce((total, leg) => total + leg.nativeSize, 0);
  // the probes only ask whether a size fits; why the whole order did not is named once, below
  const at = (candidateLegs: readonly EnforcedRiskLeg[], nearestOnly = false, fromNear = false, applyAddFloor = true) =>
    searchAutoStop(book, side, { ...options, candidateLegs }, nearestOnly, fromNear, applyAddFloor);
  const raw = at(legs);
  const whole = withNoFitReason(book, side, { ...options, candidateLegs: legs }, raw);
  if (whole.kind === 'price') return { ...whole, legs, requestedSize, sentSize: requestedSize };
  // A one-way flip always sends its close (R3); only its opening part is sized. Where no opening size fits, the gate
  // decides the whole order at the nearest stop, which caps it to the closing part and says why the rest was not sent.
  const exposure =
    legs.length > 0 ? exposureOf(book, { side: entrySideOf(side), ...options.candidate, legs }) : undefined;
  const closing = exposure && !exposure.unknown ? exposure.reducingSize : 0;
  const closeOnly = (): EnforcedRiskAutoStopOpening => {
    if (raw.kind === 'refused') return { kind: 'refused', price: raw.price, reason: raw.reason };
    return 'nearest' in raw && typeof raw.nearest === 'number'
      ? { kind: 'refused', price: raw.nearest, reason: 'exceedsMaxLoss' }
      : whole;
  };
  if (whole.kind === 'none' && whole.reason === 'pastMaxLoss' && closing > 0) return closeOnly();
  // the trade itself over its max loss at the binding add floor's own price: no size fits under the floor (TEAL-844)
  const refusedFloor =
    whole.kind === 'refused' &&
    raw.kind === 'refused' &&
    TRADE_ROOM_REFUSALS.has(raw.reason) &&
    'minStopDistancePct' in raw &&
    typeof raw.minStopDistancePct === 'number'
      ? raw.minStopDistancePct
      : undefined;
  // a trade past its max loss fits no size, so it is not searched
  if (whole.reason !== 'noFit' && refusedFloor === undefined) return whole;
  const lotStep = book.lotStep;
  if (!validPrice(lotStep) || !(requestedSize > 0)) return closing > 0 ? closeOnly() : whole;
  const sizeOf = (lots: number) => roundToNearestMultipleDown(lots * lotStep, lotStep);
  // every leg keeps at least one lot (never more than it asked for): a leg rounding to zero would make a smaller
  // try fail where a larger one fit, and the search needs a fit that only grows with size (review of #4219)
  const scaled = (lots: number): readonly EnforcedRiskLeg[] => {
    const factor = sizeOf(lots) / requestedSize;
    return legs.map((leg) => ({
      ...leg,
      nativeSize: Math.min(
        leg.nativeSize,
        Math.max(lotStep, roundToNearestMultipleDown(leg.nativeSize * factor, lotStep)),
      ),
    }));
  };
  // Where no size fits under the add floor, the answer names the floor if the smallest size fits without it (TEAL-844).
  const smallestFitsWithoutFloor = () => at(scaled(1), false, false, false).kind === 'price';
  if (refusedFloor !== undefined) {
    return whole.kind === 'refused' && smallestFitsWithoutFloor()
      ? { ...whole, minStopDistancePct: refusedFloor }
      : whole;
  }
  // lo: the most lots known to fit (0 for none); hi: the most that might. An off-lot order's own lot floor is a
  // smaller size than the whole order, so it is a candidate; a whole-lot order's is the order itself, which failed.
  const floorLots = Math.round(roundToNearestMultipleDown(requestedSize, lotStep) / lotStep);
  // the closing part needs no stop, so every size up to it is known to go: the search is over the opening part
  const fromLots = Math.min(floorLots, Math.floor(closing / lotStep + 1e-9));
  const toLots = sizeOf(floorLots) < requestedSize * (1 - 1e-9) ? floorLots : floorLots - 1;
  const floorPercent =
    'minStopDistancePct' in raw && typeof raw.minStopDistancePct === 'number' ? raw.minStopDistancePct : undefined;
  // No size fit: why is asked of the smallest size the search tries, one lot a leg, as the message promises ("even the
  // smallest size"). Asked of the whole order, a stuck bracket that already kept every size out read as the deepest
  // entry blocking an order larger than the all-brackets-moved maximum (review of #4348). The add floor is named where
  // it alone keeps that size out (TEAL-844); the market or an entry only where it fails without the floor too.
  const smallestNoFit = (): EnforcedRiskAutoStopOpening => {
    if (whole.kind !== 'none') return whole;
    const smallest = scaled(1);
    const smallestSize = smallest.reduce((total, leg) => total + leg.nativeSize, 0);
    if (floorPercent === undefined && smallestSize >= requestedSize * (1 - 1e-9)) return whole;
    const unfloored = at(smallest, false, false, false);
    if (floorPercent !== undefined && unfloored.kind === 'price') {
      // the probe cap can end a search that missed a fitting size: the floor is named only where one lot fails under it
      return at(smallest).kind === 'price'
        ? whole
        : { kind: 'none', reason: 'noFit', minStopDistancePct: floorPercent };
    }
    const why = withNoFitReason(book, side, { ...options, candidateLegs: smallest }, unfloored);
    const blockedBy = why.kind === 'none' && why.reason === 'noFit' ? why.blockedBy : undefined;
    return { kind: 'none', reason: whole.reason, ...(blockedBy ? { blockedBy } : {}) };
  };
  const largest = (nearestOnly: boolean, applyAddFloor = true) => {
    let lo = fromLots;
    let hi = toLots;
    let best: Extract<EnforcedRiskAutoStop, { kind: 'price' }> | undefined;
    let bestLegs: readonly EnforcedRiskLeg[] = [];
    // past the probe cap the best size found so far is sent: it fits, only it may not be the largest that does
    for (let probes = 0; lo < hi && probes < MAX_AUTO_STOP_CAP_PROBES; probes++) {
      const mid = Math.ceil((lo + hi) / 2);
      const tried = scaled(mid);
      const result = tried.every((leg) => leg.nativeSize > 0)
        ? at(tried, nearestOnly, false, applyAddFloor)
        : undefined;
      if (result?.kind === 'price') {
        lo = mid;
        best = result;
        bestLegs = tried;
      } else hi = mid - 1;
    }
    return best && { best, bestLegs };
  };
  // A size is probed at its nearest tick alone (one gate decision, not a search over ticks: SDK #4321 review), then
  // the size found is searched in full, out from that tick, where its stop sits once the size is the largest that
  // fits. Where the fit is not monotonic in distance the two can disagree; then every size is searched in full, as
  // before. Either way the legs returned are ones a full search priced.
  const probed = largest(true);
  const full = probed && at(probed.bestLegs, false, true);
  const found = probed && full?.kind === 'price' ? { best: full, bestLegs: probed.bestLegs } : probed && largest(false);
  if (!found) return closing > 0 ? closeOnly() : smallestNoFit();
  const { best, bestLegs } = found;
  const sentSize = bestLegs.reduce((total, leg) => total + leg.nativeSize, 0);
  if (raw.kind === 'none' && 'nearest' in raw && typeof floorPercent === 'number') {
    const atFloor = at(bestLegs, true);
    if (atFloor.kind === 'price' && atFloor.price === raw.nearest) {
      // A stricter stop bound can still admit the same number of whole lots.
      const wholeWithoutFloor = at(legs, false, false, false);
      const unrestrictedLegs = wholeWithoutFloor.kind === 'price' ? legs : (largest(false, false)?.bestLegs ?? []);
      const wholeLots = (candidateLegs: readonly EnforcedRiskLeg[]) =>
        candidateLegs.reduce(
          (total, leg) => total + Math.round(roundToNearestMultipleDown(leg.nativeSize, lotStep) / lotStep),
          0,
        );
      return {
        ...atFloor,
        legs: bestLegs,
        requestedSize,
        sentSize,
        ...(wholeLots(unrestrictedLegs) > wholeLots(bestLegs) && { minStopDistancePct: floorPercent }),
      };
    }
  }
  return { ...best, legs: bestLegs, requestedSize, sentSize };
};

export type EnforcedRiskStopEditRefusal =
  | 'overRisked'
  | 'exceedsMaxLoss'
  | 'noPrice'
  | 'unknownSize'
  | 'invalidFeeOrBuffer'
  /** The stop is not a working stop loss on this trade, so the walk cannot price moving it farther. */
  | 'stopNotFound'
  /** A larger stop that is neither reduce-only nor a close: its extra size could open a position. */
  | 'notReduceOnly'
  /** A waiting entry's own stop made smaller, so that it closes less of that entry than before. */
  | 'stopCoversLess'
  /** A smaller stop moved to the far side of the market: it fires at once, so what it leaves unstopped is not priced. */
  | 'pastMarket'
  /** A resting entry's bracket is unknown with no `farthestBrackets` for its side. */
  | 'unknownBracket'
  /** An entry stop amend that removes a resting entry's stop: it could then fill after the position closes. */
  | 'removesEntryStop'
  /**
   * The edit leaves a resting entry that fills after the stops close the trade, with no stop to close it: a closer
   * stop included (TEAL-485). `unknownBracketEntries` names the entries to cancel first.
   */
  | 'beyondLastStop';

/** A stop's size: native, or the whole position (a `close` or amount-0 stop). */
export type EnforcedRiskStopSize = number | 'whole';

/**
 * One stop edit. `fromPrice` is the trigger before this edit, from the host's own record of the
 * stop (the amend's source order), never a book row that may already hold the edit: direction and
 * risk are judged from these two prices alone, so the book's copy of the stop's price is ignored.
 * A size edit passes `fromNativeSize` and `toNativeSize` the same way, from that record; omitted,
 * the size is unchanged.
 */
export interface EnforcedRiskStopEdit {
  readonly orderId: string;
  readonly fromPrice: number;
  readonly toPrice: number;
  readonly fromNativeSize?: EnforcedRiskStopSize;
  readonly toNativeSize?: EnforcedRiskStopSize;
  /**
   * The stop is reduce-only (or a close), from the same record. A larger stop needs it: one that is
   * not could flip the position with its extra size, so it refuses. A `'whole'` size is a close.
   */
  readonly reduceOnly?: boolean;
}

export type EnforcedRiskStopEditDecision =
  | {
      readonly kind: 'allow';
      /**
       * A close may leave entries able to reopen the trade; a risk-reducing edit may leave it unbounded.
       * The host shows `message` with the edit and names the entries needing protection.
       */
      readonly warning?: EnforcedRiskWarning;
    }
  /** UI edits: the farthest price, or with a smaller size the smallest size, that keeps the max loss. */
  | {
      readonly kind: 'snap';
      readonly price: number;
      readonly nativeSize?: number;
      readonly warning?: EnforcedRiskWarning;
    }
  | {
      readonly kind: 'refuse';
      readonly reason: EnforcedRiskStopEditRefusal;
      readonly maxLossPrice: number | null;
      /** What the host shows the trader; shared so every client says the same thing. */
      readonly message: string;
      readonly warning?: EnforcedRiskWarning;
      /** Additive localization metadata; unknown kinds fall back to `message`. */
      readonly messageInfo?: EnforcedRiskMessageInfo;
      /**
       * With `unknownBracket`: the entries whose stop loss cannot be read. With `beyondLastStop`: the entries that
       * would fill after the stops close the trade, to cancel first. With `exceedsMaxLoss` from a stop moved closer: the
       * entries that fill after it closes the trade, whose cancel brings it within the max loss.
       */
      readonly unknownBracketEntries?: readonly EnforcedRiskUnknownBracketEntry[];
    };

const STOP_CLOSER_STILL_WORKS = 'Moving it closer still works.';

const withEntries = (
  decision: EnforcedRiskStopEditDecision,
  entries: readonly EnforcedRiskUnknownBracketEntry[] | undefined,
): EnforcedRiskStopEditDecision =>
  decision.kind === 'refuse' && decision.reason === 'unknownBracket' && entries?.length
    ? { ...decision, unknownBracketEntries: entries }
    : decision;
const STOP_NOT_FOUND_TEXT = 'That stop is not a working stop loss on this trade, so its risk cannot be measured.';

/** `closerWorks` false: with entries on the side a closer stop is modelled too, and the same gap refuses it. */
const refuseFarther = (
  reason: EnforcedRiskStopEditRefusal,
  why: EnforcedRiskMessage,
  closerWorks = true,
): EnforcedRiskStopEditDecision => ({
  kind: 'refuse',
  reason,
  maxLossPrice: null,
  ...riskMessage(
    {
      kind: 'stopEditRefused',
      params: { action: 'moveFarther', why: why.messageInfo, recovery: closerWorks ? 'closer' : 'none' },
    },
    closerWorks
      ? `Stop not moved farther. ${why.message} ${STOP_CLOSER_STILL_WORKS}`
      : `Stop not moved farther. ${why.message}`,
  ),
});

const refuseSmaller = (
  reason: EnforcedRiskStopEditRefusal,
  why: EnforcedRiskMessage,
  closerWorks = true,
): EnforcedRiskStopEditDecision => ({
  kind: 'refuse',
  reason,
  maxLossPrice: null,
  ...riskMessage(
    {
      kind: 'stopEditRefused',
      params: { action: 'makeSmaller', why: why.messageInfo, recovery: closerWorks ? 'largerOrCloser' : 'none' },
    },
    closerWorks
      ? `Stop not made smaller. ${why.message} A larger stop, or moving it closer, still works.`
      : `Stop not made smaller. ${why.message}`,
  ),
});

/** With entries resting, a lowering edit is modelled; cancelling them, or a stop past the market, needs no model. */
const LOWERING_WAY_OUT = "Cancel this side's resting entries first, or move the stop past the market.";

/** A stop edit closer, or larger and not farther, refused. */
const refuseLowering =
  (larger: boolean) =>
  (reason: EnforcedRiskStopEditRefusal, why: EnforcedRiskMessage): EnforcedRiskStopEditDecision => ({
    kind: 'refuse',
    reason,
    maxLossPrice: null,
    ...riskMessage(
      {
        kind: 'stopEditRefused',
        params: {
          action: larger ? 'makeLarger' : 'move',
          why: why.messageInfo,
          recovery: reason === 'invalidFeeOrBuffer' || reason === 'stopNotFound' ? 'cancelOrPastMarket' : 'none',
        },
      },
      `${larger ? 'Stop not made larger.' : 'Stop not moved.'} ${why.message}${
        reason === 'invalidFeeOrBuffer' || reason === 'stopNotFound' ? ` ${LOWERING_WAY_OUT}` : ''
      }`,
    ),
  });

/**
 * Every entry the trader can cancel on the side: its working rows and reserved entries, once each, never a heard fill
 * or a market send in flight, which fill at once, nor a row whose cancel is already in flight.
 */
const cancellableEntries = (book: EnforcedRiskBook, side: PositionSide): EnforcedRiskUnknownBracketEntry[] => {
  const entrySide = entrySideOf(side);
  const named: EnforcedRiskUnknownBracketEntry[] = [];
  const cancelling = new Set<string>();
  for (const order of book.orders) {
    if (!isWorkingOpeningOrder(order, entrySide, book.legOf) || order.type === OrderType.Market) continue;
    // a cancel already in flight needs no asking, for its row or its reservation
    if (order.status === OrderStatus.Canceling) {
      cancelling.add(order.id);
      continue;
    }
    const nativeSize = book.nativeRemaining(order);
    if (nativeSize !== 0) named.push({ orderId: order.id, side: order.side, price: order.price, nativeSize });
  }
  const sends = new Set<string>();
  for (const entry of book.extraEntries ?? []) {
    if (entry.side !== entrySide || entry.closeOnly || entry.nativeSize === 0 || entry.filled) continue;
    if (entry.marketFilled && entry.trigger === undefined) continue;
    // an amend layer is its order's: named once with it, or not at all while its cancel is in flight
    const reservation = book.reservationOf?.(entry);
    const orderId = entry.id ?? reservation?.orderId;
    if (orderId !== undefined && (cancelling.has(orderId) || named.some((other) => other.orderId === orderId))) {
      continue;
    }
    if (reservation !== undefined) {
      if (sends.has(reservation.sendId)) continue;
      sends.add(reservation.sendId);
    }
    named.push({
      ...(orderId === undefined ? {} : { orderId }),
      side: entry.side,
      price: entry.trigger ?? entry.price,
      nativeSize: entry.nativeSize,
    });
  }
  return named;
};

/**
 * A stop moved past the market at its size or larger (TEAL-495). It fires at once and closes the trade, or its size of
 * it, as a close does, so it passes (R3): with nothing resting nothing can reopen the trade. With entries resting it
 * still passes, never refused: a market close and a cancel of the stop, neither ever refused, leave the same book. It
 * names each entry to cancel, since any may fill once the trade has closed, with that stop gone.
 */
const closeByStop = (book: EnforcedRiskBook, side: PositionSide): EnforcedRiskStopEditDecision => {
  const entries = cancellableEntries(book, side);
  if (entries.length === 0) return { kind: 'allow' };
  const plural = entries.length > 1;
  return {
    kind: 'allow',
    warning: {
      messageInfo: { kind: 'stopCloseWarning', params: { entries } },
      message: `Past the market this stop fires at once. The resting ${plural ? 'entries' : 'entry'} ${listed(entries.map(describeEntry))} may then fill without it. Cancel ${plural ? 'them' : 'it'} if the trade is done.`,
      entries,
    },
  };
};

/** Any working or reserved entry on the side: what a closer stop may leave filling after the trade has closed. */
const hasWorkingEntries = (book: EnforcedRiskBook, side: PositionSide) => {
  const entrySide = entrySideOf(side);
  // a known zero remainder has nothing left to fill; an unreadable one is still an entry
  return (
    book.orders.some(
      (order) => isWorkingOpeningOrder(order, entrySide, book.legOf) && book.nativeRemaining(order) !== 0,
    ) ||
    (book.extraEntries ?? []).some((entry) => entry.side === entrySide && !entry.closeOnly && entry.nativeSize !== 0)
  );
};

type EntrySource = Order | EnforcedRiskWorkingEntry;

/**
 * Entries past which a cancel list is not trimmed (round 6, review B): each trim is a whole decision walked again, and
 * sixty stopless entries took a refusal near half a second. Untrimmed, every entry named still clears it together.
 */
const MAX_TRIMMED_CANCELS = 12;

/**
 * `found` less every entry whose cancel the others make unnecessary: each one left is needed for `ok`. Past
 * `MAX_TRIMMED_CANCELS` entries, all of `found`.
 */
const minimalCancel = (
  found: readonly BeyondCause[],
  already: ReadonlySet<EntrySource>,
  ok: (excluded: ReadonlySet<EntrySource>) => boolean,
): BeyondCause[] => {
  const kept = [...found];
  if (kept.length > MAX_TRIMMED_CANCELS) return kept;
  for (let i = kept.length - 1; i >= 0; i--) {
    const others = kept.filter((_, j) => j !== i).map((cause) => cause.source);
    if (ok(new Set([...already, ...others]))) kept.splice(i, 1);
  }
  return kept;
};

/**
 * The entries to cancel, beside `already`, so nothing fills past the last stop: every entry the walk finds beyond, then
 * any it finds beyond without those, until none is, less any the others make unnecessary. Undefined when the walk
 * cannot say (an unknown, or a cause it cannot name).
 */
const entriesToClear = (
  walk: (excluded: ReadonlySet<EntrySource>) => TradeModel,
  already: ReadonlySet<EntrySource> = new Set(),
): BeyondCause[] | undefined => {
  const excluded = new Set(already);
  const found: BeyondCause[] = [];
  for (;;) {
    const model = walk(excluded);
    if (model.unknown) return undefined;
    if (coversEveryEntry(model)) break;
    const fresh = (model.beyondCauses ?? []).filter((cause) => !excluded.has(cause.source));
    if (fresh.length === 0) return undefined;
    for (const cause of fresh) {
      excluded.add(cause.source);
      found.push(cause);
    }
  }
  return minimalCancel(found, already, (excluded) => {
    const model = walk(excluded);
    return !model.unknown && coversEveryEntry(model);
  });
};

/** The same working entry in another read of the book: by order id, or by what it is where it has none. */
/** A working entry the trader can cancel before it fills: neither a heard fill nor a market send in flight. */
const mayRest = (book: EnforcedRiskBook, { source }: BeyondCause) => {
  const extra = (book.extraEntries ?? []).find((entry) => entry === source);
  if (extra) return !extra.filled && !(extra.marketFilled && extra.trigger === undefined);
  return (source as Order).type !== OrderType.Market;
};

/**
 * What cancelling `sources` takes: each with every reserved entry sharing its id, as the layers of an order whose amend
 * is unanswered do (TEAL-504).
 */
const cancelledWith = (
  entries: readonly EnforcedRiskWorkingEntry[] | undefined,
  sources: ReadonlySet<EntrySource>,
): ReadonlySet<EntrySource> => {
  const ids = new Set(
    (entries ?? []).flatMap((entry) => (sources.has(entry) && entry.id !== undefined ? [entry.id] : [])),
  );
  return ids.size === 0
    ? sources
    : new Set([...sources, ...(entries ?? []).filter((entry) => entry.id !== undefined && ids.has(entry.id))]);
};

/** The book with `cancelled` cancelled: their rows and reserved entries gone, each with its order's other layers. */
const withoutEntries = (book: EnforcedRiskBook, cancelled: readonly BeyondCause[]): EnforcedRiskBook => {
  const sources = cancelledWith(book.extraEntries, new Set<EntrySource>(cancelled.map((cause) => cause.source)));
  return {
    ...book,
    orders: book.orders.filter((order) => !sources.has(order)),
    ...(book.extraEntries ? { extraEntries: book.extraEntries.filter((entry) => !sources.has(entry)) } : {}),
  };
};

/** A cancel removes resting remainders, never possible/heard fills or an in-flight market send. */
const withoutCancelledRemainders = (book: EnforcedRiskBook, entries: readonly BeyondCause[]): EnforcedRiskBook => {
  const cancelled = withoutEntries(book, entries);
  return {
    ...cancelled,
    orders: book.orders.filter((order) => cancelled.orders.includes(order) || book.worstFillOf?.(order)),
    extraEntries: book.extraEntries?.filter(
      (entry) =>
        cancelled.extraEntries?.includes(entry) ||
        entry.worstFill ||
        entry.filled ||
        (entry.marketFilled && entry.trigger === undefined),
    ),
  };
};

/**
 * Whether cancelling its order now removes a named resting entry. An amend layer goes with its order; a market
 * layer sharing an order's id has executed or will, whatever that order's cancel does.
 */
const cancellableNow = (book: EnforcedRiskBook, side: PositionSide) => {
  const orderIds = new Set(cancellableEntries(book, side).flatMap((entry) => entry.orderId ?? []));
  return (entry: EnforcedRiskUnknownBracketEntry) =>
    entry.orderId !== undefined &&
    orderIds.has(entry.orderId) &&
    !(book.extraEntries ?? []).some(
      (extra) =>
        extra.marketFilled &&
        extra.trigger === undefined &&
        (extra.id ?? book.reservationOf?.(extra)?.orderId) === entry.orderId &&
        extra.price === entry.price &&
        extra.nativeSize === entry.nativeSize,
    );
};

const sameEntry = (a: EnforcedRiskUnknownBracketEntry, b: EnforcedRiskUnknownBracketEntry) =>
  a.orderId !== undefined || b.orderId !== undefined
    ? a.orderId === b.orderId
    : a.side === b.side && a.price === b.price && a.nativeSize === b.nativeSize && a.filled === b.filled;

/** The text of a lowering edit past the max loss: the entries that fill after it closes the trade, to cancel. */
const lateEntriesText = (entries: readonly EnforcedRiskUnknownBracketEntry[], nearest: number | null) => {
  const pronoun = (count: number) => (count === 1 ? 'it' : 'them');
  const resting = entries.filter((entry) => !entry.filled).map(describeEntry);
  const fills = entries.filter((entry) => entry.filled).map(describeEntry);
  return [
    ...(resting.length === 0
      ? []
      : [
          `The resting ${resting.length === 1 ? 'entry' : 'entries'} ${listed(resting)} would fill after this stop closes the trade, and only a farther stop closes ${pronoun(resting.length)}. Cancel ${pronoun(resting.length)} first.`,
        ]),
    ...(fills.length === 0
      ? []
      : [
          `The ${fills.length === 1 ? 'fill' : 'fills'} ${listed(fills)}, not in the position yet, may open after this stop closes the trade. Retry when the position updates.`,
        ]),
    ...(nearest === null ? [] : [`The nearest stop within the max loss is ${nearest}.`]),
  ].join(' ');
};

/** What a lowering edit that neither a nearer price nor a cancel clears can still do: a stop past the market (R3). */
const PAST_MARKET_TEXT = 'A stop moved past the market closes the trade and goes through.';

/**
 * The `beyondLastStop` text of a stop edit or entry stop amend, naming each entry stranded and, where `cancel` (cancelling
 * them clears the refusal), to cancel it first.
 */
const strandedEntriesText = (
  entries: readonly EnforcedRiskUnknownBracketEntry[] | undefined,
  covering?: number,
  cancel = true,
) => {
  if (!entries?.length) {
    return covering === undefined
      ? REFUSAL_TEXT.beyondLastStop
      : `${REFUSAL_TEXT.beyondLastStop} The nearest stop that keeps every entry covered is ${covering}.`;
  }
  const pronoun = (count: number) => (count === 1 ? 'it' : 'them');
  const resting = entries.filter((entry) => !entry.filled).map(describeEntry);
  const fills = entries.filter((entry) => entry.filled).map(describeEntry);
  return [
    ...(resting.length === 0
      ? []
      : [
          `The resting ${resting.length === 1 ? 'entry' : 'entries'} ${listed(resting)} would fill after the stops close the trade, with no stop loss to close ${pronoun(resting.length)}.${cancel ? ` Cancel ${pronoun(resting.length)} first.` : ''}`,
        ]),
    ...(fills.length === 0
      ? []
      : [
          `The ${fills.length === 1 ? 'fill' : 'fills'} ${listed(fills)}, not in the position yet, may open after the stops close the trade, with no stop loss to close ${pronoun(fills.length)}. Retry when the position updates.`,
        ]),
    ...(covering === undefined
      ? []
      : [`The nearest stop that keeps ${pronoun(entries.length)} covered is ${covering}.`]),
  ].join(' ');
};

/**
 * A closer stop edit refused at the requested price: the price nearest it, on the tick and between it and the old
 * price, that `coveredAt` passes. Search each event interval independently: an unpriced old trigger or a failed
 * interval never hides a later passing interval. Every returned tick is checked by the same forward decision.
 */
const coveringStopPrice = (
  edit: EnforcedRiskStopEdit,
  side: PositionSide,
  tick: number,
  coveredAt: (price: number) => boolean,
  book: EnforcedRiskBook,
): number | null => {
  const isLong = side === PositionSide.Long;
  if (!validPrice(tick)) return null;
  const low = Math.min(edit.fromPrice, edit.toPrice);
  const high = Math.max(edit.fromPrice, edit.toPrice);
  const events: number[] = [low, high, book.referencePrice ?? NaN];
  for (const order of book.orders) {
    events.push(order.price, order.stopLoss ?? NaN, order.extra?.conditionalOrderPrice ?? NaN);
    const worst = book.worstFillOf?.(order);
    if (worst) events.push(worst.price);
    const reserved = book.bracketStopOf?.(order);
    if (typeof reserved === 'number') events.push(reserved);
    events.push(...(book.knownStopsOf?.(order) ?? []));
  }
  for (const entry of book.extraEntries ?? []) {
    events.push(
      entry.price,
      entry.trigger ?? NaN,
      entry.stop ?? NaN,
      entry.latestRest ?? NaN,
      entry.worstFill?.price ?? NaN,
      ...(entry.knownStops ?? []),
    );
  }
  events.push(...Object.values(book.plannedStops ?? {}), ...Object.values(book.farthestBrackets ?? {}));
  const limit = book.orders.find((order) => order.id === edit.orderId)?.extra?.conditionalOrderPrice;
  if (validPrice(limit) && book.policy.kind === 'enforced') {
    events.push(limit / (1 + ((isLong ? -1 : 1) * book.policy.bufferBps) / 10_000));
  }
  const first = Math.floor(low / tick + EPSILON) + 1;
  const last = Math.ceil(high / tick - EPSILON) - 1;
  if (first > last) return null;
  const cuts = new Set([first, last]);
  for (const event of events) {
    if (!Number.isFinite(event) || event < low || event > high) continue;
    for (const k of [Math.floor(event / tick), Math.ceil(event / tick)]) {
      for (const at of [k - 1, k, k + 1]) if (at >= first && at <= last) cuts.add(at);
    }
  }
  const ticks = [...cuts].sort((a, b) => (isLong ? b - a : a - b));
  const fits = (k: number) => coveredAt(roundToNearestMultiple(k * tick, tick));
  for (let i = 0; i < ticks.length; i++) {
    const near = ticks[i];
    if (fits(near)) return roundToNearestMultiple(near * tick, tick);
    const far = ticks[i + 1];
    if (far === undefined || Math.abs(far - near) <= 1 || !fits(far)) continue;
    let failed = near;
    let passed = far;
    while (Math.abs(failed - passed) > 1) {
      const mid = Math.floor((failed + passed) / 2);
      if (fits(mid)) passed = mid;
      else failed = mid;
    }
    const price = roundToNearestMultiple(passed * tick, tick);
    if (coveredAt(price)) return price;
  }
  return null;
};

/** How the edit changes the stop's size; unknown when it is not provably larger and cannot be read. */
const stopSizeChange = ({
  fromNativeSize: from,
  toNativeSize: to,
}: EnforcedRiskStopEdit): 'same' | 'larger' | 'smaller' | 'unknown' => {
  if (from === undefined && to === undefined) return 'same';
  if (to === 'whole') return from === 'whole' ? 'same' : 'larger';
  if (to === undefined || !Number.isFinite(to) || to < 0) return 'unknown';
  if (from === 'whole') return 'smaller';
  if (from === undefined || !Number.isFinite(from) || from < 0) return 'unknown';
  return to > from ? 'larger' : to < from ? 'smaller' : 'same';
};

const sameSizeCloser = (side: PositionSide, edit: EnforcedRiskStopEdit) =>
  stopSizeChange(edit) === 'same' &&
  (side === PositionSide.Long ? edit.toPrice > edit.fromPrice : edit.toPrice < edit.fromPrice);

/** Why the trade cannot be modelled right now, or the trade with the stop at its old price. */
const stopEditDataGap = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  edit: EnforcedRiskStopEdit,
):
  | { reason: 'noPrice' | 'invalidFeeOrBuffer' | ModelUnknown; entries?: readonly EnforcedRiskUnknownBracketEntry[] }
  | { position: SidePosition; before: TradeModel } => {
  if (!book.positionsLoaded) return { reason: 'unknownSize' };
  if (!validPrice(book.referencePrice) || !conversionReady(book.ctx)) return { reason: 'noPrice' };
  if (!costsReady(book.ctx, policy)) return { reason: 'invalidFeeOrBuffer' };
  const position = sidePosition(book, side);
  if (position === null) return { reason: 'unknownSize' };
  const before = modelTrade(book, side, policy, position, {
    stopOverride: { orderId: edit.orderId, price: edit.fromPrice, nativeSize: edit.fromNativeSize },
  });
  return before.unknown ? { reason: before.unknown, entries: before.unknownBracketEntries } : { position, before };
};

/**
 * The smallest lot multiple, from the requested size up, that a smaller stop at `price` may take: the
 * minimum native size that keeps committed loss within `bound`, rounded up to the lot. Loss falls as
 * the stop grows, so a bisection finds it. Null when none up to the old size fits.
 */
const smallestStopSize = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  edit: EnforcedRiskStopEdit,
  fits: (model: TradeModel) => boolean,
): number | null => {
  const lot = book.lotStep;
  const to = edit.toNativeSize;
  if (!validSize(lot) || typeof to !== 'number') return null;
  const sizeOf = (k: number) => roundToNearestMultiple(k * lot, lot);
  const fitsAt = (k: number) =>
    fits(
      modelTrade(book, side, policy, position, {
        stopOverride: { orderId: edit.orderId, price: edit.toPrice, nativeSize: sizeOf(k) },
      }),
    );
  let low = Math.max(0, Math.ceil(to / lot - 1e-9));
  let high: number;
  if (typeof edit.fromNativeSize === 'number') {
    // the old size fitted; a snap never grows past it
    high = Math.floor(edit.fromNativeSize / lot + 1e-9);
    if (high < low || !fitsAt(high)) return null;
  } else {
    // from a whole-position stop: grow until the stop covers enough
    high = Math.max(low, Math.ceil(position.nativeSize / lot - 1e-9), 1);
    for (let i = 0; i < 64 && !fitsAt(high); i++) high *= 2;
    if (!fitsAt(high)) return null;
  }
  if (fitsAt(low)) return sizeOf(low);
  while (high - low > 1) {
    const mid = Math.floor((low + high) / 2);
    if (fitsAt(mid)) high = mid;
    else low = mid;
  }
  return sizeOf(high);
};

/**
 * The entries `model` surely leaves beyond the last stop: found by a view that assumes no bracket it cannot read and
 * none replacing the position's stops (per order or flat, with or without the entries carrying a stop). The whole-
 * position view may find an entry beyond only through another entry's unread bracket, which may not exist. And only
 * where the venue floor's world never closes the trade (round 5): the per-order walk never walks an entry's own
 * bracket before the trade is flat, so it may read beyond an entry that bracket closes.
 */
const surelyBeyond = (model: TradeModel): BeyondCause[] =>
  model.venueFloor === Infinity
    ? Object.entries(model.beyondByView ?? {}).flatMap(([view, causes]) =>
        view.endsWith('wholePosition') ? [] : causes,
      )
    : [];

/** Each working entry `model` holds, walked on its own: every other entry cancelled. */
interface AloneWalk {
  readonly cause: BeyondCause;
  readonly model: TradeModel;
}

/** Walked as they are read, so a caller that stops at the first one it needs walks no more. */
const walkAlone = (
  model: TradeModel,
  walk: (excluded: ReadonlySet<EntrySource>) => TradeModel,
  keep: (cause: BeyondCause) => boolean = () => true,
): Iterable<AloneWalk> => ({
  *[Symbol.iterator]() {
    for (const cause of model.resting ?? []) {
      if (!keep(cause)) continue;
      const excluded = new Set((model.resting ?? []).flatMap((other) => (other === cause ? [] : [other.source])));
      yield { cause, model: walk(excluded) };
    }
  },
});

/** A walked entry whose own bracket cannot be read: it may carry one no farther than the record, or none. */
const bracketUnknownCause = (cause: BeyondCause) => {
  const leg = cause as BeyondCause & Pick<EnforcedRiskWorkingEntry, 'stop' | 'bracketUnread'>;
  return leg.bracketUnread === true || (leg.stop !== null && !validPrice(leg.stop));
};

const foundBeyond = (causes: readonly BeyondCause[] | undefined, cause: BeyondCause) =>
  (causes ?? []).some((found) => found.source === cause.source);

/**
 * The entries the old stop leaves beyond the last stop on their own (review A B1, round 3): surely, walked with every
 * other entry cancelled. Beside others, a walk may find an entry beyond only through their size or bracket, which a
 * cancel removes.
 */
const strandedAlone = (alone: readonly AloneWalk[]): BeyondCause[] =>
  alone.flatMap(({ cause, model }) => (foundBeyond(surelyBeyond(model), cause) ? [cause] : []));

/**
 * Each walk once per decision, by the entries it cancels (round 5): the snap search, the cancels and the advice walk the
 * same edit again and again.
 */
const memoWalks = (walk: (excluded: ReadonlySet<EntrySource>) => TradeModel) => {
  const ids = new Map<EntrySource, number>();
  const walks = new Map<string, TradeModel>();
  return (excluded: ReadonlySet<EntrySource> = new Set()): TradeModel => {
    const key = [...excluded]
      .map((source) => {
        if (!ids.has(source)) ids.set(source, ids.size);
        return ids.get(source) as number;
      })
      .sort((a, b) => a - b)
      .join();
    let model = walks.get(key);
    if (model === undefined) walks.set(key, (model = walk(excluded)));
    return model;
  };
};

/**
 * The entries a view of `now` finds beyond the last stop that the same view of `was` did not, unless `already`
 * stranded (review A B2). The whole-position view of `was` never counts: it may over-read an entry as beyond, and the
 * edit can then strand it for real (round 3b). With `alone`, also each entry a view finds beyond walked on its own after the edit where the
 * same view of it on its own before did not: beside others, a view may blame entries the edit then strands in the world
 * where the others are cancelled (review A B1, round 3). A `was` reading with stops set aside past the flat credits nothing:
 * it lists entries as beyond that the edit then strands for real (#4302 review B).
 */
const newlyBeyond = (
  was: TradeModel,
  now: TradeModel,
  already: readonly BeyondCause[],
  same: (a: BeyondCause, b: BeyondCause) => boolean = (a, b) => a.source === b.source,
  alone?: { readonly was: readonly AloneWalk[]; readonly now: Iterable<AloneWalk> },
  firstOnly = false,
): BeyondCause[] => {
  const found: BeyondCause[] = [];
  for (const { cause, model } of alone?.now ?? []) {
    if (already.some((old) => same(old, cause))) continue;
    const old = alone?.was.find((walk) => same(walk.cause, cause));
    const fresh =
      model.unknown !== undefined ||
      old?.model.unknown !== undefined ||
      Object.entries(model.beyondByView ?? {}).some(
        ([view, causes]) =>
          foundBeyond(causes, cause) &&
          !(old && !old.model.flatDroppedStops && foundBeyond(old.model.beyondByView?.[view], old.cause)),
      );
    if (fresh) found.push(cause);
    if (firstOnly && found.length > 0) return found;
  }
  for (const [view, causes] of Object.entries(now.beyondByView ?? {})) {
    // the whole-position view may over-read an entry as beyond; that never credits it as stranded already (round 3b)
    const credited = !view.endsWith('wholePosition') && !was.flatDroppedStops;
    const before = [...already, ...(credited ? (was.beyondByView?.[view] ?? []) : [])];
    for (const cause of causes) {
      if (!before.some((old) => same(old, cause)) && !found.some((seen) => seen.source === cause.source))
        found.push(cause);
    }
  }
  return found;
};

/**
 * A stop edit closer, or larger and not farther, with entries resting on the side. It strands an entry anew where one of
 * the walk's views finds that entry beyond the last stop and the same view of the old stop did not, or where a view of
 * that entry on its own (every other cancelled) does and the same view of it on its own before did not, unless the old
 * stop already left it beyond on its own; or where, with those already stranded set aside (as if cancelled), the walk
 * finds any beyond (review A B2: an entry already stranded never refuses the edit by itself; one found beyond only
 * through a bracket that may not exist is judged; round 3, B1: only on its own, since beside others a walk may blame an
 * entry for their size or bracket).
 * With them set aside, committed loss must also stay within `max(maxLoss, boundBefore)` (review B B1: a nearer stop can
 * close the trade before an entry fills, leaving only a farther stop to close it; round 5: the bound is the venue floor,
 * never the committed loss before). A stop that exits at the market moved closer at its size across no price where an
 * entry may fill passes outright (`crossesNoFill`). Otherwise UI edits
 * snap to the nearest tick between the old and new price that does neither, and programmatic edits refuse, naming the
 * entries stranded. The text offers only what the gate then admits: cancelling them where that clears the edit outright,
 * the nearest passing price, or else a stop past the market (round 3b).
 */
const decideLoweringStopEdit = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  before: TradeModel,
  edit: EnforcedRiskStopEdit,
  mode: 'snap' | 'refuse',
  walkAt: (price: number, excludeEntries?: ReadonlySet<EntrySource>) => TradeModel,
): EnforcedRiskStopEditDecision => {
  const larger = stopSizeChange(edit) === 'larger';
  const walkFrom = memoWalks((excludeEntries) =>
    excludeEntries.size === 0
      ? before
      : modelTrade(book, side, policy, position, {
          stopOverride: { orderId: edit.orderId, price: edit.fromPrice, nativeSize: edit.fromNativeSize },
          excludeEntries,
        }),
  );
  const aloneWas = [...walkAlone(before, walkFrom)];
  const already = strandedAlone(aloneWas);
  // Left beyond only because its bracket cannot be read, an entry may still carry one, strictly past its fill and no
  // farther than the record. Set aside, the edit went unjudged in that world (TEAL-494): each check walks it there too,
  // its bracket at the record.
  const recorded = side === PositionSide.Long ? book.farthestBrackets?.long : book.farthestBrackets?.short;
  const mayCarry = (cause: BeyondCause) => {
    const { price, trigger } = cause as BeyondCause & EnforcedRiskLeg;
    if (!validPrice(recorded)) return false;
    const past = (at: number) => (side === PositionSide.Long ? recorded < at : recorded > at);
    return past(price) && (trigger === undefined || past(trigger));
  };
  const unread = new Set(
    already.filter((cause) => bracketUnknownCause(cause) && mayCarry(cause)).map((cause) => cause.source),
  );
  const stranded = new Set(already.flatMap((cause) => (unread.has(cause.source) ? [] : [cause.source])));
  const walkCarrying = (price: number, nativeSize: EnforcedRiskStopEdit['toNativeSize']) =>
    memoWalks((excludeEntries) =>
      modelTrade(book, side, policy, position, {
        stopOverride: { orderId: edit.orderId, price, nativeSize },
        ...(excludeEntries.size > 0 ? { excludeEntries } : {}),
        unreadBracketsAt: unread,
      }),
    );
  const carryingWalks = new Map<number, (excluded?: ReadonlySet<EntrySource>) => TradeModel>();
  const carriedFrom = walkCarrying(edit.fromPrice, edit.fromNativeSize);
  /** The edit at `price` with each entry left beyond only by its unread bracket carrying it at the record. */
  const restAt = (price: number, excluded: ReadonlySet<EntrySource>) => {
    if (unread.size === 0) return walkAt(price, excluded);
    let walks = carryingWalks.get(price);
    if (walks === undefined) carryingWalks.set(price, (walks = walkCarrying(price, edit.toNativeSize)));
    return walks(excluded);
  };
  const restFrom = (excluded: ReadonlySet<EntrySource>) =>
    unread.size === 0 ? walkFrom(excluded) : carriedFrom(excluded);
  const isLong = side === PositionSide.Long;
  const marketExit = (price: number) =>
    price * (isLong ? 1 - policy.bufferBps / 10_000 : 1 + policy.bufferBps / 10_000);
  const limit = book.orders.find((order) => order.id === edit.orderId)?.extra?.conditionalOrderPrice;
  /**
   * At the same size, a stop that exits at the market moved closer across no price where an entry may fill (round 5):
   * in every venue world it fires first, at an exit no worse than any stop it now fires before, and nothing fills in
   * between, so past the old price the venue holds the same lots and stops, having lost no more. It passes whatever the
   * walk's views read. A stop-limit that exits at its limit may close more there, which a farther stop would have closed
   * better (review A N2), and one crossing an entry may close the trade before the entry's bracket replaces it (B1).
   */
  const crossesNoFill = (price: number, at: TradeModel) =>
    stopSizeChange(edit) === 'same' &&
    before.overrideStopPriced &&
    at.overrideStopPriced &&
    !at.unknown &&
    !(validPrice(limit) && (isLong ? limit < marketExit(price) : limit > marketExit(price))) &&
    // an entry at the old price may fill after the stop there in the old book too: only past it to the new one crosses
    !(before.entryFills ?? []).some(([own, latest]) => {
      const [low, high] = [Math.min(own, latest), Math.max(own, latest)];
      return isLong ? high > edit.fromPrice && low <= price : low < edit.fromPrice && high >= price;
    });
  /**
   * The edit at `price`, with `cancelled` cancelled first; `fits` when it strands nothing anew within the loss bound.
   * `fitsOnly`: decided at the first view that refuses it, for the snap search and the advice checks.
   */
  const judge = (price: number, cancelled: ReadonlySet<EntrySource> = new Set(), fitsOnly = false) => {
    const all = walkAt(price, cancelled);
    if (crossesNoFill(price, all)) return { rest: all, fresh: [], strands: false, fits: true };
    const setAside = new Set([...stranded, ...cancelled]);
    const rest = restAt(price, setAside);
    const restWas = restFrom(setAside);
    // the world where each unread bracket is absent, those entries set aside, is judged too: carrying a bracket never
    // loosens the check (TEAL-494)
    const absentAside = new Set([...setAside, ...unread]);
    const worlds: (readonly [TradeModel, TradeModel])[] = [
      [rest, restWas],
      ...(unread.size === 0 ? [] : [[walkAt(price, absentAside), walkFrom(absentAside)] as const]),
    ];
    const known = !all.unknown && worlds.every(([now]) => !now.unknown && now.overrideStopPriced);
    // unbounded after, only a trade that stays partly stopped passes, and only while its stopped part keeps the bound: an
    // unbounded reading from tied prices or from entries beyond the last stop never does (review B B2, round 4), nor one
    // the venue may close before (round 5: an entry's bracket may close the rest, and the edit may raise that). Unstopped
    // before only because this stop-limit's limit was on the wrong side counts as stopped in no part (TEAL-493).
    const withinLoss = worlds.every(([now, was]) =>
      Number.isFinite(now.committedLoss)
        ? now.committedLoss <= Math.max(now.maxLoss, boundBefore(was, Infinity)) + LOSS_EPSILON
        : now.stopState === 'partially' &&
          (was.stopState === 'partially' || (was.stopState === 'none' && was.overrideStopProtectsNothing === true)) &&
          was.venueFloor === Infinity &&
          coversEveryEntry(now) &&
          Number.isFinite(stoppedLoss(now)) &&
          Number.isFinite(stoppedLoss(was)) &&
          stoppedLoss(now) <= Math.max(now.maxLoss, stoppedLoss(was)) + LOSS_EPSILON,
    );
    // with those set aside, the old stop left every entry covered and the new one does not, naming none
    const unnamed = worlds.some(([now, was]) => coversEveryEntry(was) && !coversEveryEntry(now));
    const refused = { rest, fresh: [], strands: true, fits: false };
    if (fitsOnly && (!known || !withinLoss || unnamed)) return refused;
    const was = walkFrom(cancelled);
    const restFresh = known
      ? worlds
          .flatMap(([now, before]) => newlyBeyond(before, now, already))
          .filter((cause, k, found) => found.findIndex((other) => other.source === cause.source) === k)
      : [];
    if (fitsOnly && (restFresh.length > 0 || newlyBeyond(was, all, already).length > 0)) return refused;
    // each entry walked on its own only once the other views pass it, and only where it is not cancelled
    const aloneNow = walkAlone(
      before,
      (excluded) => walkAt(price, excluded),
      (cause) => !cancelled.has(cause.source),
    );
    const fresh = known
      ? [...newlyBeyond(was, all, already, undefined, { was: aloneWas, now: aloneNow }, fitsOnly), ...restFresh]
      : [];
    const strands = !known || fresh.length > 0 || unnamed;
    return { rest, fresh, strands, fits: !strands && withinLoss };
  };
  const after = judge(edit.toPrice);
  if (after.rest.unknown) {
    const entries = after.rest.unknownBracketEntries;
    return withEntries(
      refuseLowering(larger)(after.rest.unknown, refusalMessage(after.rest.unknown, entries)),
      entries,
    );
  }
  if (after.fits) return { kind: 'allow' };
  const searchBudget: ExactBudget = { steps: MAX_EXACT_STEPS };
  const nearest = coveringStopPrice(
    edit,
    side,
    book.ctx.market.precision.price,
    (price) => {
      const at = walkAt(price);
      // Exact loss alone cannot clear a stop the public gate cannot price or an unread bracket.
      if (!at.overrideStopPriced || at.unknown) return false;
      return judge(price, undefined, true).fits || exactlyAdmits(book, side, { ...edit, toPrice: price }, searchBudget);
    },
    book,
  );
  if (mode === 'snap' && nearest !== null) return { kind: 'snap', price: nearest };
  const prefix = larger ? 'Stop not made larger' : 'Stop not moved';
  if (after.strands) {
    // what each cancel leaves stranded anew, until cancelling them all clears it, less any the others make unnecessary
    const found: BeyondCause[] = [];
    for (let round = 0; round < 8; round++) {
      const cancelled = new Set(found.map((cause) => cause.source));
      const at = judge(edit.toPrice, cancelled);
      if (!at.strands) break;
      const setAside = new Set([...stranded, ...cancelled]);
      const fresh = [
        ...at.fresh,
        ...(entriesToClear((excluded) => restAt(edit.toPrice, excluded), setAside) ?? []),
        ...(unread.size === 0
          ? []
          : (entriesToClear((excluded) => walkAt(edit.toPrice, excluded), new Set([...setAside, ...unread])) ?? [])),
      ].filter(
        (cause, k, all) => !cancelled.has(cause.source) && all.findIndex((c) => c.source === cause.source) === k,
      );
      if (fresh.length === 0) break;
      found.push(...fresh);
    }
    const clears = (cancelled: ReadonlySet<EntrySource>) => !judge(edit.toPrice, cancelled).strands;
    const named = clears(new Set(found.map((cause) => cause.source))) ? minimalCancel(found, new Set(), clears) : found;
    const entries = named.map((cause) => cause.named);
    // the text offers only what the gate then admits: the cancel where it clears the edit outright (a stop-limit may
    // still be past the max loss), the nearest passing price, or else a stop past the market
    const cancel = named.length > 0 && judge(edit.toPrice, new Set(named.map((cause) => cause.source)), true).fits;
    return {
      kind: 'refuse',
      reason: 'beyondLastStop',
      maxLossPrice: null,
      messageInfo: {
        kind: 'stopEntriesStranded',
        params: {
          action: larger ? 'makeLarger' : 'move',
          entries,
          ...(nearest === null ? {} : { covering: nearest }),
          cancel,
          pastMarket: !cancel && nearest === null,
        },
      },
      message: `${prefix}. ${strandedEntriesText(entries, nearest ?? undefined, cancel)}${
        cancel || nearest !== null ? '' : ` ${PAST_MARKET_TEXT}`
      }`,
      ...(entries.length > 0 ? { unknownBracketEntries: entries } : {}),
    };
  }
  // the entries that fill once this stop has closed the trade: cancelling them brings it back within the max loss
  const fitsWithout = (cancelled: ReadonlySet<EntrySource>) => judge(edit.toPrice, cancelled, true).fits;
  // a market send in flight fills at once, never after the stop, and nobody can cancel it (round 6)
  const others = (after.rest.resting ?? []).filter((cause) => !stranded.has(cause.source) && mayRest(book, cause));
  const late = fitsWithout(new Set(others.map((cause) => cause.source)))
    ? minimalCancel(others, new Set(), fitsWithout).map((cause) => cause.named)
    : [];
  return {
    kind: 'refuse',
    reason: 'exceedsMaxLoss',
    maxLossPrice: nearest,
    messageInfo: {
      kind: 'stopLoweringExceedsMaxLoss',
      params: { action: larger ? 'makeLarger' : 'move', entries: late, nearest },
    },
    message: `${prefix}: that price risks more than the max loss. ${
      late.length > 0 || nearest !== null ? lateEntriesText(late, nearest) : PAST_MARKET_TEXT
    }`,
    ...(late.length > 0 ? { unknownBracketEntries: late } : {}),
  };
};

/**
 * Every price on the side where a working or reserved entry may fill on the walk, as one range per entry: its own
 * terms, a trigger, older terms it may still rest at and its worst fill's level. What fills at once (a heard fill, a
 * market send) has none. Null where any such price cannot be read.
 */
const entryFillRanges = (book: EnforcedRiskBook, side: PositionSide): (readonly [number, number])[] | null => {
  const entrySide = entrySideOf(side);
  type Terms = Pick<EnforcedRiskWorkingEntry, 'price' | 'marketFilled' | 'trigger' | 'worstFill' | 'latestRest'>;
  const terms: Terms[] = [];
  for (const order of book.orders) {
    if (!isWorkingOpeningOrder(order, entrySide, book.legOf) || book.nativeRemaining(order) === 0) continue;
    const triggered = order.type !== OrderType.Limit && order.type !== OrderType.Market;
    const limit = triggered ? order.extra?.conditionalOrderPrice : undefined;
    const worstFill = book.worstFillOf?.(order);
    terms.push({
      price: validPrice(limit) ? limit : order.price,
      marketFilled: order.type !== OrderType.Limit && !validPrice(limit),
      ...(triggered ? { trigger: order.price } : {}),
      ...(worstFill ? { worstFill } : {}),
    });
  }
  for (const entry of book.extraEntries ?? []) {
    if (entry.side === entrySide && !entry.closeOnly && !entry.filled && entry.nativeSize !== 0) terms.push(entry);
  }
  const ranges: [number, number][] = [];
  for (const { price, marketFilled, trigger, worstFill, latestRest } of terms) {
    const places: number[] = [];
    if (trigger !== undefined) {
      if (!validPrice(trigger)) return null;
      places.push(trigger);
    }
    // a market leg with no trigger fills at once, at the market
    if (validPrice(price)) {
      if (!marketFilled || trigger !== undefined) places.push(price);
    } else if (!marketFilled) return null;
    if (worstFill) {
      if (!validPrice(worstFill.price)) return null;
      if (!worstFill.marketFilled) places.push(worstFill.price);
    }
    if (latestRest !== undefined) {
      if (Number.isNaN(latestRest) || (Number.isFinite(latestRest) && latestRest <= 0)) return null;
      if (Number.isFinite(latestRest)) places.push(latestRest);
    }
    if (places.length > 0) ranges.push([Math.min(...places), Math.max(...places)]);
  }
  return ranges;
};

/**
 * A stop moved closer, strictly risk-reducing (Sam's rule B): a working reduce-only (or whole) stop moved toward the
 * market on its loss side at the same size, exiting at the market there (no limit, or one within the buffer of its new
 * trigger and on its loss side), across no price where an entry may fill. In every venue world it then fires first, at
 * an exit no worse than any stop it now fires before, and nothing fills in between (round 5's `crossesNoFill`, read
 * from the book alone). `decideStopEdit` admits it where the model cannot judge it. A smaller stop, a limit left worse
 * than the market, or an entry crossed, which that stop may strand past the last stop (review A of #4216), is not.
 */
const isStopCloser = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  edit: EnforcedRiskStopEdit,
): boolean => {
  const { fromPrice, toPrice } = edit;
  const isLong = side === PositionSide.Long;
  if (
    stopSizeChange(edit) !== 'same' ||
    !validPrice(fromPrice) ||
    !validPrice(toPrice) ||
    !(isLong ? toPrice > fromPrice : toPrice < fromPrice)
  ) {
    return false;
  }
  const stop = book.orders.find((order) => order.id === edit.orderId);
  if (
    stop === undefined ||
    stop.side === entrySideOf(side) ||
    stop.type === OrderType.Limit ||
    stop.type === OrderType.Market ||
    !WORKING_STOP.has(stop.status) ||
    !(stop.reduceOnly || stop.close === true || stop.amount === 0)
  ) {
    return false;
  }
  const reference = book.referencePrice;
  const limit = stop.extra?.conditionalOrderPrice;
  if (validPrice(limit)) {
    // only a known market tells a limit beyond it, which would rest unfilled; an unreadable buffer reads as none
    if (!validPrice(reference) || !(isLong ? toPrice < reference : toPrice > reference)) return false;
    const buffer = Number.isFinite(policy.bufferBps) && policy.bufferBps > 0 ? policy.bufferBps / 10_000 : 0;
    const marketExit = toPrice * (isLong ? 1 - buffer : 1 + buffer);
    if (isLong ? limit < marketExit || limit > toPrice : limit > marketExit || limit < toPrice) return false;
  }
  const fills = entryFillRanges(book, side);
  return (
    fills !== null &&
    // an entry at the old price fills after the stop there in the old book too: only past it to the new one crosses
    !fills.some(([low, high]) => (isLong ? high > fromPrice && low <= toPrice : low < fromPrice && high >= toPrice))
  );
};

/** Entries, and sized stops a bracket may replace, past which the venue's worlds are not listed (TEAL-491). */
const MAX_EXACT_ENTRIES = 4;
const MAX_EXACT_SIZED_STOPS = 3;
/**
 * Walk steps one decision spends listing worlds, past which they are not priced: each world is walked in every order at
 * its ties and of its fills at once, each step once per fill configuration, and an opening's cap walks every size it
 * tries.
 */
const MAX_EXACT_STEPS = 60_000;
/** What is left of an admission check or search's `MAX_EXACT_STEPS`, shared by its listings. */
type ExactBudget = { steps: number };

type ExactStop = {
  readonly id: string;
  readonly price: number;
  readonly exit: number;
  readonly size: number | 'whole';
  readonly bracket: boolean;
  readonly position?: true;
};
/**
 * `price`: where it fills on the walk, undefined for what fills at once (held from the start where it fills at all).
 * `index`: its bit in a world's `kept` mask, undefined where it surely fills (a heard fill). `partial`: it may fill
 * anything from one lot to its size, the rest never filling (a send in flight, the opening, or a resting entry the
 * trader cancels once part has filled).
 */
type ExactEntry = {
  readonly id: string;
  readonly index?: number;
  readonly price?: number;
  readonly fillPrice: number;
  readonly size: number;
  readonly partial: boolean;
  readonly bracket?: number;
};
/**
 * How a filled entry's bracket applies: closing its own size (Partial), or as a Full bracket replacing the whole stops,
 * earlier Full brackets and the sized stops in `replaces`. `keepsPartials`: earlier Partial brackets keep working beside
 * it, as on Bybit; otherwise it replaces them too (TEAL-559).
 */
type ExactScope = 'perOrder' | { readonly replaces: ReadonlySet<string>; readonly keepsPartials: boolean };
/**
 * What a flat trade drops besides position-scoped venue stops: nothing, its position-scoped (Full) brackets, or every
 * bracket (Bybit cancels Partial TP/SL with the position too, TEAL-587).
 */
type ExactDrop = 'none' | 'position' | 'all';
/**
 * A quantity in each of a world's fill configurations: first every entry that may fill in part filled wholly, then each
 * such entry alone filled at one lot. With the same flattening branches, total held and each stop's closed size are
 * affine. A fully closed trade realizes every entry's cost basis, so its loss is affine too (`affineMost`).
 */
type ExactConfigs = readonly number[];
/**
 * The fills a walk stands for once a sized stop has flattened some and not others: that part of the fill box, by its
 * corners. Undefined: every fill. `weights` read an affine quantity at a corner from its value in each configuration;
 * `tight` marks the sides it lies on, the box's first and then one per cut (`cuts`).
 */
type ExactFills =
  | { readonly corners: readonly { readonly weights: ExactConfigs; readonly tight: number }[]; readonly cuts: number }
  | undefined;
/** One bounded order's loss in each fill configuration, over the fills it stands for. */
interface ExactLeaf {
  readonly total: ExactConfigs;
  readonly fills: ExactFills;
}
/**
 * One venue world: the entries kept (`kept`, a mask over the book's entries), the order its fills at once execute in
 * (`order`), each bracket's scope and what a flat trade drops. `loss`: its worst over every order at its ties and every
 * fill size, Infinity where one leaves size open. `leaves`: each bounded order's loss in each fill configuration.
 * `partial`: some kept entry may fill in part. `stranded`: the most of each lot (`position`, or an entry's) any order
 * leaves open, and `closed` the most its stops realize in any order, both with every entry filled wholly.
 */
interface ExactWorld {
  readonly kept: number;
  readonly order: string;
  readonly scopes: ReadonlyMap<string, ExactScope>;
  readonly drop: ExactDrop;
  readonly loss: number;
  readonly leaves: readonly ExactLeaf[];
  readonly partial: boolean;
  readonly closed: number;
  readonly stranded: ReadonlyMap<string, number>;
  /** The choices the walk met, as bits (`choicesOf`): a world that makes the same of these walks the same. */
  readonly met: number;
}

const affineAt = (values: ExactConfigs, weights: ExactConfigs): number =>
  values.reduce((sum, value, c) => sum + value * weights[c], 0);
/** The most an affine quantity reaches over `fills`, from its value in each configuration (`ExactConfigs`). */
const affineMost = (values: ExactConfigs, fills?: ExactFills): number =>
  fills
    ? fills.corners.reduce((most, { weights }) => Math.max(most, affineAt(values, weights)), -Infinity)
    : values.reduce((most, value, c) => (c === 0 ? most : most + Math.max(0, value - values[0])), values[0]);
/** The least, likewise. */
const affineLeast = (values: ExactConfigs, fills?: ExactFills): number =>
  fills
    ? fills.corners.reduce((least, { weights }) => Math.min(least, affineAt(values, weights)), Infinity)
    : values.reduce((least, value, c) => (c === 0 ? least : least + Math.min(0, value - values[0])), values[0]);
/** Every fill of `parts` entries, each at its size or one lot. */
const everyFill = (parts: number): NonNullable<ExactFills> => ({
  corners: Array.from({ length: 1 << parts }, (_, lots) => {
    const inPart = Array.from({ length: parts }, (_, i) => (lots >> i) & 1);
    return {
      weights: [1 - inPart.reduce((sum, weight) => sum + weight, 0), ...inPart],
      tight: inPart.reduce((sides, weight, i) => sides | (1 << (2 * i + weight)), 0),
    };
  }),
  cuts: 0,
});
/** The part of `fills` where an affine quantity is at most nothing (`sign` 1) or at least nothing (-1). */
const fillsWhere = (values: ExactConfigs, sign: 1 | -1, fills: ExactFills): NonNullable<ExactFills> => {
  const parts = values.length - 1;
  const { corners, cuts } = fills ?? everyFill(parts);
  const cut = 1 << (2 * parts + cuts);
  const read = corners.map((corner) => ({ ...corner, at: sign * affineAt(values, corner.weights) }));
  const outside = read.filter(({ at }) => at > EPSILON);
  const inside = read.filter(({ at }) => at <= EPSILON);
  const kept = inside.map(({ weights, tight, at }) => ({ weights, tight: at < -EPSILON ? tight : tight | cut }));
  for (const from of inside) {
    if (from.at >= -EPSILON) continue;
    for (const to of outside) {
      // only an edge crosses at a corner: its ends share every side but one
      let shared = from.tight & to.tight;
      const tight = shared | cut;
      let sides = 0;
      for (; shared !== 0; shared &= shared - 1) sides++;
      if (sides < parts - 1) continue;
      const share = from.at / (from.at - to.at);
      kept.push({ weights: from.weights.map((weight, c) => weight + (to.weights[c] - weight) * share), tight });
    }
  }
  return { corners: kept, cuts: cuts + 1 };
};

/** Every order of `items`. */
const orderings = <T>(items: readonly T[]): T[][] =>
  items.length <= 1
    ? [[...items]]
    : items.flatMap((item, i) =>
        orderings([...items.slice(0, i), ...items.slice(i + 1)]).map((rest) => [item, ...rest]),
      );

/**
 * The venue's worlds (TEAL-491), on a book whose every order the venue holds as the book shows it: venue stops, resting
 * limit entries on the loss side and market sends in flight, each entry's own bracket known (or known to be none),
 * nothing reserved at other terms, amended unanswered or filled unheard. A world is the entries the trader keeps (any
 * resting one may be cancelled, and a send in flight may never fill), the order what fills at once executes in (the
 * bracket of whichever fills last may govern every lot), how a filled entry's bracket applies (closing its own size, or
 * replacing the whole stops, earlier Full brackets, any set of the sized stops and earlier Partial brackets unless it
 * keeps them) and what a flat trade drops (nothing, position-scoped Full brackets, or every bracket, as Bybit cancels
 * Partial TP/SL with the position; standalone stops survive). Price walks toward the stops, filling each entry it reaches
 * and firing each stop, and a fired stop is gone. A same-size closer proof also lists single-term reservations and
 * interleaves indivisible at-once fills with immediate stops at the reference, keeping the world's relative fill order.
 * At a tied price every order of its other events is walked.
 * Normalized position scope is cancelled on flat; standalone stops survive. Missing scope supplies no new evidence.
 *
 * Each kept entry but a heard fill may fill only in part, the rest never filling: a sized stop (or a bracket left
 * standing once flat) then closes the trade where the whole fill would not, and drops what a flat drops. Each world is
 * walked in every fill configuration (`ExactConfigs`) at once. Where a stop flattens some fills and not others, the walk
 * splits there and each part of the fills goes on alone (`ExactFills`, TEAL-559), so each order's loss is affine over its
 * part and its worst is at a corner. A resting entry that may fill in part at a stop's or bracket's own price, the rest
 * after it, is not listed, nor a book whose worlds exceed the work budget. Undefined too where the book is not such a
 * book or its worlds are past the bounds above: the strict walk then decides alone.
 */
const exactVenueWorlds = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  override?: { readonly orderId: string; readonly price: number; readonly nativeSize?: EnforcedRiskStopSize },
  /** An opening with its own attached stop as its bracket, if any: held from the start, or resting on the loss side. */
  opening?: { readonly legs: readonly EnforcedRiskLeg[]; readonly attachedStop?: number },
  budget: ExactBudget = { steps: MAX_EXACT_STEPS },
  /** Additional entry worlds used only for a same-size closer proof. */
  closerTerms = false,
):
  | { readonly worlds: readonly ExactWorld[]; readonly sized: ReadonlySet<string>; readonly maxLoss: number }
  | undefined => {
  const { ctx } = book;
  const reference = book.referencePrice;
  if (!validPrice(reference)) return undefined;
  const isLong = side === PositionSide.Long;
  const entrySide = entrySideOf(side);
  const minimum = partialMinimumOf(book, side);
  if (minimum !== undefined) {
    // these worlds take every stop as carried out: one that may be too small leaves it to the walk
    const small = (size: number, price: number | null | undefined) =>
      validPrice(price) && isSmallStop(ctx.market, minimum, size, price);
    const smallRow = (order: Order) => {
      const own = override?.orderId === order.id ? override : undefined;
      const size = own?.nativeSize === undefined ? book.nativeRemaining(order) : own.nativeSize;
      const native = size === 'whole' ? 0 : size;
      return order.side === entrySide
        ? small(native, order.stopLoss) || small(native, book.bracketStopOf?.(order))
        : small(native, own ? own.price : order.price);
    };
    if (
      book.orders.some(smallRow) ||
      (book.extraEntries ?? []).some((entry) => small(entry.nativeSize, entry.stop)) ||
      opening?.legs.some((leg) => small(leg.nativeSize, opening.attachedStop))
    )
      return undefined;
  }
  const buffer = policy.bufferBps / 10_000;
  const feeRate = takerFeeOf(ctx);
  /** The least a fill may be; an entry no larger fills wholly or not at all. */
  const lot = book.lotStep;
  const mayPart = (size: number) => !validPrice(lot) || size > lot + EPSILON;
  /** `a` is reached after `b` as price walks toward the stops. */
  const after = (a: number, b: number) => (isLong ? a < b : a > b);
  const marketExit = (price: number) => price * (isLong ? 1 - buffer : 1 + buffer);
  const fee = (size: number, price: number) => Math.abs(positionValueInRiskCurrency(ctx, size, price)) * feeRate;
  const loss = (size: number, entry: number, exit: number) => -pnlInRiskCurrency(ctx, size, entry, exit, isLong);
  const stops: ExactStop[] = [];
  const entries: ExactEntry[] = [];
  let optional = 0;
  let overridden = false;
  let firesAtOnce = false;
  let atOnceTies = false;
  const entryStops = waitingEntryStops(book);
  for (const order of book.orders) {
    if (order.side === entrySide) {
      if (!isWorkingOpeningOrder(order, entrySide, book.legOf)) continue;
      const size = book.nativeRemaining(order);
      if (size === 0) continue;
      if (order.type !== OrderType.Limit || !validPrice(order.price) || !after(order.price, reference))
        return undefined;
      if (!validSize(size) || book.worstFillOf?.(order) || book.bracketUnreadOf?.(order)) return undefined;
      const reserved = book.bracketStopOf?.(order);
      const rowStop = validOrUndefined(order.stopLoss);
      const listed = listedStopOf(side, order, entryStops, override);
      if (isPartlyStopped(listedSizeOf(book, order, entryStops, override), size)) return undefined;
      // the venue holds one bracket the gate can name, or surely none
      let bracket: number | undefined;
      if (reserved === null) {
        if (rowStop !== undefined) return undefined;
      } else if (reserved === undefined) {
        bracket = rowStop ?? listed;
        if (bracket === undefined) return undefined;
      } else {
        if (!validPrice(reserved) || (rowStop !== undefined && rowStop !== reserved)) return undefined;
        bracket = reserved;
      }
      // Repeated evidence of the same bracket is one stop; differing alternatives remain unlistable.
      if ((book.knownStopsOf?.(order) ?? []).some((known) => known !== bracket)) return undefined;
      if (bracket !== undefined && fartherOf(side, bracket, listed) !== bracket) return undefined;
      if (bracket !== undefined && !after(bracket, order.price)) return undefined;
      entries.push({
        id: `entry:${entries.length}`,
        index: optional++,
        price: order.price,
        fillPrice: order.price,
        size,
        partial: mayPart(size),
        ...(bracket === undefined ? {} : { bracket }),
      });
      continue;
    }
    if (order.type === OrderType.Limit || order.type === OrderType.Market) continue;
    const own = override?.orderId === order.id ? override : undefined;
    const isEntryLeg = isWaitingEntryLeg(order, book.orders); // as in the walk (TEAL-1404)
    if (isEntryLeg && own === undefined) continue;
    const full =
      own?.nativeSize === undefined ? order.close === true || order.amount === 0 : own.nativeSize === 'whole';
    if (!(order.reduceOnly || full) || !WORKING_STOP.has(order.status)) continue;
    const ownTrigger = own ? own.price : order.price;
    if (!validPrice(ownTrigger)) return undefined;
    if (isEntryLeg) {
      if (own && pricesEntryStop(book, entrySide, entryStops, order, own)) overridden = true;
      continue;
    }
    // past the market a stop fires at once, first, at the market (TEAL-495); a take profit there is no stop
    const firesNow = !after(ownTrigger, reference);
    if (firesNow && (own || !LOSS_SIDE_STOP.has(order.type))) {
      if (own) return undefined;
      continue;
    }
    const trigger = firesNow ? reference : ownTrigger;
    const limit = order.extra?.conditionalOrderPrice;
    // a limit on the wrong side of its trigger never fills as protection
    if (validPrice(limit) && (isLong ? limit > trigger : limit < trigger)) {
      if (own) overridden = true;
      continue;
    }
    const size = full ? 'whole' : typeof own?.nativeSize === 'number' ? own.nativeSize : book.nativeRemaining(order);
    if (own) overridden = true;
    if (size === 0) continue;
    if (size !== 'whole' && !validSize(size)) return undefined;
    if (firesNow) firesAtOnce = true;
    const buffered = marketExit(trigger);
    // fired at once, a limit short of the market is marketable and fills there
    const exit = !firesNow && validPrice(limit) && (isLong ? limit < buffered : limit > buffered) ? limit : buffered;
    stops.push({
      id: order.id,
      price: trigger,
      exit,
      size,
      bracket: false,
      ...(order.extra?.stopScope === 'position' ? { position: true as const } : {}),
    });
  }
  const extraIds = new Set<string>();
  const extraSends = new Set<string>();
  const addedEntryWorlds =
    closerTerms &&
    (firesAtOnce ||
      (book.extraEntries ?? []).some(
        (entry) => entry.side === entrySide && !entry.closeOnly && entry.nativeSize !== 0 && !entry.marketFilled,
      ));
  for (const entry of book.extraEntries ?? []) {
    if (entry.side !== entrySide || entry.closeOnly || entry.nativeSize === 0) continue;
    if (!validSize(entry.nativeSize) || entry.trigger !== undefined) return undefined;
    if (
      !entry.marketFilled &&
      (!closerTerms || entry.filled || !validPrice(entry.price) || !after(entry.price, reference))
    )
      return undefined;
    if (entry.worstFill || entry.latestRest !== undefined || entry.alternateTerms || entry.bracketUnread)
      return undefined;
    if (addedEntryWorlds) {
      const reservation = book.reservationOf?.(entry);
      for (const id of new Set([entry.id, reservation?.orderId].filter((id) => id !== undefined))) {
        if (extraIds.has(id) || book.orders.some((row) => row.id === id)) return undefined;
        extraIds.add(id);
      }
      if (reservation !== undefined) {
        if (extraSends.has(reservation.sendId)) return undefined;
        extraSends.add(reservation.sendId);
      }
    }
    if (entry.stop === undefined) return undefined;
    const bracket = entry.stop ?? undefined;
    if (bracket !== undefined && !(validPrice(bracket) && after(bracket, entry.marketFilled ? reference : entry.price)))
      return undefined;
    if ((entry.knownStops ?? []).some((known) => known !== bracket)) return undefined;
    const fillPrice = entry.marketFilled
      ? (validPrice(entry.price) ? entry.price : reference) * (isLong ? 1 + buffer : 1 - buffer)
      : entry.price;
    entries.push({
      id: `entry:${entries.length}`,
      ...(entry.filled ? {} : { index: optional++ }),
      fillPrice,
      ...(entry.marketFilled ? {} : { price: entry.price }),
      size: entry.nativeSize,
      partial: !entry.filled && mayPart(entry.nativeSize),
      ...(bracket === undefined ? {} : { bracket }),
    });
  }
  if (opening) {
    const bracket = opening.attachedStop;
    if (bracket !== undefined && !(validPrice(bracket) && after(bracket, reference))) return undefined;
    for (const leg of opening.legs) {
      if (leg.nativeSize === 0) continue;
      if (!validSize(leg.nativeSize) || leg.trigger !== undefined) return undefined;
      if (!leg.marketFilled) {
        if (!validPrice(leg.price) || !after(leg.price, reference)) return undefined;
        if (bracket !== undefined && !after(bracket, leg.price)) return undefined;
      }
      entries.push({
        id: `opening:${entries.length}`,
        ...(leg.marketFilled ? {} : { index: optional++, price: leg.price }),
        fillPrice: leg.marketFilled
          ? (validPrice(leg.price) ? leg.price : reference) * (isLong ? 1 + buffer : 1 - buffer)
          : leg.price,
        size: leg.nativeSize,
        partial: mayPart(leg.nativeSize),
        ...(bracket === undefined ? {} : { bracket }),
      });
    }
  }
  if ((override && !overridden) || stops.length === 0 || entries.length > MAX_EXACT_ENTRIES) return undefined;
  if (firesAtOnce && entries.some((entry) => entry.price === undefined)) {
    if (!closerTerms || entries.some((entry) => entry.price === undefined && entry.partial)) return undefined;
    atOnceTies = true;
  }
  // a part filling at a stop's price before it fires and the rest after it is no world listed here
  const triggers = new Set([...stops.map((stop) => stop.price), ...entries.flatMap((entry) => entry.bracket ?? [])]);
  if (entries.some((entry) => entry.partial && entry.price !== undefined && triggers.has(entry.price)))
    return undefined;
  if (!validPrice(lot) && entries.some((entry) => entry.partial)) return undefined;
  // an inverse trade valued in quote realizes a loss that depends on which lots each stop closes: not affine in the fills
  if (ctx.balanceInQuote && ctx.market.isInverse && entries.some((entry) => entry.partial)) return undefined;
  const sizedIds = stops.flatMap((stop) => (stop.size === 'whole' ? [] : [stop.id]));
  if (sizedIds.length > MAX_EXACT_SIZED_STOPS) return undefined;
  const bracketed = entries.some((entry) => entry.bracket !== undefined);
  const scopeChoices: ExactScope[] = ['perOrder'];
  if (bracketed) {
    for (let set = 0; set < 1 << sizedIds.length; set++) {
      const replaces = new Set(sizedIds.filter((_, i) => set & (1 << i)));
      scopeChoices.push({ replaces, keepsPartials: false }, { replaces, keepsPartials: true });
    }
  }
  const drops: readonly ExactDrop[] = bracketed ? ['none', 'position', 'all'] : ['none'];
  function* bracketScopes(filled: readonly ExactEntry[]): Generator<ReadonlyMap<string, ExactScope>> {
    const [entry, ...rest] = filled.filter((entry) => entry.bracket !== undefined);
    if (entry === undefined) {
      yield new Map();
      return;
    }
    for (const remaining of bracketScopes(rest)) {
      for (const scope of scopeChoices) yield new Map([...remaining, [entry.id, scope]]);
    }
  }
  // a world's choices as bits: whether a flat drops Full brackets and Partial ones, then for each bracketed entry
  // whether its bracket is Full, whether it keeps Partial brackets, and each sized stop it replaces
  const DROPS_FULL = 1;
  const DROPS_PARTIAL = 2;
  const scopeBits = new Map(
    entries.filter((entry) => entry.bracket !== undefined).map((entry, i) => [entry.id, 2 + i * (2 + sizedIds.length)]),
  );
  const choicesOf = (scopes: ReadonlyMap<string, ExactScope>, drop: ExactDrop) => {
    let choices = drop === 'none' ? 0 : drop === 'position' ? DROPS_FULL : DROPS_FULL | DROPS_PARTIAL;
    for (const [id, scope] of scopes) {
      if (scope === 'perOrder') continue;
      const at = scopeBits.get(id)!;
      choices |= (1 | (scope.keepsPartials ? 2 : 0)) << at;
      sizedIds.forEach((sized, i) => (choices |= scope.replaces.has(sized) ? 4 << (at + i) : 0));
    }
    return choices;
  };
  const maxLoss = [
    reference,
    ...stops.map((stop) => stop.exit),
    ...entries.flatMap((entry) => (entry.bracket === undefined ? [] : [marketExit(entry.bracket)])),
  ]
    .map((price) => resolveMaxLoss(book, side, policy.maxLoss, price))
    .reduce((least, value) => Math.min(least, value));
  type WalkStop = Omit<ExactStop, 'size'> & { readonly size: ExactConfigs | 'whole' };
  type WalkLot = { readonly sizes: number[]; readonly price: number; readonly id: string };
  const walkWorld = (
    kept: number,
    order: readonly ExactEntry[],
    filled: readonly ExactEntry[],
    scopes: ReadonlyMap<string, ExactScope>,
    drop: ExactDrop,
  ): ExactWorld => {
    const parts = filled.filter((entry) => entry.partial);
    const configs = parts.length + 1;
    /** An entry's fill in each configuration: whole, but one lot where it alone fills in part. */
    const sizesOf = (entry: ExactEntry): number[] =>
      Array.from({ length: configs }, (_, c) => (c > 0 && parts[c - 1] === entry ? (lot as number) : entry.size));
    const sum = (lots: readonly WalkLot[]) =>
      Array.from({ length: configs }, (_, c) => lots.reduce((total, held) => total + held.sizes[c], 0));
    let met = 0;
    /** A filled entry's bracket joins the stops: its own size, or the whole trade in place of the stops it replaces. */
    const bracketOn = (live: readonly WalkStop[], entry: ExactEntry): readonly WalkStop[] => {
      if (entry.bracket === undefined) return live;
      const scope = scopes.get(entry.id)!;
      const at = scopeBits.get(entry.id)!;
      met |= 1 << at;
      if (scope !== 'perOrder') {
        for (const stop of live) {
          if (stop.bracket) met |= stop.position ? 0 : 2 << at;
          else sizedIds.forEach((id, i) => (met |= id === stop.id ? 4 << (at + i) : 0));
        }
      }
      const own = { id: `bracket:${entry.id}`, price: entry.bracket, exit: marketExit(entry.bracket), bracket: true };
      return scope === 'perOrder'
        ? [...live, { ...own, size: sizesOf(entry) }]
        : [
            ...live.filter((stop) =>
              stop.bracket
                ? scope.keepsPartials && !stop.position
                : stop.size !== 'whole' && !scope.replaces.has(stop.id),
            ),
            { ...own, size: 'whole' as const, position: true },
          ];
    };
    let worst = -Infinity;
    let closedMost = 0;
    const stranded = new Map<string, number>();
    const leaves = new Map<string, ExactLeaf>();
    const walk = (
      lots: readonly WalkLot[],
      total: ExactConfigs,
      live: readonly WalkStop[],
      queue: readonly ExactEntry[],
      fills?: ExactFills,
    ) => {
      budget.steps -= configs;
      if (budget.steps < 0) throw new RangeError('exact venue walk past its bound');
      let price: number | undefined;
      for (const at of [
        ...queue.map((entry) => entry.price ?? (atOnceTies ? reference : undefined)),
        ...live.map((stop) => stop.price),
      ]) {
        if (at !== undefined && (price === undefined || after(price, at))) price = at;
      }
      if (price === undefined) {
        closedMost = Math.max(closedMost, total[0]);
        if (affineMost(sum(lots), fills) > EPSILON) {
          for (const held of lots) {
            if (held.sizes[0] > EPSILON) stranded.set(held.id, Math.max(stranded.get(held.id) ?? 0, held.sizes[0]));
          }
          worst = Infinity;
          return;
        }
        leaves.set(JSON.stringify([total, fills]), { total, fills });
        worst = Math.max(worst, affineMost(total, fills));
        return;
      }
      for (const entry of queue) {
        if ((entry.price ?? (atOnceTies ? reference : undefined)) !== price) continue;
        // Preserve the world's fixed order of at-once fills while stops interleave with them.
        if (entry.price === undefined && entry !== queue.find((other) => other.price === undefined)) continue;
        const sizes = sizesOf(entry);
        walk(
          [...lots, { sizes, price: entry.fillPrice, id: entry.id }],
          total.map((value, c) => value + fee(sizes[c], entry.fillPrice)),
          bracketOn(live, entry),
          queue.filter((other) => other !== entry),
          fills,
        );
      }
      for (const stop of live) {
        if (stop.price !== price) continue;
        const heldSizes = sum(lots);
        const fire = (flat: boolean, fills: ExactFills) => {
          const held = lots.map((lot) => ({ ...lot, sizes: [...lot.sizes] }));
          // a configuration outside `fills` may close more than it holds: the last lot goes below nothing, so every
          // quantity stays affine and its corners read true
          const closed = total.map((value, c) => {
            let left = flat ? heldSizes[c] : (stop.size as ExactConfigs)[c];
            let sum = value + Math.sign(left) * fee(left, stop.exit);
            held.forEach((lot, i) => {
              const take = flat ? lot.sizes[c] : i === held.length - 1 ? left : Math.min(lot.sizes[c], left);
              if (take === 0) return;
              sum += loss(take, lot.price, stop.exit);
              lot.sizes[c] -= take;
              left -= take;
            });
            return sum;
          });
          let rest = live.filter((other) => other !== stop);
          if (flat) {
            for (const other of rest) if (other.bracket) met |= other.position ? DROPS_FULL : DROPS_PARTIAL;
            rest = rest.filter((other) =>
              other.bracket ? drop === 'none' || (drop === 'position' && !other.position) : !other.position,
            );
          }
          walk(
            held.filter((lot) => lot.sizes.some((size) => Math.abs(size) > EPSILON)),
            closed,
            rest,
            queue,
            fills,
          );
        };
        // closing all it holds flattens the trade; where the stop's size does that at some fills only, each part is walked
        const over =
          stop.size === 'whole' ? undefined : heldSizes.map((size, c) => size - (stop.size as ExactConfigs)[c]);
        if (over === undefined || affineMost(over, fills) <= EPSILON) fire(true, fills);
        else if (affineLeast(over, fills) > EPSILON) fire(false, fills);
        else {
          fire(true, fillsWhere(over, 1, fills));
          fire(false, fillsWhere(over, -1, fills));
        }
      }
    };
    const initialOrder = atOnceTies ? [] : order;
    walk(
      [
        ...position.lots.map((lot) => ({
          sizes: Array<number>(configs).fill(lot.size),
          price: lot.price,
          id: 'position',
        })),
        ...initialOrder.map((entry) => ({ sizes: sizesOf(entry), price: entry.fillPrice, id: entry.id })),
      ],
      initialOrder.reduce((total, entry) => {
        const sizes = sizesOf(entry);
        return total.map((value, c) => value + fee(sizes[c], entry.fillPrice));
      }, Array<number>(configs).fill(0)),
      initialOrder.reduce<readonly WalkStop[]>(
        bracketOn,
        stops
          .filter((stop) => !stop.position || position.nativeSize > EPSILON)
          .map((stop) => ({
            ...stop,
            size: stop.size === 'whole' ? stop.size : Array<number>(configs).fill(stop.size),
          })),
      ),
      [...filled.filter((entry) => entry.price !== undefined), ...(atOnceTies ? order : [])],
    );
    return {
      kept,
      order: order.map((entry) => entry.id).join(),
      scopes,
      drop,
      loss: worst,
      leaves: [...leaves.values()],
      partial: configs > 1,
      closed: closedMost,
      stranded,
      met,
    };
  };
  const worlds: ExactWorld[] = [];
  try {
    for (let kept = 0; kept < 1 << optional; kept++) {
      const filled = entries.filter((entry) => entry.index === undefined || kept & (1 << entry.index));
      for (const order of orderings(filled.filter((entry) => entry.price === undefined))) {
        /** The worlds walked, by the choices each met and what it made of them. */
        const walked = new Map<number, Map<number, ExactWorld>>();
        for (const scopes of bracketScopes(filled)) {
          // with no per-order bracket filled, dropping every bracket is the position world again
          const perOrder = [...scopes.values()].includes('perOrder');
          for (const drop of drops)
            if (drop !== 'all' || perOrder) {
              const choices = choicesOf(scopes, drop);
              let same: ExactWorld | undefined;
              for (const [met, made] of walked) same ??= made.get(choices & met);
              if (same && --budget.steps < 0) throw new RangeError('exact venue walk past its bound');
              const world: ExactWorld = same ? { ...same, scopes, drop } : walkWorld(kept, order, filled, scopes, drop);
              if (!same) walked.set(world.met, (walked.get(world.met) ?? new Map()).set(choices & world.met, world));
              worlds.push(world);
              // an opening past the max loss in one world does not fit, whatever the rest read
              if (opening && world.loss > maxLoss + LOSS_EPSILON) return { worlds, sized: new Set(sizedIds), maxLoss };
            }
        }
      }
    }
  } catch (error) {
    if (error instanceof RangeError) return undefined;
    throw error;
  }
  return { worlds, sized: new Set(sizedIds), maxLoss };
};

/**
 * Test seam: the venue worlds a decision on `book` lists for `side` (`exactVenueWorlds`), each with its loss and every
 * bracketed entry's scope, or undefined where the book cannot be listed.
 */
export const listExactVenueWorlds = (
  book: EnforcedRiskBook,
  side: PositionSide,
):
  | readonly {
      readonly loss: number;
      readonly scopes: Readonly<
        Record<string, 'perOrder' | { readonly replaces: readonly string[]; readonly keepsPartials: boolean }>
      >;
    }[]
  | undefined => {
  const { policy, ctx } = book;
  if (policy.kind !== 'enforced' || !book.positionsLoaded || !conversionReady(ctx) || !costsReady(ctx, policy)) {
    return undefined;
  }
  const position = sidePosition(book, side);
  if (position === null) return undefined;
  return exactVenueWorlds(book, side, policy, position)?.worlds.map((world) => ({
    loss: world.loss,
    scopes: Object.fromEntries(
      [...world.scopes].map(([entry, scope]) => [
        entry,
        scope === 'perOrder' ? scope : { replaces: [...scope.replaces].sort(), keepsPartials: scope.keepsPartials },
      ]),
    ),
  }));
};

/**
 * A stop edit the strict walk refuses passes where the venue's worlds can be listed (`exactVenueWorlds`) and none is
 * worse for it (TEAL-491). Each world after the edit is held to the same world before it (the same entries kept, order
 * of fills at once, scope and drop), at every fill size. Bounded, it loses no more than the max loss at any fill, or no
 * more than that world before at any fill: each outcome after (`ExactLeaf`: one order of the ties over the fills it
 * stands for) is matched by some outcome before that loses at least as much at every one of those fills. Different
 * outcomes after may be matched by different ones before (TEAL-559). Unbounded (only for a stop moved closer at its size,
 * or made larger and not farther, and only where no kept entry may fill in part), it was unbounded before, leaves no more
 * of any lot open than that world did, and its stops realize no more than the larger of the max loss and what they
 * realized before. A stop resized between sized and whole is the same world whichever way a bracket would have treated
 * it, held to the less of the two before. The strict walk over-reads where it assumes a bracket replaced the stops before
 * any bracketed entry filled; listing every world reads the venue itself. Where the book before cannot be listed, every
 * world after must be bounded within the max loss (TEAL-525: the budget reads the asked book so).
 */
const exactlyAdmits = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
  budget: ExactBudget = { steps: MAX_EXACT_STEPS },
): boolean => {
  const { policy, ctx } = book;
  if (policy.kind !== 'enforced' || !book.positionsLoaded || !validPrice(book.referencePrice)) return false;
  if (!conversionReady(ctx) || !costsReady(ctx, policy) || !validPrice(edit.toPrice) || !validPrice(edit.fromPrice)) {
    return false;
  }
  const position = sidePosition(book, side);
  if (position === null) return false;
  const was = exactVenueWorlds(
    book,
    side,
    policy,
    position,
    {
      orderId: edit.orderId,
      price: edit.fromPrice,
      nativeSize: edit.fromNativeSize,
    },
    undefined,
    budget,
    sameSizeCloser(side, edit),
  );
  const now = exactVenueWorlds(
    book,
    side,
    policy,
    position,
    {
      orderId: edit.orderId,
      price: edit.toPrice,
      nativeSize: edit.toNativeSize,
    },
    undefined,
    budget,
    sameSizeCloser(side, edit),
  );
  if (now === undefined) return false;
  // where the book before cannot be listed, only an edit that leaves every world within the max loss passes (TEAL-525)
  if (was === undefined) {
    return now.worlds.length > 0 && now.worlds.every((world) => world.loss <= now.maxLoss + LOSS_EPSILON);
  }
  // only a stop moved closer at its size, or made larger and not farther, may leave a world unbounded that already was
  const size = stopSizeChange(edit);
  const lowers =
    size === 'larger'
      ? !(side === PositionSide.Long ? edit.toPrice < edit.fromPrice : edit.toPrice > edit.fromPrice)
      : size === 'same' && (side === PositionSide.Long ? edit.toPrice > edit.fromPrice : edit.toPrice < edit.fromPrice);
  const keyOf = ({ kept, order, scopes, drop }: ExactWorld) =>
    JSON.stringify([
      kept,
      order,
      [...scopes].map(([entry, scope]) => [
        entry,
        scope === 'perOrder'
          ? scope
          : [scope.keepsPartials, [...scope.replaces].filter((id) => was.sized.has(id) && now.sized.has(id)).sort()],
      ]),
      drop,
    ]);
  const before = new Map<string, ExactWorld[]>();
  for (const world of was.worlds) before.set(keyOf(world), [...(before.get(keyOf(world)) ?? []), world]);
  const maxLoss = Math.min(was.maxLoss, now.maxLoss);
  return now.worlds.every((world) => {
    const paired = before.get(keyOf(world));
    if (paired === undefined) return false;
    if (Number.isFinite(world.loss)) {
      if (world.loss <= maxLoss + LOSS_EPSILON) return true;
      // no worse than before at any fill: the configurations line up, the same entries filling in part in both
      return paired.every(
        (old) =>
          old.loss === Infinity ||
          world.leaves.every(({ total, fills }) =>
            old.leaves.some(
              (was) =>
                (was.fills === undefined || JSON.stringify(was.fills) === JSON.stringify(fills)) &&
                affineMost(
                  total.map((value, c) => value - was.total[c]),
                  fills,
                ) <= LOSS_EPSILON,
            ),
          ),
      );
    }
    return (
      lowers &&
      !world.partial &&
      paired.every(
        (old) =>
          old.loss === Infinity &&
          !old.partial &&
          [...world.stranded].every(([lot, size]) => size <= (old.stranded.get(lot) ?? 0) + EPSILON),
      ) &&
      world.closed <= Math.max(maxLoss, Math.min(...paired.map((old) => old.closed))) + LOSS_EPSILON
    );
  });
};

/**
 * A stop moved farther at its size, refused over the max loss or snapped: the farthest tick toward the asked price,
 * past what the strict walk names, that the venue's listed worlds admit (`exactlyAdmits`), by bisection over the ticks
 * with one budget. The price returned is walked; undefined where none past the strict walk's is found.
 */
const exactFarthestStop = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
  decision: Extract<EnforcedRiskStopEditDecision, { kind: 'snap' | 'refuse' }>,
): number | undefined => {
  if (stopSizeChange(edit) !== 'same' || !validPrice(edit.fromPrice) || !validPrice(edit.toPrice)) return undefined;
  if (decision.kind === 'refuse' && decision.reason === 'beyondLastStop') return undefined;
  const isLong = side === PositionSide.Long;
  if (!(isLong ? edit.toPrice < edit.fromPrice : edit.toPrice > edit.fromPrice)) return undefined;
  const tick = book.ctx.market.precision.price;
  if (!validPrice(tick)) return undefined;
  const strict = decision.kind === 'snap' ? decision.price : (decision.maxLossPrice ?? edit.fromPrice);
  const direction = isLong ? -1 : 1;
  const priceAt = (ticks: number) => roundToNearestMultiple(strict + direction * ticks * tick, tick);
  const budget: ExactBudget = { steps: MAX_EXACT_STEPS };
  // past a stop-limit's kept limit the stop protects nothing and the edit refuses, though the listing, which drops such
  // a stop, may admit it there (TEAL-493)
  const limit = book.orders.find((order) => order.id === edit.orderId)?.extra?.conditionalOrderPrice;
  const pastLimit = (price: number) => validPrice(limit) && (isLong ? limit > price : limit < price);
  // lo: ticks past the strict price known to pass (0: the strict price); hi: the most that might
  let lo = 0;
  let hi = Math.floor(Math.abs(edit.toPrice - strict) / tick - EPSILON);
  while (lo < hi && budget.steps > 0) {
    const mid = Math.ceil((lo + hi) / 2);
    if (!pastLimit(priceAt(mid)) && exactlyAdmits(book, side, { ...edit, toPrice: priceAt(mid) }, budget)) lo = mid;
    else hi = mid - 1;
  }
  return lo > 0 ? priceAt(lo) : undefined;
};

/**
 * A smaller stop refused over the max loss: the smallest lot multiple from the asked size up, short of the old size
 * where that is sized, that the venue's listed worlds admit (`exactlyAdmits`, TEAL-525), by bisection with one budget.
 * The size returned is walked; undefined where none is found, or the strict walk already named one.
 */
const exactSmallestStop = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
  decision: Extract<EnforcedRiskStopEditDecision, { kind: 'snap' | 'refuse' }>,
): number | undefined => {
  if (stopSizeChange(edit) !== 'smaller' || typeof edit.toNativeSize !== 'number') return undefined;
  if (decision.kind === 'snap' || decision.reason === 'beyondLastStop') return undefined;
  const lot = book.lotStep;
  const position = sidePosition(book, side);
  if (!validSize(lot) || position === null) return undefined;
  const budget: ExactBudget = { steps: MAX_EXACT_STEPS };
  const sizeOf = (k: number) => roundToNearestMultiple(k * lot, lot);
  const admitsAt = (k: number) => exactlyAdmits(book, side, { ...edit, toNativeSize: sizeOf(k) }, budget);
  // lo: lots known to fall short (the asked size's, below which no snap goes); hi: lots that pass
  let lo = Math.max(0, Math.ceil(edit.toNativeSize / lot - 1e-9)) - 1;
  let hi =
    typeof edit.fromNativeSize === 'number'
      ? Math.floor(edit.fromNativeSize / lot + 1e-9) - 1
      : Math.max(lo + 1, Math.ceil(position.nativeSize / lot - 1e-9), 1);
  if (hi <= lo || !admitsAt(hi)) {
    if (typeof edit.fromNativeSize === 'number') return undefined;
    // from a whole-position stop: grow until the stop covers enough, as the strict search does
    let found = false;
    for (let i = 0; i < 8 && budget.steps > 0 && !found; i++) {
      hi *= 2;
      found = admitsAt(hi);
    }
    if (!found) return undefined;
  }
  while (hi - lo > 1 && budget.steps > 0) {
    const mid = Math.floor((lo + hi) / 2);
    if (admitsAt(mid)) hi = mid;
    else lo = mid;
  }
  return sizeOf(hi);
};

/** Refusals the venue's listed worlds may clear: the strict walk read the trade's loss, or an entry stranded, too high. */
const EXACT_CLEARS = new Set<EnforcedRiskStopEditRefusal>(['beyondLastStop', 'exceedsMaxLoss', 'overRisked']);

/**
 * An edit of a waiting entry's own stop, which closes what that entry fills and no more: refused where it would close
 * less of it than before, allowed where price and cover stay, and else judged by its price alone.
 */
const entryStopEdit = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
): EnforcedRiskStopEdit | EnforcedRiskStopEditDecision => {
  if (book.policy.kind !== 'enforced' || book.ctx.market.isSpot || book.ctx.market.option) return edit;
  const stop = waitingEntryStops(book).find((row) => row.id === edit.orderId);
  const entry = stop && entryOfStop(book, entrySideOf(side), stop);
  if (entry === undefined || !validPrice(edit.toPrice)) return edit;
  const { fromNativeSize: from, toNativeSize: to } = edit;
  const change = stopSizeChange(edit);
  if (change === 'unknown' || (change === 'larger' && to !== 'whole' && edit.reduceOnly !== true)) return edit;
  if (change === 'smaller') {
    const covered = Math.min(book.nativeRemaining(entry), typeof from === 'number' ? from : Infinity);
    if (!((to as number) >= covered - EPSILON)) {
      return {
        kind: 'refuse',
        reason: 'stopCoversLess',
        maxLossPrice: null,
        messageInfo: { kind: 'stopCoversLess', params: { smallest: covered } },
        message: `Stop not made smaller: it would cover less of its order than it does now. The smallest size that works is ${covered}.`,
      };
    }
  }
  if (edit.toPrice === edit.fromPrice) return { kind: 'allow' };
  return change === 'same' ? edit : { ...edit, fromNativeSize: to };
};

/**
 * R5 for a stop edit (§5.6). Closer at the same size, or larger and not farther, once a larger stop is reduce-only or a
 * close (`notReduceOnly` otherwise: its extra size could open a position), still asks the model (TEAL-485, Luke's
 * review): a stop that now closes the trade before a resting entry fills leaves that entry with nothing to close it, or
 * only a farther stop. With no working or reserved entry on the side it passes whatever the data (a stop-limit, whose
 * limit the edit keeps, is checked against the max loss where the data allow); with one, `decideLoweringStopEdit`
 * decides it. A stop moved to the far side of the market (at its size or larger) fires at once and closes the trade, as
 * a close path does, so it passes (R3, `closeByStop`), naming any entry left resting (TEAL-495). Any other edit beside
 * a stop past the market, or moving one back, is modelled with that stop firing at once. Larger and farther is priced
 * like farther. Farther must also leave every entry covered, and passes while committed loss stays within
 * `max(maxLoss, boundBefore)`. A trade the strict count leaves unbounded passes only where the venue is surely unbounded
 * before, its stopped part losing no more than before (TEAL-496). Past that bound, UI edits snap to the max-loss price
 * (where it covers every entry and the strict count is bounded) and programmatic amends refuse.
 * A smaller stop can leave part of the position unstopped, so the whole committed loss decides it against the same
 * bound; past it, UI edits snap to the smallest size within it at the new price (rounded up to the lot) and
 * programmatic amends refuse. Over-risked, a farther or smaller edit is refused. While the trade cannot be modelled
 * (positions unloaded, a size or price unreadable), or the walk cannot price this stop (missing, unreadable, not a
 * working reduce-only stop, a stop-limit left with its limit on the wrong side), farther or smaller refuses. Cancels
 * never reach here.
 */
export const decideStopEdit = (
  book: EnforcedRiskBook,
  side: PositionSide,
  asked: EnforcedRiskStopEdit,
  mode: 'snap' | 'refuse',
): EnforcedRiskStopEditDecision => {
  const own = entryStopEdit(book, side, asked);
  if ('kind' in own) return own;
  const edit = own;
  const decision = namingStranded(book, side, edit, decideStopEditWithFallback(book, side, edit, mode));
  if (book.policy.kind !== 'enforced' || book.ctx.market.isSpot || book.ctx.market.option) return decision;
  if (
    !book.positionsLoaded ||
    !validPrice(book.referencePrice) ||
    !conversionReady(book.ctx) ||
    !costsReady(book.ctx, book.policy)
  )
    return decision;
  const position = sidePosition(book, side);
  if (position === null) return decision;
  const stopOverride = {
    orderId: edit.orderId,
    price: decision.kind === 'refuse' ? edit.fromPrice : decision.kind === 'snap' ? decision.price : edit.toPrice,
    nativeSize:
      decision.kind === 'refuse'
        ? edit.fromNativeSize
        : decision.kind === 'snap'
          ? (decision.nativeSize ?? edit.toNativeSize)
          : edit.toNativeSize,
  };
  const model = modelTrade(book, side, book.policy, position, { stopOverride });
  if (
    !model.unknown &&
    !Number.isFinite(model.committedLoss) &&
    decision.kind === 'allow' &&
    sameSizeCloser(side, edit)
  ) {
    const exact = exactVenueWorlds(book, side, book.policy, position, stopOverride, undefined, undefined, true);
    if (exact !== undefined && exact.worlds.length > 0 && exact.worlds.every((world) => Number.isFinite(world.loss)))
      return decision;
  }
  // bounded in every listed world, the budget shows no warning (TEAL-525), and neither does the decision
  const warning =
    !model.unknown && Number.isFinite(listedCommittedLoss(book, side, book.policy, position, model, stopOverride))
      ? undefined
      : unboundedTradeWarning(model, book, side);
  if (!warning) return decision;
  if (decision.kind !== 'refuse') {
    if (!decision.warning) return { ...decision, warning };
    return {
      ...decision,
      warning: {
        ...warning,
        entries: [
          ...decision.warning.entries,
          ...warning.entries.filter(
            (entry) =>
              !decision.warning?.entries.some(
                (prior) =>
                  prior.orderId === entry.orderId &&
                  prior.side === entry.side &&
                  prior.price === entry.price &&
                  prior.nativeSize === entry.nativeSize &&
                  prior.filled === entry.filled,
              ),
          ),
        ],
        message: `${decision.warning.message} ${warning.message}`,
        messageInfo: {
          kind: 'unboundedTrade',
          params: {
            entries: warning.entries,
            preceding: decision.warning.messageInfo,
            ...(book.autoStopLoss ? { autoStop: true } : {}),
          },
        },
      },
    };
  }
  return {
    ...decision,
    warning,
    message: `${decision.message} ${warning.message}`,
    messageInfo: {
      kind: 'stopEditUnbounded',
      params: {
        refusal: decision.messageInfo,
        entries: warning.entries,
        ...(book.autoStopLoss ? { autoStop: true } : {}),
      },
    },
  };
};

/**
 * A smaller stop refused over the loss, naming the entries it newly strands as a closer edit does (TEAL-1089): those a
 * walk finds beyond the last stop after the edit, beside the others or on its own, and not before it. An entry only the
 * whole-position view finds is not named: that view may over-read it. Only the words change, and only where cancelling
 * them lets the edit through; the fewest that do are named.
 */
const namingStranded = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
  decision: EnforcedRiskStopEditDecision,
): EnforcedRiskStopEditDecision => {
  const { policy } = book;
  if (decision.kind !== 'refuse' || stopSizeChange(edit) !== 'smaller' || policy.kind !== 'enforced') return decision;
  if (decision.reason !== 'exceedsMaxLoss' && decision.reason !== 'overRisked') return decision;
  const position = sidePosition(book, side);
  if (position === null) return decision;
  const strandedAt = (price: number, nativeSize: EnforcedRiskStopEdit['toNativeSize']): BeyondCause[] => {
    const walk = (excludeEntries?: ReadonlySet<EntrySource>) =>
      modelTrade(book, side, policy, position, {
        stopOverride: { orderId: edit.orderId, price, nativeSize },
        ...(excludeEntries ? { excludeEntries } : {}),
      });
    const beyond = ({ beyondCauses = [], beyondByView = {} }: TradeModel) => {
      const views = Object.entries(beyondByView).filter(([view]) => !view.endsWith('wholePosition'));
      return beyondCauses.filter((cause) => views.some(([, causes]) => foundBeyond(causes, cause)));
    };
    const all = walk();
    const alone = [...walkAlone(all, walk)].filter(({ cause, model }) => foundBeyond(beyond(model), cause));
    return [...beyond(all), ...alone.map(({ cause }) => cause)];
  };
  const after = strandedAt(edit.toPrice, edit.toNativeSize).filter((cause) => mayRest(book, cause));
  if (after.length === 0) return decision;
  const before = strandedAt(edit.fromPrice, edit.fromNativeSize);
  const stranded = after.filter(
    (cause, k) => !foundBeyond(before, cause) && after.findIndex((other) => other.source === cause.source) === k,
  );
  const clears = (cancelled: ReadonlySet<EntrySource>) => {
    const without = withoutEntries(
      book,
      stranded.filter((cause) => cancelled.has(cause.source)),
    );
    return decideStopEditWithFallback(without, side, edit, 'refuse').kind === 'allow';
  };
  if (stranded.length === 0 || !clears(new Set(stranded.map((cause) => cause.source)))) return decision;
  const entries = minimalCancel(stranded, new Set(), clears).map((cause) => cause.named);
  return {
    kind: 'refuse',
    reason: 'beyondLastStop',
    maxLossPrice: null,
    messageInfo: {
      kind: 'stopEntriesStranded',
      params: { action: 'makeSmaller', entries, cancel: true, pastMarket: false },
    },
    message: `Stop not made smaller. ${strandedEntriesText(entries)}`,
    unknownBracketEntries: entries,
  };
};

const decideStopEditWithFallback = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
  mode: 'snap' | 'refuse',
): EnforcedRiskStopEditDecision => {
  const decision = decideStopEditModelled(book, side, edit, mode);
  if (decision.kind === 'snap' || (decision.kind === 'refuse' && EXACT_CLEARS.has(decision.reason))) {
    if (exactlyAdmits(book, side, edit)) return { kind: 'allow' };
    const smallest =
      decision.kind === 'refuse' &&
      decision.messageInfo?.kind === 'stopSizeExceedsMaxLoss' &&
      decision.messageInfo.params.smallest !== null
        ? undefined
        : exactSmallestStop(book, side, edit, decision);
    if (smallest !== undefined && mode === 'snap') return { kind: 'snap', price: edit.toPrice, nativeSize: smallest };
    if (smallest !== undefined) {
      return {
        kind: 'refuse',
        reason: 'exceedsMaxLoss',
        maxLossPrice: null,
        messageInfo: { kind: 'stopSizeExceedsMaxLoss', params: { smallest } },
        message: `Stop not made smaller: that size risks more than the max loss. The smallest stop within it is ${smallest}.`,
      };
    }
    const farthest = exactFarthestStop(book, side, edit, decision);
    if (farthest !== undefined && mode === 'snap') return { kind: 'snap', price: farthest };
    if (farthest !== undefined) {
      return {
        kind: 'refuse',
        reason: 'exceedsMaxLoss',
        maxLossPrice: farthest,
        messageInfo: { kind: 'stopPriceExceedsMaxLoss', params: { farthest } },
        message: `Stop not moved: that price risks more than the max loss. The farthest stop within it is ${farthest}.`,
      };
    }
  }
  // The no-crossing proof needs no listing, including on a book with unread terms.
  if (
    decision.kind === 'refuse' &&
    MODEL_GAP_REFUSALS.has(decision.reason) &&
    book.policy.kind === 'enforced' &&
    isStopCloser(book, side, book.policy, edit)
  )
    return { kind: 'allow' };
  if (
    decision.kind === 'refuse' &&
    decision.reason === 'pastMarket' &&
    sameSizeCloser(side, edit) &&
    exactlyAdmits(book, side, edit)
  )
    return { kind: 'allow' };
  return decision;
};

/** Refusals that say the trade cannot be modelled now, never that an edit adds risk. */
const MODEL_GAP_REFUSALS = new Set<EnforcedRiskStopEditRefusal>([
  'unknownSize',
  'noPrice',
  'invalidFeeOrBuffer',
  'unknownBracket',
  'pastMarket',
]);

const decideStopEditModelled = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskStopEdit,
  mode: 'snap' | 'refuse',
): EnforcedRiskStopEditDecision => {
  const { policy } = book;
  if (policy.kind !== 'enforced' || book.ctx.market.isSpot || book.ctx.market.option) return { kind: 'allow' };
  const { fromPrice, toPrice } = edit;
  // an unreadable price would drop the stop from the walk and read as less risk
  if (!validPrice(toPrice)) {
    return {
      kind: 'refuse',
      reason: 'noPrice',
      maxLossPrice: null,
      messageInfo: { kind: 'stopNewPriceUnreadable', params: {} },
      message: 'Stop not moved: the new stop price cannot be read.',
    };
  }
  const sizeChange = stopSizeChange(edit);
  if (sizeChange === 'unknown') {
    return {
      kind: 'refuse',
      reason: 'unknownSize',
      maxLossPrice: null,
      messageInfo: { kind: 'stopSizeUnreadable', params: {} },
      message: 'Stop not resized: its size cannot be read. A larger stop, or moving it closer, still works.',
    };
  }
  if (sizeChange === 'larger' && edit.toNativeSize !== 'whole' && edit.reduceOnly !== true) {
    return {
      kind: 'refuse',
      reason: 'notReduceOnly',
      maxLossPrice: null,
      messageInfo: { kind: 'stopLargerNotReduceOnly', params: {} },
      message:
        'Stop not made larger: it is not reduce-only, so the extra size could open a position. Moving it closer still works.',
    };
  }
  const isLong = side === PositionSide.Long;
  const reference = book.referencePrice;
  // A long's stop at or above the market closes the trade, unless it closes less. The model is no judge of it: it
  // prices the trade from the market onward, and this stop then is gone (TEAL-495). A stop-limit whose limit is beyond
  // the market rests there once fired and closes nothing: the model judges that edit (review B of #4216).
  const limit = book.orders.find((order) => order.id === edit.orderId)?.extra?.conditionalOrderPrice;
  const restsPastMarket =
    validPrice(limit) && validPrice(reference) && (isLong ? limit > reference : limit < reference);
  if (
    sizeChange !== 'smaller' &&
    !restsPastMarket &&
    validPrice(reference) &&
    (isLong ? toPrice >= reference : toPrice <= reference)
  ) {
    return closeByStop(book, side);
  }
  if (!validPrice(fromPrice)) {
    return {
      kind: 'refuse',
      reason: 'noPrice',
      maxLossPrice: null,
      messageInfo: { kind: 'stopCurrentPriceUnreadable', params: {} },
      message: "Stop not moved: the stop's current price cannot be read.",
    };
  }
  const farther = isLong ? toPrice < fromPrice : toPrice > fromPrice;
  const closer = isLong ? toPrice > fromPrice : toPrice < fromPrice;
  const lowers = sizeChange === 'larger' ? !farther : sizeChange === 'same' && closer;
  // The edit keeps the limit (TEAL-493). A stop-limit on the wrong side of it at both triggers protects nothing before
  // or after, in every venue world as in the walk, so the edit changes no risk. Moved closer, it stays wrong-side only
  // where it already was; a stop past the market fires at the market, where a limit beyond it is wrong-side.
  const wrongSideAt = (trigger: number) =>
    restsPastMarket || (validPrice(limit) && (isLong ? limit > trigger : limit < trigger));
  if (lowers && wrongSideAt(fromPrice) && wrongSideAt(toPrice)) return { kind: 'allow' };
  const entriesOnSide = hasWorkingEntries(book, side);
  // A stop-limit exits at its limit, which the edit leaves where it was: moved closer, it can close more there (review A
  // N2). With nothing resting only that is checked, and a gap in the data lets it pass as before.
  const limitExit = validPrice(limit);
  // nothing can fill after a lowering stop closes the trade
  if (lowers && !entriesOnSide && !limitExit) return { kind: 'allow' };
  const limitOnly = lowers && !entriesOnSide;
  const refuse = lowers
    ? refuseLowering(sizeChange === 'larger')
    : (reason: EnforcedRiskStopEditRefusal, why: EnforcedRiskMessage) =>
        (sizeChange === 'smaller' ? refuseSmaller : refuseFarther)(reason, why, !entriesOnSide);
  if (sizeChange === 'smaller' && validPrice(reference) && (isLong ? toPrice >= reference : toPrice <= reference)) {
    return {
      kind: 'refuse',
      reason: 'pastMarket',
      maxLossPrice: null,
      messageInfo: { kind: 'stopSmallerPastMarket', params: {} },
      message:
        'Stop not made smaller: past the market it fires at once, and what it would leave unstopped cannot be measured. Keep its size there, or make it smaller on the loss side of the market.',
    };
  }
  const gap = stopEditDataGap(book, side, policy, edit);
  if ('reason' in gap) {
    if (limitOnly) return { kind: 'allow' };
    return withEntries(refuse(gap.reason, refusalMessage(gap.reason, gap.entries)), gap.entries);
  }
  const { position, before } = gap;
  const listedBefore = () =>
    listedCommittedLoss(book, side, policy, position, before, {
      orderId: edit.orderId,
      price: fromPrice,
      nativeSize: edit.fromNativeSize,
    });
  const walksAt = new Map<number, (excluded?: ReadonlySet<EntrySource>) => TradeModel>();
  const walkAt = (price: number, excludeEntries?: ReadonlySet<EntrySource>) => {
    let walks = walksAt.get(price);
    if (walks === undefined) {
      walks = memoWalks((excluded) =>
        modelTrade(book, side, policy, position, {
          stopOverride: { orderId: edit.orderId, price, nativeSize: edit.toNativeSize },
          ...(excluded.size > 0 ? { excludeEntries: excluded } : {}),
        }),
      );
      walksAt.set(price, walks);
    }
    return walks(excludeEntries);
  };
  const after = walkAt(toPrice);
  // a stop the walk does not hold would read as adding no loss wherever it moves
  if (limitOnly && (!after.overrideStopPriced || after.unknown)) return { kind: 'allow' };
  if (!after.overrideStopPriced) {
    if (restsPastMarket) {
      return {
        kind: 'refuse',
        reason: 'stopNotFound',
        maxLossPrice: null,
        messageInfo: { kind: 'stopLimitPastMarket', params: { limit: limit as number } },
        message: `Stop not moved. Its limit at ${limit} is past the market: fired, it would rest unfilled and close nothing.`,
      };
    }
    // A stop-limit moved farther past its own limit would never fill there; the edit keeps the limit. Offer the
    // farthest price on its side the gate admits (round 5: every refusal on a simple book names a passing price).
    if (!lowers && validPrice(limit) && (isLong ? limit > toPrice : limit < toPrice)) {
      const strict = maxLossStopPrice(book, side, edit.orderId, edit.toNativeSize);
      const strictPasses =
        strict !== null &&
        farther &&
        (isLong ? strict < fromPrice : strict > fromPrice) &&
        decideStopEditWithFallback(book, side, { ...edit, toPrice: strict }, 'refuse').kind === 'allow';
      // the strict walk may read the trade over the max loss where the venue's listed worlds do not (TEAL-525). The
      // limit itself is the farthest price a stop-limit still fills at, and the tick search stops one short of it.
      const atLimit = () =>
        decideStopEditWithFallback(book, side, { ...edit, toPrice: limit }, 'refuse').kind === 'allow';
      const fitting = strictPasses
        ? strict
        : !farther || !(isLong ? limit < fromPrice : limit > fromPrice)
          ? null
          : atLimit()
            ? limit
            : (exactFarthestStop(
                book,
                side,
                { ...edit, toPrice: limit },
                { kind: 'refuse', reason: 'exceedsMaxLoss', maxLossPrice: null, message: '' },
              ) ?? null);
      const passes = fitting !== null;
      if (passes && mode === 'snap') return { kind: 'snap', price: fitting };
      if (passes) {
        return {
          kind: 'refuse',
          reason: 'stopNotFound',
          maxLossPrice: fitting,
          messageInfo: { kind: 'stopLimitExceeded', params: { limit, farthest: fitting } },
          message: `Stop not moved farther: past its limit at ${limit} it would never fill. The farthest stop within the max loss is ${fitting}.`,
        };
      }
    }
    // past its limit no price beyond the old one passes: say so rather than call it no working stop (review A N3)
    if (!lowers && validPrice(limit) && (isLong ? limit > toPrice : limit < toPrice)) {
      return refuse(
        'stopNotFound',
        riskMessage({ kind: 'stopPastLimit', params: { limit } }, `Past its limit at ${limit} it would never fill.`),
      );
    }
    return refuse('stopNotFound', riskMessage({ kind: 'stopMissing', params: {} }, STOP_NOT_FOUND_TEXT));
  }
  if (after.unknown && sizeChange !== 'smaller') {
    const entries = after.unknownBracketEntries;
    return withEntries(refuse(after.unknown, refusalMessage(after.unknown, entries)), entries);
  }
  if (lowers) return decideLoweringStopEdit(book, side, policy, position, before, edit, mode, walkAt);
  if (sizeChange !== 'smaller' && !coversEveryEntry(after)) {
    const causes = entriesToClear((excluded) => walkAt(toPrice, excluded));
    const entries = causes?.map((cause) => cause.named);
    // the cancel is offered only where it lets the edit through: the max loss may still refuse it (round 6, review A N1)
    const cancel =
      causes !== undefined &&
      causes.length > 0 &&
      causes.every((cause) => !cause.named.filled) &&
      decideStopEditWithFallback(withoutEntries(book, causes), side, edit, 'refuse').kind === 'allow';
    return {
      kind: 'refuse',
      reason: 'beyondLastStop',
      maxLossPrice: null,
      messageInfo: {
        kind: 'stopEntriesStranded',
        params: { action: 'moveFarther', ...(entries === undefined ? {} : { entries }), cancel, pastMarket: false },
      },
      message: `Stop not moved farther. ${strandedEntriesText(entries, undefined, cancel)}`,
      ...(entries?.length ? { unknownBracketEntries: entries } : {}),
    };
  }
  if (sizeChange === 'smaller') {
    // partially stopped before, the trade's loss is already unbounded: a smaller stop can only add to it
    const beforeLoss = before.committedLoss;
    // this branch has no stranding views: a stop-limit that protected nothing before supplies no floor here, or a
    // smaller stop moved across its limit could flatten the trade before an entry fills (TEAL-493 reviews A and B). A
    // flat that strands an entry past a position-tied stop reads unbounded in the walk itself (TEAL-575, TEAL-1089)
    const bound = before.overrideStopPriced ? boundBefore(before, -Infinity) : -Infinity;
    const fits = (model: TradeModel) =>
      !model.unknown &&
      model.overrideStopPriced &&
      model.committedLoss <= Math.max(model.maxLoss, bound) + LOSS_EPSILON;
    if (fits(after)) return { kind: 'allow' };
    if (!(beforeLoss <= before.maxLoss + LOSS_EPSILON) && listedBefore() > before.maxLoss + LOSS_EPSILON) {
      return refuse('overRisked', refusalMessage('overRisked'));
    }
    const nativeSize = smallestStopSize(book, side, policy, position, edit, fits);
    if (mode === 'snap' && nativeSize !== null) return { kind: 'snap', price: toPrice, nativeSize };
    return {
      kind: 'refuse',
      reason: 'exceedsMaxLoss',
      maxLossPrice: null,
      messageInfo: { kind: 'stopSizeExceedsMaxLoss', params: { smallest: nativeSize } },
      message:
        nativeSize === null
          ? 'Stop not made smaller: that size risks more than the max loss.'
          : `Stop not made smaller: that size risks more than the max loss. The smallest stop within it is ${nativeSize}.`,
    };
  }
  const beforeLoss = stoppedLoss(before);
  // A stop that leaves part of the trade unstopped is priced by its stopped part alone only where the venue is surely
  // unbounded before (round 5: where it may close before, an entry's bracket closing the rest, the edit may raise it)
  const surelyUnboundedBefore = before.venueFloor === Infinity && !before.worldsUnpriced;
  const keepsBound = (model: TradeModel) => surelyUnboundedBefore || Number.isFinite(model.committedLoss);
  // Left unbounded, the trade already risks more than the max loss: its stopped part may not grow at all (TEAL-496). One
  // that bounds it is held to the max loss as usual. A fixed quote max loss converts at the stop's exit, so the proposed
  // exit sets the cap.
  const leftUnbounded = surelyUnboundedBefore && !Number.isFinite(after.committedLoss);
  // a stopped part the walk cannot price before (stops set aside past a flat) gives no headroom (round 2 of #4302)
  const bound = boundBefore(before, Number.isFinite(beforeLoss) ? beforeLoss : -Infinity);
  // a waiting entry's own stop is in no slice of the stopped part, so moved farther there it always adds loss (TEAL-1404)
  const addsUnseen =
    farther &&
    leftUnbounded &&
    book.orders.some((order) => order.id === edit.orderId && isWaitingEntryLeg(order, book.orders));
  if (
    !addsUnseen &&
    keepsBound(after) &&
    Number.isFinite(stoppedLoss(after)) &&
    stoppedLoss(after) <= (leftUnbounded ? bound : Math.max(after.maxLoss, bound)) + LOSS_EPSILON
  ) {
    return { kind: 'allow' };
  }
  // surely unbounded before, the budget reads that book over too (TEAL-525)
  if (leftUnbounded || (beforeLoss > before.maxLoss + LOSS_EPSILON && listedBefore() > before.maxLoss + LOSS_EPSILON)) {
    return refuse('overRisked', refusalMessage('overRisked'));
  }
  const fitting = maxLossStopPrice(book, side, edit.orderId, edit.toNativeSize);
  // the max-loss search prices the loss alone: a price that leaves an entry past the last stop, or the trade unbounded,
  // is no answer, nor one past a stop-limit's kept limit, where the stop protects nothing and the edit refuses (TEAL-493)
  const atFitting = fitting === null ? null : walkAt(fitting);
  const maxLossPrice =
    atFitting && atFitting.overrideStopPriced && coversEveryEntry(atFitting) && Number.isFinite(atFitting.committedLoss)
      ? fitting
      : null;
  if (mode === 'snap' && maxLossPrice !== null) return { kind: 'snap', price: maxLossPrice };
  return {
    kind: 'refuse',
    reason: 'exceedsMaxLoss',
    maxLossPrice,
    messageInfo: { kind: 'stopPriceExceedsMaxLoss', params: { farthest: maxLossPrice } },
    message:
      maxLossPrice === null
        ? 'Stop not moved: that price risks more than the max loss.'
        : `Stop not moved: that price risks more than the max loss. The farthest stop within it is ${maxLossPrice}.`,
  };
};

/** An amend of a resting entry's attached stop: its bracket before, and after (null when it removes it). */
export interface EnforcedRiskEntryStopAmend {
  readonly fromStop?: number;
  readonly toStop: number | null;
  /** The venue order id, needed to resolve only this entry through a proven order-scoped replacement. */
  readonly orderId?: string;
}

/** Says what was refused (an add, a move farther), and that moving it closer works only where it has a stop to move. */
const entryStopRefuser =
  ({ fromStop }: EnforcedRiskEntryStopAmend) =>
  (reason: EnforcedRiskStopEditRefusal, why: EnforcedRiskMessage): EnforcedRiskStopEditDecision => ({
    kind: 'refuse',
    reason,
    maxLossPrice: null,
    ...riskMessage(
      {
        kind: 'entryStopRefused',
        params: { action: validPrice(fromStop) ? 'moveFarther' : 'add', why: why.messageInfo },
      },
      validPrice(fromStop)
        ? `Entry's stop loss not moved farther. ${why.message} ${STOP_CLOSER_STILL_WORKS}`
        : `Entry's stop loss not added. ${why.message}`,
    ),
  });

/** An entry's stop moved closer, refused. */
const refuseEntryStopMove = (
  reason: EnforcedRiskStopEditRefusal,
  why: EnforcedRiskMessage,
): EnforcedRiskStopEditDecision => ({
  kind: 'refuse',
  reason,
  maxLossPrice: null,
  ...riskMessage(
    { kind: 'entryStopRefused', params: { action: 'move', why: why.messageInfo } },
    `Entry's stop loss not moved. ${why.message}`,
  ),
});

/**
 * R5 for an amend that moves or removes a resting entry's attached stop (round 13). The host reserves the amend
 * first (`reserveAmend` with its `bracketStop`) and passes the book read without it (`before`) and with it
 * (`after`): the ledger prices the entry at the farther of its old and new brackets. `after` is priced with the new
 * stop folded into the side's readable `farthestBrackets` too, so the gate does not depend on whether the host has
 * folded it yet; the host still folds it into its durable record when it sends the amend, as for opening parts. Closer
 * lowers what its entry loses, but its bracket may replace the position's stop and close the trade before another entry
 * fills (TEAL-485): it passes unless it strands an entry anew (`newlyBeyond`, entries the old book surely left beyond set
 * aside), and otherwise refuses `beyondLastStop`, naming the entries to cancel first, or the data gap that stops either
 * book being modelled. A removal
 * always refuses (`removesEntryStop`, round 16): a take profit or close can flatten the position first, and the entry
 * would then fill with no stop. Farther, or added where none was read, passes only while committed loss stays within
 * the max loss (an over-risked book may count more than the venue holds, so it bounds nothing); otherwise, or while
 * either book cannot be modelled, it refuses (never snaps), and the host reverts the amend with `releaseNotSent` and
 * does not send it.
 */
const decideEntryStopAmendStrict = (
  before: EnforcedRiskBook,
  after: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskEntryStopAmend,
): EnforcedRiskStopEditDecision => {
  const { policy } = after;
  if (policy.kind !== 'enforced' || after.ctx.market.isSpot || after.ctx.market.option) return { kind: 'allow' };
  const { fromStop, toStop } = edit;
  const isLong = side === PositionSide.Long;
  const closer = validPrice(fromStop) && validPrice(toStop) && (isLong ? toStop >= fromStop : toStop <= fromStop);
  if (toStop === null) {
    const tick = before.ctx.market.precision.price;
    const nearer = validPrice(fromStop) && validPrice(tick) ? firstTickPast(fromStop, tick, !isLong) : NaN;
    const rows = before.orders.filter(
      (order) =>
        isWorkingOpeningOrder(order, entrySideOf(side), before.legOf) &&
        (edit.orderId !== undefined
          ? order.id === edit.orderId
          : fartherOf(side, validOrUndefined(order.stopLoss), validOrUndefined(before.bracketStopOf?.(order))) ===
            fromStop),
    );
    const extras = (before.extraEntries ?? []).filter(
      (entry) =>
        entry.side === entrySideOf(side) &&
        !entry.filled &&
        !entry.closeOnly &&
        !(entry.marketFilled && entry.trigger === undefined) &&
        (edit.orderId !== undefined
          ? (entry.id ?? before.reservationOf?.(entry)?.orderId) === edit.orderId
          : entry.stop === fromStop),
    );
    const originals = new Map<Order, Order>();
    const originalExtras = new Map<EnforcedRiskWorkingEntry, EnforcedRiskWorkingEntry>();
    const original = (order: Order) => originals.get(order) ?? order;
    const projected: EnforcedRiskBook = {
      ...before,
      orders: before.orders.map((order) => {
        if (!rows.includes(order)) return order;
        const changed = { ...order, stopLoss: nearer };
        originals.set(changed, order);
        return changed;
      }),
      extraEntries: before.extraEntries?.map((entry) => {
        if (!extras.includes(entry)) return entry;
        const changed = { ...entry, stop: nearer };
        originalExtras.set(changed, entry);
        return changed;
      }),
      nativeRemaining: (order) => before.nativeRemaining(original(order)),
      bracketStopOf: (order) => (originals.has(order) ? nearer : before.bracketStopOf?.(original(order))),
      knownStopsOf: (order) => before.knownStopsOf?.(original(order)),
      bracketUnreadOf: (order) => before.bracketUnreadOf?.(original(order)) === true,
      worstFillOf: (order) => before.worstFillOf?.(original(order)),
      entryStopReplacementOf: (order) => before.entryStopReplacementOf?.(original(order)),
      legOf: (order) => before.legOf?.(original(order)),
      reservationOf: (entry) => before.reservationOf?.(originalExtras.get(entry) ?? entry),
    };
    const past = (price: number) => (isLong ? nearer < price : nearer > price);
    const closerWorks =
      (edit.orderId !== undefined ? rows.length + extras.length > 0 : rows.length + extras.length === 1) &&
      validPrice(nearer) &&
      rows.every((order) =>
        past(
          validPrice(order.extra?.conditionalOrderPrice)
            ? isLong
              ? Math.min(order.price, order.extra.conditionalOrderPrice)
              : Math.max(order.price, order.extra.conditionalOrderPrice)
            : order.price,
        ),
      ) &&
      extras.every((entry) => past(entry.price)) &&
      decideEntryStopAmend(before, projected, side, { ...edit, toStop: nearer }).kind === 'allow';
    return {
      kind: 'refuse',
      reason: 'removesEntryStop',
      maxLossPrice: null,
      messageInfo: { kind: 'checkedAdvice', params: {} },
      message: `Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. ${closerWorks ? 'Move it closer.' : 'Cancel the entry instead.'}`,
    };
  }
  const refuseEntryStop = closer ? refuseEntryStopMove : entryStopRefuser(edit);
  // a missing record stays missing: an unread entry beside it still refuses rather than price at the new stop
  const recorded = side === PositionSide.Long ? after.farthestBrackets?.long : after.farthestBrackets?.short;
  const folded = validPrice(recorded) && validPrice(toStop) ? (fartherOf(side, recorded, toStop) as number) : recorded;
  const afterFolded: EnforcedRiskBook =
    folded === recorded
      ? after
      : { ...after, farthestBrackets: { ...after.farthestBrackets, [isLong ? 'long' : 'short']: folded } };
  const models: TradeModel[] = [];
  for (const book of [before, afterFolded]) {
    if (!book.positionsLoaded) return refuseEntryStop('unknownSize', refusalMessage('positionsNotLoaded'));
    if (!validPrice(book.referencePrice) || !conversionReady(book.ctx)) {
      return refuseEntryStop('noPrice', refusalMessage('noPrice'));
    }
    if (!costsReady(book.ctx, policy))
      return refuseEntryStop('invalidFeeOrBuffer', refusalMessage('invalidFeeOrBuffer'));
    const position = sidePosition(book, side);
    if (position === null) return refuseEntryStop('unknownSize', refusalMessage('unknownSize'));
    const model = modelTrade(book, side, policy, position);
    if (model.unknown) {
      const entries = model.unknownBracketEntries;
      return withEntries(refuseEntryStop(model.unknown, refusalMessage(model.unknown, entries)), entries);
    }
    models.push(model);
  }
  const [was, now] = models;
  if (closer) {
    // Nearer never loses more: a closer bracket exits at the market, earlier, and no stop fires sooner for it; only
    // stranding is judged (review B, round 5: 15,087 judged amends, unpriced readings included, never left the venue
    // worse). A loss test here would need the venue floor, not the committed loss.
    if (coversEveryEntry(now)) return { kind: 'allow' };
    // entries the old stop left beyond on their own are set aside, found again in `after` (review A B2, B1 round 3)
    const positionWas = sidePosition(before, side) as SidePosition;
    const aloneWas = [
      ...walkAlone(was, (excluded) => modelTrade(before, side, policy, positionWas, { excludeEntries: excluded })),
    ];
    const already = strandedAlone(aloneWas);
    const same = (a: BeyondCause, b: BeyondCause) => sameEntry(a.named, b.named);
    const stranded = new Set(
      (now.resting ?? []).filter((cause) => already.some((old) => same(old, cause))).map((cause) => cause.source),
    );
    const position = sidePosition(afterFolded, side) as SidePosition;
    const walkNow = (excluded: ReadonlySet<EntrySource>) =>
      modelTrade(afterFolded, side, policy, position, { excludeEntries: excluded });
    const rest = walkNow(stranded);
    // Flat, TEAL-540 may strand unread entries and leave the walk unbounded, hiding the heard fills master reads as
    // beyond there (review I of #4245): a stopless heard fill beside set-aside entries waits for the position.
    const unproven = already.some((cause) => cause.stop === undefined && !cause.filled);
    const waiting =
      positionWas.nativeSize <= 0 && unproven
        ? (now.resting ?? []).filter((cause) => cause.filled && !validPrice(cause.stop))
        : [];
    const fresh = [
      ...newlyBeyond(was, now, already, same, { was: aloneWas, now: walkAlone(now, walkNow) }),
      ...waiting,
    ].filter((cause, i, all) => all.findIndex((other) => other.source === cause.source) === i);
    if (fresh.length === 0 && !rest.unknown && coversEveryEntry(rest)) return { kind: 'allow' };
    const entries = [
      ...fresh,
      ...(entriesToClear(walkNow, stranded) ?? []).filter(
        (cause) => !fresh.some((seen) => seen.source === cause.source),
      ),
    ].map((cause) => cause.named);
    return {
      ...refuseEntryStopMove(
        'beyondLastStop',
        riskMessage({ kind: 'entryStopEntriesStranded', params: { entries } }, strandedEntriesText(entries)),
      ),
      ...(entries.length > 0 ? { unknownBracketEntries: entries } : {}),
    };
  }
  // the book may count more than the venue holds (an unknown bracket at the record): only the max loss bounds it
  if (now.committedLoss <= now.maxLoss + LOSS_EPSILON) return { kind: 'allow' };
  // over only where the budget reads the book before over too (TEAL-525); the book after carries the amend, which the
  // listing excludes, so it stays strict
  if (
    !(was.committedLoss <= was.maxLoss + LOSS_EPSILON) &&
    listedCommittedLoss(before, side, policy, sidePosition(before, side) as SidePosition, was) >
      was.maxLoss + LOSS_EPSILON
  )
    return refuseEntryStop('overRisked', refusalMessage('overRisked'));
  return refuseEntryStop(
    'exceedsMaxLoss',
    riskMessage({ kind: 'entryStopExceedsMaxLoss', params: {} }, 'That price risks more than the max loss.'),
  );
};

/** The book after a confirmed replacement; price/size layers and every older known bracket still count. */
const projectEntryStopReplacement = (
  before: EnforcedRiskBook,
  book: EnforcedRiskBook,
  side: PositionSide,
  { orderId, toStop }: EnforcedRiskEntryStopAmend,
): EnforcedRiskBook | undefined => {
  if (orderId === undefined || !validPrice(toStop)) return undefined;
  const row = book.orders.find(
    (order) => order.id === orderId && isWorkingOpeningOrder(order, entrySideOf(side), book.legOf),
  );
  if (!row || !(book.nativeRemaining(row) > 0)) return undefined;
  const replacement = book.entryStopReplacementOf?.(row);
  if (replacement?.scope !== 'order' || replacement.replacesPrevious !== true) return undefined;
  const record = side === PositionSide.Long ? before.farthestBrackets?.long : before.farthestBrackets?.short;
  if (validPrice(record) && fartherOf(side, record, toStop) !== record) return undefined;
  const oldBracket = book.bracketStopOf;
  const oldKnown = book.knownStopsOf;
  const oldUnread = book.bracketUnreadOf;
  const stop = (old: number | null | undefined) => fartherOf(side, validOrUndefined(old), toStop) as number;
  const originals = new Map<EnforcedRiskWorkingEntry, EnforcedRiskWorkingEntry>();
  const extraEntries = book.extraEntries?.map((entry) => {
    if (book.reservationOf?.(entry)?.orderId !== orderId) return entry;
    const { bracketUnread: _unread, ...rest } = entry;
    const projected = {
      ...rest,
      stop: stop(entry.stop),
      knownStops: [...new Set([...(entry.knownStops ?? []), toStop])],
    };
    originals.set(projected, entry);
    return projected;
  });
  return {
    ...book,
    // Folding this proposal cannot supply a prior bound for unrelated unread entries.
    farthestBrackets: validPrice(record)
      ? book.farthestBrackets
      : { ...book.farthestBrackets, [side === PositionSide.Long ? 'long' : 'short']: undefined },
    bracketStopOf: (order) => (order === row ? stop(oldBracket?.(order)) : oldBracket?.(order)),
    knownStopsOf: (order) => (order === row ? [...new Set([...(oldKnown?.(order) ?? []), toStop])] : oldKnown?.(order)),
    bracketUnreadOf: (order) => (order === row ? false : oldUnread?.(order) === true),
    extraEntries,
    reservationOf: (entry) => book.reservationOf?.(originals.get(entry) ?? entry),
  };
};

/** A newly known entry stop may clear a refusal only when its confirmed book is independently bounded by L. */
export const decideEntryStopAmend = (
  before: EnforcedRiskBook,
  after: EnforcedRiskBook,
  side: PositionSide,
  edit: EnforcedRiskEntryStopAmend,
): EnforcedRiskStopEditDecision => {
  const strict = decideEntryStopAmendStrict(before, after, side, edit);
  if (strict.kind === 'allow' || validPrice(edit.fromStop)) return strict;
  const projected = projectEntryStopReplacement(before, after, side, edit);
  // the strict path's readiness refusals stand: the budget read used to apply them here
  const ready =
    projected?.positionsLoaded === true &&
    validPrice(projected.referencePrice) &&
    conversionReady(projected.ctx) &&
    projected.policy.kind === 'enforced' &&
    costsReady(projected.ctx, projected.policy);
  const position = ready ? sidePosition(projected, side) : null;
  // the model alone, not the budget: the budget's warning checks entry-stop adds through this decision
  const model =
    ready && position && projected.policy.kind === 'enforced'
      ? modelTrade(projected, side, projected.policy, position)
      : undefined;
  return model && !model.unknown && model.committedLoss <= model.maxLoss + LOSS_EPSILON ? { kind: 'allow' } : strict;
};

/** Advice names a stop only after the replacement and the full requested opening pass their gates. */
const entryStopAdvice = (
  book: EnforcedRiskBook,
  side: PositionSide,
  entries: readonly EnforcedRiskUnknownBracketEntry[],
  candidate: EnforcedRiskCandidate,
): readonly EnforcedRiskUnknownBracketEntry[] => {
  const tick = book.ctx.market.precision.price;
  if (!validPrice(tick)) return entries;
  return entries.map((entry) => {
    if (entry.filled || entry.orderId === undefined) return entry;
    const row = book.orders.find((order) => order.id === entry.orderId);
    if (!row) return entry;
    const fill = validPrice(row.extra?.conditionalOrderPrice)
      ? side === PositionSide.Long
        ? Math.min(row.price, row.extra.conditionalOrderPrice)
        : Math.max(row.price, row.extra.conditionalOrderPrice)
      : row.price;
    const toStop =
      side === PositionSide.Long ? roundDownToMultiple(fill - tick, tick) : roundUpToMultiple(fill + tick, tick);
    const decision = decideEntryStopAmend(book, book, side, { orderId: entry.orderId, toStop });
    if (decision.kind !== 'allow') return entry;
    const projected = projectEntryStopReplacement(book, book, side, { orderId: entry.orderId, toStop });
    if (!projected) return entry;
    const opening = decideWithBracketOnly(projected, candidate).decision;
    return opening.kind === 'fits' ? { ...entry, addStopAt: toStop } : entry;
  });
};

/**
 * An amend of a resting opening order (TEAL-476): its price (a trigger order's trigger) and native remaining after it,
 * and for a trigger entry with a limit (`extra.conditionalOrderPrice`, where it fills) its limit after it, required there.
 */
export interface EnforcedRiskOpeningAmend {
  readonly orderId: string;
  readonly toPrice: number;
  readonly toNativeSize: number;
  readonly toLimitPrice?: number;
  /**
   * The host knows that on this exchange and account mode a stop that is part of the order (`followsItsEntry`), or that
   * is listed at size 0, covers a new size after a part fill too. Absent, it does only while nothing has filled.
   */
  readonly stopFollowsPartFill?: true;
}

export type EnforcedRiskOpeningAmendRefusal =
  | EnforcedRiskRefusal
  | 'orderNotFound'
  /** A bigger order whose own stop keeps its size, so it would close only part of it. */
  | 'stopCoversLess'
  /** A reduce-only, close or stop row: stop edits go to `decideStopEdit`, never here. */
  | 'notOpeningOrder';

export type EnforcedRiskOpeningAmendDecision =
  | { readonly kind: 'allow' }
  /** Send the amend at these terms instead: a size capped to what fits, or a person's price pulled back to what fits. */
  | ({
      readonly kind: 'cap';
      readonly adjusted: 'size' | 'price';
      readonly price: number;
      readonly nativeSize: number;
      readonly committedLoss: number;
      readonly maxLoss: number;
    } & EnforcedRiskMessage)
  | ({
      readonly kind: 'refuse';
      readonly reason: EnforcedRiskOpeningAmendRefusal;
      /** The farthest price toward the asked one that fits at the asked size; null where none does or it was not searched. */
      readonly fittingPrice: number | null;
      readonly unknownBracketEntries?: readonly EnforcedRiskUnknownBracketEntry[];
    } & EnforcedRiskMessage);

/**
 * The book as it reads with `row` at the amend's terms. Per-order hooks (`withReservations`' maps, keyed by the row
 * object) still answer for the projected row, so it keeps its bracket, known stops and worst fill.
 */
const projectOpeningAmend = (
  book: EnforcedRiskBook,
  row: Order,
  nativeSize: number,
  price: number,
  limitPrice: number | undefined,
  oldFill: EnforcedRiskFill | undefined,
  filled: number,
): EnforcedRiskBook => {
  const projected: Order =
    limitPrice === undefined
      ? { ...row, filled, price }
      : { ...row, filled, price, extra: { ...row.extra, conditionalOrderPrice: limitPrice } };
  const of = (order: Order) => (order === projected ? row : order);
  const { entryStopReplacementOf, bracketStopOf, knownStopsOf, bracketUnreadOf, worstFillOf } = book;
  return {
    ...book,
    orders: book.orders.map((order) => (order === row ? projected : order)),
    nativeRemaining: (order) => (order === projected ? nativeSize : book.nativeRemaining(order)),
    ...(entryStopReplacementOf && { entryStopReplacementOf: (order: Order) => entryStopReplacementOf(of(order)) }),
    ...(bracketStopOf && { bracketStopOf: (order: Order) => bracketStopOf(of(order)) }),
    ...(knownStopsOf && { knownStopsOf: (order: Order) => knownStopsOf(of(order)) }),
    ...(bracketUnreadOf && { bracketUnreadOf: (order: Order) => bracketUnreadOf(of(order)) }),
    ...((worstFillOf || oldFill) && {
      worstFillOf: (order: Order) => (order === projected && oldFill ? oldFill : worstFillOf?.(of(order))),
    }),
  };
};

/** Where an entry row fills at its terms: its limit, or a trigger with no limit at its trigger, as the walk places it. */
const entryFillOf = (order: Order): EnforcedRiskFill => {
  const limit =
    order.type !== OrderType.Limit && order.type !== OrderType.Market ? order.extra?.conditionalOrderPrice : undefined;
  return validPrice(limit)
    ? { price: limit, marketFilled: false }
    : { price: order.price, marketFilled: order.type !== OrderType.Limit };
};

/** The fill that costs a `side` entry more, a market fill paying its buffer: ties keep `a`. */
const worseFillOf = (side: PositionSide, bufferBps: number, a: EnforcedRiskFill, b: EnforcedRiskFill) => {
  const sign = side === PositionSide.Long ? 1 : -1;
  const cost = (fill: EnforcedRiskFill) =>
    sign * fill.price * (1 + (fill.marketFilled ? (sign * bufferBps) / 10_000 : 0));
  return cost(b) > cost(a) ? b : a;
};

const openingAmendRefusal = (
  reason: EnforcedRiskOpeningAmendRefusal,
  found: { readonly fittingPrice?: number | null } = {},
  entries?: readonly EnforcedRiskUnknownBracketEntry[],
): Extract<EnforcedRiskOpeningAmendDecision, { kind: 'refuse' }> => {
  const fittingPrice = found.fittingPrice ?? null;
  const why =
    reason === 'notOpeningOrder'
      ? riskMessage(
          { kind: 'openingAmendNotOpening', params: {} },
          "This order isn't a new entry, so it can't be changed as one.",
        )
      : reason === 'orderNotFound'
        ? riskMessage(
            { kind: 'openingAmendOrderNotFound', params: {} },
            'The order is not in the book. Refresh the orders and retry.',
          )
        : reason === 'stopCoversLess'
          ? riskMessage(
              { kind: 'openingAmendStopSize', params: {} },
              'We can’t confirm that this order’s stop loss would cover the new size. Cancel it and place a new order instead.',
            )
          : reason === 'exceedsMaxLoss'
            ? riskMessage({ kind: 'openingAmendOver', params: {} }, 'It would take the trade past the max loss.')
            : refusalMessage(reason, entries);
  const fitting = [...(fittingPrice === null ? [] : [`The farthest price that fits is ${sizeText(fittingPrice)}.`])];
  return {
    kind: 'refuse',
    reason,
    fittingPrice,
    ...(entries?.length ? { unknownBracketEntries: entries } : {}),
    ...riskMessage(
      { kind: 'openingAmendRefused', params: { why: why.messageInfo, fittingPrice } },
      ['Order not changed.', why.message, ...fitting].join(' '),
    ),
  };
};

/**
 * Enforced risk for an amend of a resting opening order's price or size (TEAL-476, closing design §10.1). The row in
 * `book` holds the order before the amend; the book is the one the gate reads (`withReservations`, after
 * `reserveRestingEntries`). A smaller order at the same terms passes unread. Otherwise the amend passes as asked where
 * the trade's committed loss stays within the larger of the max loss and a bounded loss before it (v1's rule, except
 * that an unbounded trade bounds nothing: there only an amend leaving it bounded within the max loss passes), and
 * where it does not:
 * - A larger order is capped at the asked terms, from every source as an opening is, to the most whole lots that fit
 *   within the max loss: the opening's own solve (`solveAvailableSize`) seeded from the order at size 0, so it is sized
 *   against the budget without its own contribution. Only a cap above the order's current size counts.
 * - Otherwise a price change keeps its size: a person's (`'snap'`) pulls the price back to the farthest tick toward the
 *   asked one that fits (`searchStopTick`); a program's (`'refuse'`) is refused, as a program's stop edit is (TEAL-464).
 *   A stop-limit's limit change is never searched. Refusals name that price where there is one.
 * The host sends and reserves (`reserveAmend`) the returned terms. Amends send a new total quantity, so inside a
 * cancel-and-replace gap a lot fills at the old or the new terms, never both, so the new terms pay no better than the
 * old (fail closed: every lot, not only what the old order held). Only a working opening row is judged here.
 */
const decideOpeningAmendModelled = (
  book: EnforcedRiskBook,
  amend: EnforcedRiskOpeningAmend,
  mode: 'snap' | 'refuse',
): EnforcedRiskOpeningAmendDecision => {
  const { policy, ctx } = book;
  if (policy.kind !== 'enforced' || ctx.market.isSpot || ctx.market.option) return { kind: 'allow' };
  const row = book.orders.find((order) => order.id === amend.orderId);
  if (!row) return openingAmendRefusal('orderNotFound');
  if (!isWorkingOpeningOrder(row, row.side)) return openingAmendRefusal('notOpeningOrder');
  const { toPrice, toNativeSize } = amend;
  if (!(Number.isFinite(toNativeSize) && toNativeSize >= 0)) return openingAmendRefusal('unknownSize');
  const fromSize = book.nativeRemaining(row);
  const triggered = row.type !== OrderType.Limit && row.type !== OrderType.Market;
  // a limit at its trigger is still a limit (review B, round 2: dropping it priced a new limit at the old one)
  const fromLimit =
    triggered && validPrice(row.extra?.conditionalOrderPrice) ? row.extra.conditionalOrderPrice : undefined;
  // the walk fills such an entry at its limit: an amend that does not say where it goes cannot be priced
  if (fromLimit !== undefined && amend.toLimitPrice === undefined) return openingAmendRefusal('noPrice');
  // a trigger entry may gain a limit; a plain limit order has none to move
  const limitPrice = triggered && amend.toLimitPrice !== fromLimit ? amend.toLimitPrice : undefined;
  const samePrice = toPrice === row.price && limitPrice === undefined;
  // a smaller order at the same terms can only lower the trade's loss
  if (samePrice && Number.isFinite(fromSize) && toNativeSize <= fromSize) return { kind: 'allow' };
  if (!book.positionsLoaded) return openingAmendRefusal('positionsNotLoaded');
  if (!validSize(fromSize) && fromSize !== 0) return openingAmendRefusal('unknownSize');
  if (
    !validPrice(toPrice) ||
    !validPrice(row.price) ||
    (limitPrice !== undefined && !validPrice(limitPrice)) ||
    !validPrice(book.referencePrice) ||
    !conversionReady(ctx)
  ) {
    return openingAmendRefusal('noPrice');
  }
  if (!costsReady(ctx, policy)) return openingAmendRefusal('invalidFeeOrBuffer');
  const side = sideOfOrder(row.side);
  const position = sidePosition(book, side);
  if (position === null) return openingAmendRefusal('unknownSize');
  // a stop that is an order of its own keeps its size, and part of it may belong to what already filled (TEAL-1404)
  // where its own stop follows it after a part fill too, that stop is read as if nothing had filled
  const filled = amend.stopFollowsPartFill ? 0 : row.filled;
  const stops = waitingEntryStops(book).filter((stop) => isWaitingEntryLeg(stop, [row]));
  const stopSize = listedSizeOf(book, { ...row, filled }, stops);
  // once part has filled, size 0 is the whole position's only where the exchange marks it so or the host knows it
  const isWhole =
    stopSize === Infinity && (amend.stopFollowsPartFill === true || stops.every((stop) => stop.close === true));
  if (
    toNativeSize > fromSize &&
    (isPartlyStopped(stopSize, toNativeSize) || (stopSize !== undefined && row.filled > 0 && !isWhole))
  )
    return openingAmendRefusal('stopCoversLess');

  // inside a cancel-and-replace gap a lot may fill at the old terms: the new ones pay no better than they would
  const fromFill = entryFillOf(row);
  const priorWorst = book.worstFillOf?.(row);
  const gapFill = (price: number) => {
    const to = entryFillOf({ ...row, price, extra: { ...row.extra, conditionalOrderPrice: limitPrice ?? fromLimit } });
    const worse = worseFillOf(side, policy.bufferBps, to, fromFill);
    return fromSize > 0 && worse !== to
      ? priorWorst
        ? worseFillOf(side, policy.bufferBps, priorWorst, worse)
        : worse
      : priorWorst;
  };
  const projectAt = (nativeSize: number, price: number) =>
    projectOpeningAmend(book, row, nativeSize, price, limitPrice, gapFill(price), filled);
  const modelAt = (nativeSize: number, price: number) =>
    modelTrade(projectAt(nativeSize, price), side, policy, position);
  const before = modelTrade(book, side, policy, position);
  if (before.unknown) return openingAmendRefusal(before.unknown, {}, before.unknownBracketEntries);
  // the budget's reading (TEAL-525): an over-read the listing clears is neither headroom nor "already over". The
  // headroom is what the venue surely lost before: the listing's worst where it read the book, else the strict walk's
  // venue floor, as stop edits take it (review B, round 5: a strict over-read let the venue go 72.76 → 112.95 past 105).
  // A trade the strict walk reads unbounded bounds nothing.
  const beforeLoss = listedCommittedLoss(book, side, policy, position, before);
  const venueBefore =
    beforeLoss < before.committedLoss
      ? beforeLoss
      : before.worldsUnpriced
        ? -Infinity
        : Math.min(before.venueFloor, before.committedLoss);
  const ceiling = Math.max(before.maxLoss, Number.isFinite(before.committedLoss) ? venueBefore : 0);
  const fitsAt = (nativeSize: number, price: number) => {
    const model = modelAt(nativeSize, price);
    return !model.unknown && Number.isFinite(model.committedLoss) && model.committedLoss <= ceiling + LOSS_EPSILON;
  };
  const asked = modelAt(toNativeSize, toPrice);
  if (asked.unknown) return openingAmendRefusal(asked.unknown, {}, asked.unknownBracketEntries);
  if (Number.isFinite(asked.committedLoss) && asked.committedLoss <= ceiling + LOSS_EPSILON) return { kind: 'allow' };
  // judged as the budget reads it (TEAL-525): where the strict walk over-reads the amended book, its listed worst, which
  // a gap fill at the old terms leaves unlisted (fail closed)
  const askedLoss = listedCommittedLoss(projectAt(toNativeSize, toPrice), side, policy, position, asked);
  if (Number.isFinite(askedLoss) && askedLoss <= ceiling + LOSS_EPSILON) return { kind: 'allow' };

  const overRisked = beforeLoss > before.maxLoss + LOSS_EPSILON;
  const reason: EnforcedRiskOpeningAmendRefusal = overRisked
    ? 'overRisked'
    : Number.isFinite(asked.committedLoss)
      ? 'exceedsMaxLoss'
      : asked.entriesBeyondLastStop > 0
        ? 'beyondLastStop'
        : 'notFullyStopped';
  const lotStep = book.lotStep;
  /** The most whole lots at the asked terms that fit within the max loss, above the order's size; null otherwise. */
  const capped = ((): number | null => {
    if (overRisked || !validPrice(lotStep) || !(toNativeSize > fromSize)) return null;
    const without = modelAt(0, toPrice);
    if (without.unknown || !Number.isFinite(without.committedLoss)) return null;
    const size = solveAvailableSize(toNativeSize, lotStep, without.maxLoss, without.committedLoss, (nativeSize) =>
      modelAt(nativeSize, toPrice),
    );
    return size >= lotStep - EPSILON && size > fromSize + EPSILON ? size : null;
  })();
  if (capped !== null) {
    const model = modelAt(capped, toPrice);
    return {
      kind: 'cap',
      adjusted: 'size',
      price: toPrice,
      nativeSize: capped,
      committedLoss: model.committedLoss,
      maxLoss: model.maxLoss,
      ...riskMessage(
        {
          kind: 'openingAmendCapped',
          params: {
            adjusted: 'size',
            nativeSize: capped,
            price: toPrice,
            requestedNativeSize: toNativeSize,
            requestedPrice: toPrice,
          },
        },
        `Size capped from ${sizeText(toNativeSize)} to ${sizeText(capped)} to stay within the max loss.`,
      ),
    };
  }
  if (samePrice || limitPrice !== undefined || overRisked) return openingAmendRefusal(reason);

  const tick = ctx.market.precision.price;
  const down = toPrice < row.price;
  const searched = validPrice(tick)
    ? searchStopTick(row.price, toPrice, tick, down, (price) => fitsAt(toNativeSize, price))
    : null;
  // rounding to the tick can land on or behind the old price, which moves nothing
  const fittingPrice = searched !== null && (down ? searched < row.price : searched > row.price) ? searched : null;
  if (mode === 'snap' && fittingPrice !== null) {
    const model = modelAt(toNativeSize, fittingPrice);
    return {
      kind: 'cap',
      adjusted: 'price',
      price: fittingPrice,
      nativeSize: toNativeSize,
      committedLoss: model.committedLoss,
      maxLoss: model.maxLoss,
      ...riskMessage(
        {
          kind: 'openingAmendCapped',
          params: {
            adjusted: 'price',
            nativeSize: toNativeSize,
            price: fittingPrice,
            requestedNativeSize: toNativeSize,
            requestedPrice: toPrice,
          },
        },
        `Price moved to ${sizeText(fittingPrice)}, the farthest that stays within the max loss.`,
      ),
    };
  }
  return openingAmendRefusal(reason, { fittingPrice });
};

/** `book` with the stops of waiting entries, but for `kept`'s, read as any other stop; undefined where it lists none. */
const withEntryStopsUnattached = (book: EnforcedRiskBook, kept?: Order): EnforcedRiskBook | undefined => {
  const rows = new Map<Order, Order>();
  const orders = book.orders.map((order, i) => {
    if (!isWaitingEntryLeg(order, book.orders) || (kept && isWaitingEntryLeg(order, [kept]))) return order;
    const row: Order = { ...order, id: `unattached:${i}`, parentId: undefined };
    rows.set(row, order);
    return row;
  });
  if (rows.size === 0) return undefined;
  const { legOf } = book;
  const of = (order: Order) => rows.get(order) ?? order;
  return {
    ...book,
    orders,
    nativeRemaining: (order) => book.nativeRemaining(of(order)),
    ...(legOf && { legOf: (order: Order) => legOf(of(order)) }),
  };
};

/**
 * `decideOpeningAmendModelled`, and for a larger order also with its stop row read as any other stop: it passes only
 * where both allow it, at the terms both do (TEAL-1404).
 */
export const decideOpeningAmend = (
  book: EnforcedRiskBook,
  amend: EnforcedRiskOpeningAmend,
  mode: 'snap' | 'refuse',
): EnforcedRiskOpeningAmendDecision => {
  const decision = decideOpeningAmendModelled(book, amend, mode);
  const row = book.orders.find((order) => order.id === amend.orderId);
  if (decision.kind === 'refuse' || !row || !(amend.toNativeSize > book.nativeRemaining(row))) return decision;
  const unattached = withEntryStopsUnattached(book);
  if (!unattached) return decision;
  const strict = decideOpeningAmendModelled(unattached, amend, mode);
  if (strict.kind === 'refuse') {
    // where it passes with only its own stop row believed, that stop is what is not confirmed: say so
    const others = withEntryStopsUnattached(book, row);
    const isOwnStop = !others || decideOpeningAmendModelled(others, amend, mode).kind !== 'refuse';
    return isOwnStop ? openingAmendRefusal('stopCoversLess') : strict;
  }
  if (decision.kind === 'allow') return strict;
  if (strict.kind === 'allow') return decision;
  if (strict.adjusted !== decision.adjusted) return openingAmendRefusal('exceedsMaxLoss');
  const isTighter =
    strict.adjusted === 'size'
      ? strict.nativeSize < decision.nativeSize
      : Math.abs(strict.price - row.price) < Math.abs(decision.price - row.price);
  return isTighter ? strict : decision;
};
