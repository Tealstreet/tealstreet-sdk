import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type { LossWalkOrder } from '@tealstreet/safe-cex/src/utils/risk';
import type { EnforcedRiskAccountPolicy, EnforcedRiskMaxLoss } from './enforcedRiskSettings';
import type { RiskCurrencyContext } from './riskCurrency';

import { roundDownToMultiple } from '@tealstreet/math/src/roundDownToMultiple';
import { roundToNearestMultipleDown } from '@tealstreet/math/src/roundToNearestMultiple';
import { roundUpToMultiple } from '@tealstreet/math/src/roundUpToMultiple';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { nativePositionSize } from '@tealstreet/safe-cex/src/utils/nativePositionSize';
import { walkLossDirection } from '@tealstreet/safe-cex/src/utils/risk';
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
  readonly price: number;
  readonly nativeSize: number;
  readonly marketFilled: boolean;
}

/** Opening size the order list cannot show: running chases and TWAPs, Unknown-outcome sends. */
export interface EnforcedRiskWorkingEntry extends EnforcedRiskLeg {
  readonly side: OrderSide;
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
  /** A stop-market trigger sent with the order (`PlaceOrderOpts.stopLoss`); it prices the order's own size. */
  readonly attachedStop?: number;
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
   * edited must already sit at the worse of its old and new price (§10).
   */
  readonly orders: readonly Order[];
  /** Native remaining size (`orderNativeRemaining` on web); a sized stop reading 0 protects nothing. */
  readonly nativeRemaining: (order: Order) => number;
  /** Last price: what decides which side of the market an order rests on. */
  readonly referencePrice: number | undefined;
  /** `nativeLotStep`; undefined when the venue's units are unknown. */
  readonly lotStep: number | undefined;
  readonly plannedStops?: { readonly long?: number; readonly short?: number };
  readonly extraEntries?: readonly EnforcedRiskWorkingEntry[];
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
  | 'invalidFeeOrBuffer';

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
// a stop being cancelled protects nothing
const WORKING_STOP = new Set<string>([OrderStatus.Open, OrderStatus.Creating, OrderStatus.Updating]);

const EPSILON = 1e-9;

const sideOfOrder = (side: OrderSide) => (side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short);
const entrySideOf = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell);
const sumSizes = (legs: readonly EnforcedRiskLeg[]) => legs.reduce((total, leg) => total + leg.nativeSize, 0);
const isHedged = (positions: readonly Position[]) => positions.some((p) => p.positionMode === PositionMode.Hedged);
const isPositiveFinite = (value: number | undefined): value is number =>
  typeof value === 'number' && Number.isFinite(value) && value > 0;
const validPrice = isPositiveFinite;
const validSize = isPositiveFinite;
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

export interface EnforcedRiskExposure {
  readonly reducingSize: number;
  readonly openingSize: number;
  readonly openingSide: PositionSide;
  /** One-way mode against a position whose native size is unknown: the split cannot be known. */
  readonly unknown: boolean;
}

/**
 * Split an order into what it closes and what it opens (§5.4). Reduce-only orders and close
 * paths are all reducing and never sized. In one-way mode an opposite-side order closes up to
 * the position and opens the excess on the other side; in hedge mode the targeted leg decides.
 */
export const classifyExposure = (
  candidate: EnforcedRiskCandidate,
  positions: readonly Position[],
  market: RiskCurrencyContext['market'],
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
  const reducingSize = Math.min(total, opposite);
  return { reducingSize, openingSize: Math.max(0, total - reducingSize), openingSide, unknown: false };
};

type WalkEntry = LossWalkOrder & { role: 'entry'; candidate: boolean };
type WalkStop = LossWalkOrder & { role: 'stop'; orderId?: string; exitPrice: number; marketExit: boolean };
type WalkItem = WalkEntry | WalkStop;

interface TradeModel {
  readonly side: PositionSide;
  readonly stopState: EnforcedRiskStopState;
  /** Infinity when the trade's loss is unbounded (no stop, or part of it unstopped). */
  readonly committedLoss: number;
  readonly maxLoss: number;
  readonly slices: readonly EnforcedRiskStopSlice[];
  /** Existing loss-side entries past the last stop: they would open a stopless position. */
  readonly entriesBeyondLastStop: number;
  readonly candidateBeyondLastStop: boolean;
  /** A working entry whose size or price cannot be read: the model is not an answer. */
  readonly unknown?: 'unknownSize' | 'noPrice';
}

interface ModelOptions {
  readonly candidateLegs?: readonly EnforcedRiskLeg[];
  readonly attachedStop?: number;
  readonly withoutWorkingEntries?: boolean;
  readonly stopPriceOverride?: { readonly orderId: string; readonly price: number };
}

const resolveMaxLoss = (book: EnforcedRiskBook, maxLoss: EnforcedRiskMaxLoss, conversionPrice: number): number => {
  if (maxLoss.kind === 'percentOfAdjustedBalance') {
    return Number.isFinite(book.adjustedBalance) && book.adjustedBalance > 0
      ? (maxLoss.value / 100) * book.adjustedBalance
      : 0;
  }
  return quoteToRiskCurrency(book.ctx, maxLoss.value, conversionPrice);
};

/**
 * The forward function (§4.1): if price walks from here toward the stops, filling every
 * working entry and every stop on the way, what does the trade lose, fees and buffer
 * included? The walk's structure is the chart's (`walkLossDirection`); its slices are priced
 * with the inverse-safe PnL helper over native sizes, lot by lot, so no averaged entry is
 * needed and linear, inverse and quanto markets share one path.
 */
const modelTrade = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  position: SidePosition,
  options: ModelOptions = {},
): TradeModel => {
  const { ctx } = book;
  const reference = book.referencePrice as number;
  const isLong = side === PositionSide.Long;
  const entrySide = entrySideOf(side);
  const buffer = policy.bufferBps / 10_000;
  const feeRate = takerFeeOf(ctx);
  const entryFill = (price: number, market: boolean) => (market ? price * (isLong ? 1 + buffer : 1 - buffer) : price);
  const exitFill = (price: number, market: boolean) => (market ? price * (isLong ? 1 - buffer : 1 + buffer) : price);
  const onLossSide = (price: number) => (isLong ? price < reference : price > reference);
  const fee = (size: number, price: number) => Math.abs(positionValueInRiskCurrency(ctx, size, price)) * feeRate;
  const loss = (size: number, entry: number, exit: number) => -pnlInRiskCurrency(ctx, size, entry, exit, isLong);

  const flat = position.nativeSize <= 0;
  // One-way mode: with the other side open, this side's orders close it first, so none is an entry here.
  const otherSideOpen =
    !isHedged(book.positions) &&
    book.positions.some((p) => p.side !== side && (nativePositionSize(p, ctx.market) ?? 0) > 0);

  const lots: Lot[] = position.lots.map((lot) => ({ ...lot }));
  let committed = 0;
  let unknown: TradeModel['unknown'];
  const walkItems: WalkItem[] = [];
  const addEntry = (leg: EnforcedRiskLeg, candidate: boolean) => {
    if (leg.nativeSize === 0) return;
    if (!validSize(leg.nativeSize)) {
      unknown ??= 'unknownSize';
      return;
    }
    let legPrice = leg.price;
    if (!validPrice(legPrice)) {
      // a market row fills at the market; a resting row with no price could rest anywhere
      if (!leg.marketFilled) {
        unknown ??= 'noPrice';
        return;
      }
      legPrice = reference;
    }
    const price = entryFill(legPrice, leg.marketFilled);
    if (!leg.marketFilled && onLossSide(legPrice)) {
      walkItems.push({
        role: 'entry',
        candidate,
        type: OrderType.Limit,
        price,
        amount: leg.nativeSize,
        filled: 0,
        remaining: leg.nativeSize,
        reduceOnly: false,
      });
      return;
    }
    // Profit-side and market entries fill before price turns toward the stops: the worst case.
    lots.push({ size: leg.nativeSize, price });
    committed += fee(leg.nativeSize, price);
  };

  let hasVenueStop = false;
  for (const order of book.orders) {
    if (order.side === entrySide) {
      if (options.withoutWorkingEntries || otherSideOpen) continue;
      if (order.reduceOnly || order.close || !WORKING_ENTRY.has(order.status)) continue;
      const limit = order.type === OrderType.Conditional ? order.extra?.conditionalOrderPrice : undefined;
      const resting = order.type === OrderType.Limit || validPrice(limit);
      addEntry(
        {
          price: validPrice(limit) ? limit : order.price,
          nativeSize: book.nativeRemaining(order),
          marketFilled: !resting,
        },
        false,
      );
      continue;
    }
    if (order.type === OrderType.Limit || order.type === OrderType.Market) continue;
    // A trailing stop is full only by the same evidence as any stop: a sized one (Binance COIN-M
    // reports them with `close: false`) protects only its native size. The chart's walk still ends at it.
    const full = order.close === true || order.amount === 0;
    if (!(order.reduceOnly || full) || !WORKING_STOP.has(order.status)) continue;
    const trigger =
      options.stopPriceOverride?.orderId === order.id ? options.stopPriceOverride.price : (order.price as number);
    if (!validPrice(trigger) || !onLossSide(trigger)) continue;
    const limit = order.type === OrderType.Conditional ? order.extra?.conditionalOrderPrice : undefined;
    const size = full ? 0 : book.nativeRemaining(order);
    // a sized stop with nothing left to close (or an unreadable size) is not a full stop
    if (!full && !validSize(size)) continue;
    hasVenueStop = true;
    walkItems.push({
      role: 'stop',
      orderId: order.id,
      exitPrice: validPrice(limit) ? limit : trigger,
      marketExit: !validPrice(limit),
      // never TrailingStopLoss: the shared walk would treat it as full whatever its size
      type: OrderType.StopLoss,
      price: trigger,
      amount: size,
      filled: 0,
      remaining: size,
      reduceOnly: true,
    });
  }
  if (!options.withoutWorkingEntries && !otherSideOpen) {
    for (const entry of book.extraEntries ?? []) if (entry.side === entrySide) addEntry(entry, false);
  }

  let stopState: EnforcedRiskStopState = hasVenueStop ? 'fully' : 'none';
  const planned = isLong ? book.plannedStops?.long : book.plannedStops?.short;
  if (!hasVenueStop && flat && validPrice(planned) && onLossSide(planned)) {
    stopState = 'planned';
    walkItems.push({
      role: 'stop',
      exitPrice: planned,
      marketExit: true,
      type: OrderType.StopLoss,
      price: planned,
      amount: 0,
      filled: 0,
      remaining: 0,
      reduceOnly: true,
    });
  }

  // The candidate either brings its own stop, priced alone, or rides the book's stops.
  let attachedLoss = 0;
  const attachedExit = validPrice(options.attachedStop) ? exitFill(options.attachedStop, true) : undefined;
  for (const leg of options.candidateLegs ?? []) {
    if (attachedExit === undefined) {
      addEntry(leg, true);
      continue;
    }
    const price = entryFill(leg.price, leg.marketFilled);
    // a stop already through the fill fires at once and exits at the fill, less the buffer
    const atFill = exitFill(leg.price, true);
    const exit = isLong ? Math.min(attachedExit, atFill) : Math.max(attachedExit, atFill);
    attachedLoss += loss(leg.nativeSize, price, exit) + fee(leg.nativeSize, price) + fee(leg.nativeSize, exit);
  }

  // Ties: an entry fills before a stop at the same price.
  const tieRank = (item: WalkItem) => (item.role === 'entry' ? 0 : 1);
  walkItems.sort((a, b) =>
    a.price === b.price ? tieRank(a) - tieRank(b) : isLong ? b.price - a.price : a.price - b.price,
  );
  const startSize = lots.reduce((total, lot) => total + lot.size, 0);
  const steps = walkLossDirection<WalkItem>(
    { size: startSize, entryPrice: reference },
    walkItems,
    (item) => item.remaining,
  );

  const slices: EnforcedRiskStopSlice[] = [];
  let lastStopExit: number | undefined;
  for (const step of steps) {
    const item = step.order;
    if (item.role === 'entry') {
      const added = step.sizeAfter - step.sizeBefore;
      lots.push({ size: added, price: item.price });
      committed += fee(added, item.price);
      continue;
    }
    const exit = exitFill(item.exitPrice, item.marketExit);
    lastStopExit = exit;
    let toClose = step.realized;
    let sliceLoss = fee(toClose, exit);
    while (toClose > EPSILON && lots.length > 0) {
      const lot = lots[0];
      const take = Math.min(lot.size, toClose);
      sliceLoss += loss(take, lot.price, exit);
      lot.size -= take;
      toClose -= take;
      if (lot.size <= EPSILON) lots.shift();
    }
    committed += sliceLoss;
    slices.push({ orderId: item.orderId, price: item.price, closedSize: step.realized, loss: sliceLoss });
  }

  const visited = new Set(steps.map((step) => step.order));
  const unvisitedEntries = walkItems.filter((item): item is WalkEntry => item.role === 'entry' && !visited.has(item));
  const last = steps[steps.length - 1];
  const remaining = last ? last.sizeAfter : startSize;
  const endedAtFullStop = last?.kind === 'fullStop';
  const fullStopBeyond = walkItems.some((item) => item.role === 'stop' && item.remaining === 0 && !visited.has(item));

  if (stopState !== 'none' && stopState !== 'planned') {
    if (endedAtFullStop || (remaining <= EPSILON && fullStopBeyond)) stopState = 'fully';
    else if (remaining <= EPSILON) stopState = 'sizedLadder';
    else stopState = 'partially';
  }
  const unbounded = remaining > EPSILON || (stopState === 'none' && (startSize > 0 || walkItems.length > 0));
  const conversionPrice = lastStopExit ?? attachedExit ?? (validPrice(planned) ? exitFill(planned, true) : reference);
  return {
    side,
    stopState,
    committedLoss: unbounded ? Infinity : committed + attachedLoss,
    maxLoss: resolveMaxLoss(book, policy.maxLoss, conversionPrice),
    slices,
    entriesBeyondLastStop: unvisitedEntries.filter((item) => !item.candidate).length,
    candidateBeyondLastStop: unvisitedEntries.some((item) => item.candidate),
    ...(unknown ? { unknown } : {}),
  };
};

const scaleLegs = (legs: readonly EnforcedRiskLeg[], factor: number): EnforcedRiskLeg[] =>
  legs.map((leg) => ({ ...leg, nativeSize: leg.nativeSize * factor }));

const refusal = (
  reason: EnforcedRiskRefusal,
  exposure: Pick<EnforcedRiskExposure, 'reducingSize' | 'openingSize'>,
  model?: Pick<TradeModel, 'committedLoss' | 'maxLoss'>,
): EnforcedRiskDecision => ({
  kind: 'refuse',
  reason,
  reducingSize: exposure.reducingSize,
  openingSize: exposure.openingSize,
  ...(model && Number.isFinite(model.committedLoss)
    ? { committedLoss: model.committedLoss, maxLoss: model.maxLoss }
    : {}),
});

/**
 * The single admission decision (§5): allow, fits, cap or refuse. Reducing orders return
 * before any size check (R3). An opening order may only keep the trade's committed loss
 * within the max loss; an over-risked trade admits no opening order (R1, R5). The available
 * size is solved from the forward function's linearity and then re-verified on the floored
 * size; the forward function, not the solve, is what admits.
 */
export const decideEnforcedRisk = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate): EnforcedRiskDecision => {
  const { policy, ctx } = book;
  if (policy.kind === 'off') return { kind: 'allow', why: 'modeOff' };
  if (policy.kind === 'exempt') return { kind: 'allow', why: 'exempt' };
  if (ctx.market.isSpot || ctx.market.option) return { kind: 'allow', why: 'notEnforcedMarket' };
  // R3 needs no size; anything else with an unreadable leg is never sized, sent or dropped
  const sized = candidate.legs.length > 0 && candidate.legs.every((leg) => validSize(leg.nativeSize));
  if (!sized && !candidate.reduceOnly && !candidate.closesPosition) {
    return refusal('unknownSize', { reducingSize: 0, openingSize: 0 });
  }

  const exposure = classifyExposure(candidate, book.positions, ctx.market);
  if (exposure.openingSize <= 0 && !exposure.unknown) return { kind: 'allow', why: 'reducing' };
  if (!book.positionsLoaded) return refusal('positionsNotLoaded', exposure);
  if (exposure.unknown) return refusal('unknownSize', exposure);
  if (
    !validPrice(book.referencePrice) ||
    !conversionReady(ctx) ||
    candidate.legs.some((leg) => !validPrice(leg.price))
  ) {
    return refusal('noPrice', exposure);
  }
  if (!costsReady(ctx, policy)) return refusal('invalidFeeOrBuffer', exposure);
  const position = sidePosition(book, exposure.openingSide);
  if (position === null) return refusal('unknownSize', exposure);

  const before = modelTrade(book, exposure.openingSide, policy, position);
  if (before.unknown) return refusal(before.unknown, exposure);
  const hasAttached = validPrice(candidate.attachedStop);
  if (before.stopState === 'none') {
    // Flat with no working entries, an order bringing its own stop is the whole trade.
    if (!(hasAttached && Number.isFinite(before.committedLoss))) return refusal('noStop', exposure);
  }
  if (before.stopState === 'partially') return refusal('notFullyStopped', exposure);
  if (before.committedLoss > before.maxLoss + EPSILON) return refusal('overRisked', exposure, before);

  const openingLegs = scaleLegs(candidate.legs, exposure.openingSize / sumSizes(candidate.legs));
  const withCandidate = (legs: readonly EnforcedRiskLeg[]) =>
    modelTrade(book, exposure.openingSide, policy, position, {
      candidateLegs: legs,
      attachedStop: candidate.attachedStop,
    });
  const after = withCandidate(openingLegs);
  if (after.candidateBeyondLastStop) return refusal('beyondLastStop', exposure, before);
  if (!Number.isFinite(after.committedLoss)) {
    return refusal(before.stopState === 'sizedLadder' ? 'needsAttachedStop' : 'notFullyStopped', exposure, before);
  }
  if (after.committedLoss <= after.maxLoss + EPSILON) {
    return { kind: 'fits', ...pickSizes(exposure), committedLoss: after.committedLoss, maxLoss: after.maxLoss };
  }

  const lotStep = book.lotStep;
  if (!validPrice(lotStep)) return refusal('unknownSize', exposure, before);
  const availableSize = solveAvailableSize(exposure.openingSize, lotStep, after.maxLoss, before.committedLoss, (size) =>
    withCandidate(scaleLegs(openingLegs, size / exposure.openingSize)),
  );
  if (availableSize < lotStep - EPSILON) return refusal('exceedsMaxLoss', exposure, before);
  return {
    kind: 'cap',
    ...pickSizes(exposure),
    availableSize,
    committedLoss: before.committedLoss,
    maxLoss: after.maxLoss,
  };
};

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
    return Number.isFinite(model.committedLoss) && model.committedLoss <= model.maxLoss + EPSILON;
  };
  const budget = maxLoss - committedBefore;
  const cost = evaluate(requested).committedLoss - committedBefore;
  if (!(budget > 0) || !(cost > 0)) return 0;
  const seed = lotsOf(Math.min(requested, (requested * budget) / cost));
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

export type EnforcedRiskOutcome =
  | {
      readonly send: true;
      readonly nativeSize: number;
      readonly capped: boolean;
      readonly decision: EnforcedRiskDecision;
    }
  | {
      readonly send: false;
      readonly decision: Extract<EnforcedRiskDecision, { kind: 'cap' | 'refuse' }>;
      /** What the host shows the trader; shared so every client says the same thing. */
      readonly message: string;
    };

const REFUSAL_TEXT: Record<EnforcedRiskRefusal, string> = {
  noStop: 'The trade has no stop loss.',
  notFullyStopped: 'Part of the position has no stop loss.',
  needsAttachedStop: 'Every stop is sized, so new size needs its own stop loss.',
  overRisked: 'The trade already risks more than the max loss.',
  exceedsMaxLoss: 'Not even one lot fits within the max loss.',
  beyondLastStop: 'It would fill past the last stop loss.',
  unknownSize: 'A position or order size cannot be read. Retry when the data returns.',
  positionsNotLoaded: 'Positions have not loaded. Retry when they have.',
  noPrice: 'There is no price to measure the risk at. Retry when prices return.',
  invalidFeeOrBuffer: "The market's taker fee or the safety buffer is invalid.",
};

const openingRefusalMessage = (decision: Extract<EnforcedRiskDecision, { kind: 'cap' | 'refuse' }>) => {
  const why =
    decision.kind === 'cap'
      ? `Only ${decision.availableSize} fits within the max loss.`
      : REFUSAL_TEXT[decision.reason];
  // refuse mode sends no part of a flip; the close on its own is never refused (R3)
  return decision.reducingSize > 0
    ? `Not sent: this order would flip the position, and its opening part is refused. ${why} A reduce-only close of the existing position goes through.`
    : `Not sent. ${why}`;
};

/**
 * What a primitive sends (§5.3). `cap` where a person pressed one key or clicked once,
 * `refuse` where a program acts on the result. A capped one-way flip whose opening part
 * does not fit at all still sends its closing part, which always goes through (R3). A
 * refused flip sends nothing, and its message says a reduce-only close would go through.
 */
export const enforceOpeningRisk = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  mode: EnforcedRiskGateMode,
): EnforcedRiskOutcome => {
  const decision = decideEnforcedRisk(book, candidate);
  if (decision.kind === 'allow' || decision.kind === 'fits') {
    return { send: true, nativeSize: sumSizes(candidate.legs), capped: false, decision };
  }
  if (mode === 'refuse') return { send: false, decision, message: openingRefusalMessage(decision) };
  const nativeSize = decision.reducingSize + (decision.kind === 'cap' ? decision.availableSize : 0);
  return nativeSize > 0
    ? { send: true, nativeSize, capped: true, decision }
    : { send: false, decision, message: openingRefusalMessage(decision) };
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
  const bounded = Number.isFinite(model.committedLoss);
  let available: Pick<EnforcedRiskBudget, 'availableSize' | 'availableSizeIsLowerBound'> = {};
  if (assumedFill && validPrice(assumedFill.price)) {
    const probe = (book.lotStep ?? 1) * 1e9;
    const decision = decideEnforcedRisk(book, {
      side: entrySideOf(side),
      legs: [{ ...assumedFill, nativeSize: probe }],
      positionSide: side,
    });
    available = {
      availableSize: decision.kind === 'cap' ? decision.availableSize : decision.kind === 'fits' ? probe : 0,
      availableSizeIsLowerBound: decision.kind === 'fits',
    };
  }
  return {
    side,
    stopState: model.stopState,
    committedLoss: model.committedLoss,
    maxLoss: model.maxLoss,
    remaining: model.maxLoss - model.committedLoss,
    overBy: bounded ? Math.max(0, model.committedLoss - model.maxLoss) : 0,
    restingEntriesRisk:
      bounded && Number.isFinite(withoutEntries.committedLoss) ? model.committedLoss - withoutEntries.committedLoss : 0,
    entriesBeyondLastStop: model.entriesBeyondLastStop,
    slices: model.slices,
    ...available,
  };
};

/** Partially stopped, R5 applies to the stopped part: the slices its stops close (§5.5). */
const stoppedLoss = (model: TradeModel) =>
  Number.isFinite(model.committedLoss) ? model.committedLoss : model.slices.reduce((total, s) => total + s.loss, 0);

/**
 * The farthest trigger for `stopOrderId` that keeps committed loss within the max loss
 * (§5.6, row 19): a bisection over the forward function, rounded toward the market to the
 * price tick. Null when no price on the stop's side of the market fits.
 */
export const maxLossStopPrice = (book: EnforcedRiskBook, side: PositionSide, stopOrderId: string): number | null => {
  const { policy } = book;
  if (policy.kind !== 'enforced' || !validPrice(book.referencePrice) || !conversionReady(book.ctx)) return null;
  if (!costsReady(book.ctx, policy)) return null;
  const position = sidePosition(book, side);
  if (position === null || modelTrade(book, side, policy, position).unknown) return null;
  const tick = book.ctx.market.precision.price;
  const reference = book.referencePrice;
  const isLong = side === PositionSide.Long;
  const fitsAt = (price: number) => {
    const model = modelTrade(book, side, policy, position, { stopPriceOverride: { orderId: stopOrderId, price } });
    return stoppedLoss(model) <= model.maxLoss + EPSILON;
  };
  let near = isLong ? reference - tick : reference + tick;
  let far = isLong ? tick : reference * 100;
  if (!(near > 0) || !fitsAt(near)) return null;
  if (fitsAt(far)) return far;
  for (let i = 0; i < 100 && Math.abs(near - far) > tick / 10; i++) {
    const mid = (near + far) / 2;
    if (fitsAt(mid)) near = mid;
    else far = mid;
  }
  let price = isLong ? roundUpToMultiple(near, tick) : roundDownToMultiple(near, tick);
  if (!fitsAt(price)) price = isLong ? roundUpToMultiple(price + tick, tick) : roundDownToMultiple(price - tick, tick);
  return fitsAt(price) ? price : null;
};

export type EnforcedRiskStopEditRefusal =
  'overRisked' | 'exceedsMaxLoss' | 'noPrice' | 'unknownSize' | 'invalidFeeOrBuffer';

export type EnforcedRiskStopEditDecision =
  | { readonly kind: 'allow' }
  | { readonly kind: 'snap'; readonly price: number }
  | {
      readonly kind: 'refuse';
      readonly reason: EnforcedRiskStopEditRefusal;
      readonly maxLossPrice: number | null;
      /** What the host shows the trader; shared so every client says the same thing. */
      readonly message: string;
    };

const STOP_CLOSER_STILL_WORKS = 'Moving it closer still works.';

/** Why the trade cannot be modelled right now, or null when it can. */
const stopEditDataGap = (
  book: EnforcedRiskBook,
  side: PositionSide,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
): { reason: 'noPrice' | 'unknownSize' | 'invalidFeeOrBuffer' } | { position: SidePosition; before: TradeModel } => {
  if (!book.positionsLoaded) return { reason: 'unknownSize' };
  if (!validPrice(book.referencePrice) || !conversionReady(book.ctx)) return { reason: 'noPrice' };
  if (!costsReady(book.ctx, policy)) return { reason: 'invalidFeeOrBuffer' };
  const position = sidePosition(book, side);
  if (position === null) return { reason: 'unknownSize' };
  const before = modelTrade(book, side, policy, position);
  return before.unknown ? { reason: before.unknown } : { position, before };
};

/**
 * R5 for a stop edit (§5.6): closer always passes; farther passes while committed loss stays
 * within `max(maxLoss, committed loss before)`. Past that, UI edits snap to the max-loss price
 * and programmatic amends refuse. Over-risked, a farther edit is refused. Cancels never reach here.
 * While the trade cannot be modelled (positions unloaded, a size or price unreadable), only a move
 * closer than the stop's working price passes; anything else refuses until the data returns.
 */
export const decideStopEdit = (
  book: EnforcedRiskBook,
  side: PositionSide,
  stopOrderId: string,
  newPrice: number,
  mode: 'snap' | 'refuse',
): EnforcedRiskStopEditDecision => {
  const { policy } = book;
  if (policy.kind !== 'enforced' || book.ctx.market.isSpot || book.ctx.market.option) return { kind: 'allow' };
  // an unreadable price would drop the stop from the walk and read as less risk
  if (!validPrice(newPrice)) {
    return {
      kind: 'refuse',
      reason: 'noPrice',
      maxLossPrice: null,
      message: 'Stop not moved: the new stop price cannot be read.',
    };
  }
  const isLong = side === PositionSide.Long;
  const reference = book.referencePrice;
  // A long's stop at or above the market closes the trade: it can only cut risk.
  if (validPrice(reference) && (isLong ? newPrice >= reference : newPrice <= reference)) return { kind: 'allow' };
  const gap = stopEditDataGap(book, side, policy);
  if ('reason' in gap) {
    // The book holds the stop at the worse of old and new (§10), so a farther edit reads as no
    // move here and refuses; a stop missing from the book has no known direction and refuses too.
    const working = book.orders.find((order) => order.id === stopOrderId)?.price;
    if (validPrice(working) && (isLong ? newPrice > working : newPrice < working)) return { kind: 'allow' };
    return {
      kind: 'refuse',
      reason: gap.reason,
      maxLossPrice: null,
      message: `Stop not moved farther. ${REFUSAL_TEXT[gap.reason]} ${STOP_CLOSER_STILL_WORKS}`,
    };
  }
  const { position, before } = gap;
  const after = modelTrade(book, side, policy, position, {
    stopPriceOverride: { orderId: stopOrderId, price: newPrice },
  });
  const beforeLoss = stoppedLoss(before);
  // a fixed quote max loss converts at the stop's exit, so the proposed exit sets the cap
  if (stoppedLoss(after) <= Math.max(after.maxLoss, beforeLoss) + EPSILON) return { kind: 'allow' };
  if (beforeLoss > before.maxLoss + EPSILON) {
    return {
      kind: 'refuse',
      reason: 'overRisked',
      maxLossPrice: null,
      message: `Stop not moved farther. ${REFUSAL_TEXT.overRisked} ${STOP_CLOSER_STILL_WORKS}`,
    };
  }
  const maxLossPrice = maxLossStopPrice(book, side, stopOrderId);
  if (mode === 'snap' && maxLossPrice !== null) return { kind: 'snap', price: maxLossPrice };
  return {
    kind: 'refuse',
    reason: 'exceedsMaxLoss',
    maxLossPrice,
    message:
      maxLossPrice === null
        ? 'Stop not moved: that price risks more than the max loss.'
        : `Stop not moved: that price risks more than the max loss. The farthest stop within it is ${maxLossPrice}.`,
  };
};
