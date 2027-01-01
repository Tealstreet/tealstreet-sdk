import { roundToNearestMultiple } from '@tealstreet/math/src/roundToNearestMultiple';
import {
  Market,
  OrderSide,
  OrderStatus,
  OrderType,
  Position,
  PositionMode,
  PositionSide,
  type Order,
  type PlaceOrderOpts,
} from '@tealstreet/safe-cex/src/types';
import { DEFAULT_AMOUNT_PRECISION } from '@tealstreet/utils/src/currency/currencyUtils';
import { assertNativeReduceAmount, nativeAmountRules, sameNativeAmount } from './nativeAmountRules';
import { venueUsesBaseAmountRails } from './orderPricing';
import { ScriptValidationError } from './ScriptValidationError';

// MEXC's named policy converts every contract size, including DOGE's 100 base units.
// Other venues retain their existing fractional-lot conversion policy.
const needsFractionalLotBaseConversion = (market: Market): boolean => {
  const contractSize = market.contractSize || 1;
  return !market.isInverse && contractSize > 0 && contractSize < 1;
};

/** A reduce-only order cut to leave room for the close orders already resting, in base units. */
export type ReduceOrderLock = {
  symbol: string;
  requested: number;
  sent: number;
  total: number;
  /** Position size the resting orders keep: what the venue holds for them, plus those that fill first. */
  locked: number;
  /** How many resting close orders keep it. */
  orders: number;
  /** How many earlier orders of the same call keep it, if any do. */
  batch?: number;
};

const counted = (count: number, one: string, many: string): string => `${count} ${count === 1 ? one : many}`;

/**
 * "X of your <symbol> position is reserved by N open close orders", in base units at the market's precision. Orders of
 * the same call follow: "... and 2 earlier orders of this batch".
 */
export const reservedText = (
  lock: Pick<ReduceOrderLock, 'symbol' | 'locked' | 'total' | 'orders' | 'batch'>,
  precision: number,
): string =>
  // Close orders can outsize the position; never say more is reserved than is held.
  `${formatAmount(Math.min(lock.locked, lock.total), precision)} of your ${lock.symbol} position is reserved by ` +
  [
    ...(lock.orders > 0 || !lock.batch ? [counted(lock.orders, 'open close order', 'open close orders')] : []),
    ...(lock.batch ? [counted(lock.batch, 'earlier order of this batch', 'earlier orders of this batch')] : []),
  ].join(' and ');

/** "Reduced from 1 to 0.5: 0.5 of your <symbol> position is reserved by 1 open close order". */
export const cutText = (lock: ReduceOrderLock, precision: number): string =>
  `Reduced from ${formatAmount(Math.min(lock.requested, lock.total), precision)} to ` +
  `${formatAmount(lock.sent, precision)}: ${reservedText(lock, precision)}`;

/** Every unit of the position is held by resting close orders: nothing can be closed until they are cancelled. */
export class ReduceOrderLockedError extends Error {
  constructor(
    readonly lock: Omit<ReduceOrderLock, 'sent'>,
    precision: number,
  ) {
    super(`${reservedText(lock, precision)}; cancel them first`);
    this.name = 'ReduceOrderLockedError';
  }
}

export const formatAmount = (amount: number, precision: number): string => {
  // The step's own digits: a step of 0.25 needs two decimals, not one.
  const [mantissa, exponent] = (precision || DEFAULT_AMOUNT_PRECISION).toExponential().split('e');
  const decimals = Math.min(12, Math.max(0, (mantissa.split('.')[1]?.length ?? 0) - Number(exponent)));
  return String(Number(amount.toFixed(decimals)));
};

/** The orders of a batch before this one left nothing for it, so it is not sent. The others still go. */
export class BatchOrderLeftOutError extends Error {
  constructor(lock: Omit<ReduceOrderLock, 'sent'>, precision: number) {
    super(`Order of ${formatAmount(lock.requested, precision)} not sent: ${reservedText(lock, precision)}`);
    this.name = 'BatchOrderLeftOutError';
  }
}

/** A stop or take profit is the other way out of the same position, so it takes nothing from a close beside it. */
const fillsUntriggered = (o: PlaceOrderOpts): boolean =>
  (o.type === OrderType.Market || o.type === OrderType.Limit) && !o.triggerPrice;

/** What a close order still holds: its unfilled part. */
const unfilled = (order: Order): number => Math.max(0, order.amount - (order.filled || 0));

// Limits and take profits fill on a favourable move, stops on an adverse one. A close need only leave
// room for either side to fill in full, not both: once one side fills, the other has nothing to close.
const fillsOnFavourableMove = (o: Order) => o.type === OrderType.Limit || o.type === OrderType.TakeProfit;
const fillsOnAdverseMove = (o: Order) => o.type === OrderType.StopLoss || o.type === OrderType.TrailingStopLoss;

/** The larger of the TP-side and SL-side totals; a close order of unknown direction is added outright. */
const heldSize = (holding: readonly Order[]): number => {
  const total = (pick: (o: Order) => boolean) => holding.filter(pick).reduce((sum, o) => sum + unfilled(o), 0);
  return (
    Math.max(total(fillsOnFavourableMove), total(fillsOnAdverseMove)) +
    total((o) => !fillsOnFavourableMove(o) && !fillsOnAdverseMove(o))
  );
};

/**
 * Venues measured live to fill a full-size market close whatever is resting, cancelling the resting reduce-only
 * limits themselves: unified Bitget in hedge mode (TEAL-1174) and one-way (TEAL-1520), Bitunix in hedge mode only, as
 * our own one-way request is unmeasured there. Bitget Classic fills just the free part.
 */
const fullCloseIgnoresResting = (
  exchangeName: string | undefined,
  positionMode: PositionMode | undefined,
  bitgetAccountMode: 'classic' | 'uta' | undefined,
): boolean =>
  (exchangeName === 'bitunix' && positionMode === PositionMode.Hedged) ||
  ((exchangeName === 'bitget' || exchangeName === 'bitgetusdc') && bitgetAccountMode === 'uta');

export const downSizeReduceOrder = (
  market: Market,
  order: PlaceOrderOpts,
  positions: readonly Position[],
  orders: readonly Order[],
  price: number,
  {
    exchangeName,
    locksPositionSize = false,
    bitgetAccountMode,
    batch = [],
    onLocked,
  }: {
    exchangeName?: string;
    /** `reduceOrdersLockPositionSize`: resting reduce-only limits hold position size at the venue. */
    locksPositionSize?: boolean;
    /** The exchange's detected mode. Only `'uta'` frees stops and take profits; undetected counts them. */
    bitgetAccountMode?: 'classic' | 'uta';
    /** The orders of the same call sized before this one. */
    batch?: readonly PlaceOrderOpts[];
    /** Told whenever resting orders, not the position's own size, cut the order. */
    onLocked?: (lock: ReduceOrderLock) => void;
  } = {},
): PlaceOrderOpts => {
  if (!order.reduceOnly) return order;
  if (!price) return order;

  const positionSide = order.side === OrderSide.Buy ? PositionSide.Short : PositionSide.Long;
  const foundPositions = positions.filter(
    (p) => p.symbol === order.symbol && p.contracts > 0 && p.side === positionSide,
  );
  if (foundPositions.length === 0) return order;
  if (foundPositions.length > 1) {
    console.log('autoDownSizeReduceOrders: found multiple positions, using first');
  }
  const position = foundPositions[0];
  const positionMode = position.positionMode;

  const rules = nativeAmountRules(market, exchangeName);
  if (order.amount !== 0) assertNativeReduceAmount(order.amount, market, exchangeName);
  const fractionalLots = rules.basePerContract !== undefined || needsFractionalLotBaseConversion(market);
  const contractSize = rules.basePerContract ?? (market.contractSize || 1);
  const nativeToBase = (nativeAmount: number): number => (fractionalLots ? nativeAmount * contractSize : nativeAmount);
  const baseToNative = (baseAmount: number): number =>
    fractionalLots && contractSize > 0 ? baseAmount / contractSize : baseAmount;

  const orderAmountBase = nativeToBase(order.amount);
  const precision = market?.precision?.amount || DEFAULT_AMOUNT_PRECISION;
  const resting = (o: Order) =>
    o.symbol === order.symbol &&
    o.side === order.side &&
    (o.status === OrderStatus.Open || o.status === OrderStatus.Creating);

  // Half a step absorbs float noise between the position and its rounded native size.
  const closesAll = order.type === OrderType.Market && orderAmountBase > position.contracts - precision / 2;
  const ignoresResting = closesAll && fullCloseIgnoresResting(exchangeName, positionMode, bitgetAccountMode);

  // Close orders the venue holds size for, at any price. A unified Bitget account freezes nothing for stops and take
  // profits (TEAL-1090). Trailing stops there are unproven and Classic partly fills an oversized close, so both count.
  const frees = (o: Order) =>
    bitgetAccountMode === 'uta' && (o.type === OrderType.StopLoss || o.type === OrderType.TakeProfit);
  const holds = (o: Order) => o.reduceOnly && unfilled(o) > 0 && !frees(o);

  // Earlier orders of the same call are in no list yet, so they are counted here (TEAL-1534).
  const earlier = batch.filter(
    (o) =>
      o.reduceOnly &&
      o.symbol === order.symbol &&
      o.side === order.side &&
      fillsUntriggered(o) &&
      fillsUntriggered(order),
  );
  const taken = earlier.reduce((sum, o) => sum + nativeToBase(o.amount), 0);
  // Beside them it no longer closes the whole position, so nothing says the resting orders give way.
  const skipsResting = ignoresResting && earlier.length === 0;

  const holding = locksPositionSize && !skipsResting ? orders.filter((o) => resting(o) && holds(o)) : [];
  const locked = heldSize(holding);
  const free = position.contracts - locked;
  if (holding.length > 0 && earlier.length === 0 && roundToNearestMultiple(Math.max(0, free), precision) <= 0) {
    throw new ReduceOrderLockedError(
      { symbol: order.symbol, requested: orderAmountBase, total: position.contracts, locked, orders: holding.length },
      precision,
    );
  }

  const ordersAhead = orders.filter(
    (o) =>
      !skipsResting &&
      resting(o) &&
      !holding.includes(o) &&
      o.type === OrderType.Limit &&
      (positionMode !== PositionMode.Hedged || o.reduceOnly) &&
      ((order.side === OrderSide.Buy && o.price >= price) || (order.side === OrderSide.Sell && o.price <= price)),
  );
  // What those leave, not the requested size, is what they take from: a close that fits keeps its size (TEAL-1534).
  let available = free - taken;
  for (const o of ordersAhead) {
    available -= o.amount;
  }
  const reducedSize = Math.min(orderAmountBase, available);
  const reserved = locked + ordersAhead.reduce((sum, o) => sum + o.amount, 0) + taken;
  const lock = {
    symbol: order.symbol,
    requested: orderAmountBase,
    total: position.contracts,
    locked: reserved,
    orders: holding.length + ordersAhead.length,
    ...(earlier.length > 0 ? { batch: earlier.length } : {}),
  };
  // Alone, such an order goes out as asked, for the exchange to decide. Here we know who took the size.
  if (earlier.length > 0 && !(roundToNearestMultiple(Math.max(0, reducedSize), precision) > 0)) {
    throw new BatchOrderLeftOutError(lock, precision);
  }

  if (reducedSize <= 0) {
    return order;
  }

  const rounded = roundToNearestMultiple(reducedSize, precision);
  // Orders ahead that cover the position leave float residue (0.05 - 0.02 - 0.03 = 3.5e-18), which
  // rounds to 0. A zero amount is never an order: keep the order as placed, as when nothing is left.
  if (!(rounded > 0)) return order;
  const nativeAmount = baseToNative(rounded);
  if (venueUsesBaseAmountRails(exchangeName) && !sameNativeAmount(nativeAmount, order.amount)) {
    throw new ScriptValidationError(
      `MEXC reduce requested ${order.amount} native contracts but downsizing would send ${nativeAmount}; cancel conflicting orders or request the available quantity explicitly`,
    );
  }
  const unreserved = roundToNearestMultiple(Math.min(orderAmountBase, position.contracts), precision);
  if (reserved > 0 && rounded < unreserved) {
    onLocked?.({ ...lock, sent: rounded });
  }
  return {
    ...order,
    amount: nativeAmount,
  };
};
