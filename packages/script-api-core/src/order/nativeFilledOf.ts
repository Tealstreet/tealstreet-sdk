import type { Order } from '@tealstreet/safe-cex/src/types';

import { sameNativeAmount } from './nativeAmountRules';

/**
 * An order's fills in the unit orders are placed in, or undefined when unknown: the exchange's own count, else `filled`
 * where it adds up to `amount` with the native leaves. Without native leaves the row has one unit.
 */
export const orderNativeFilled = (
  order: Pick<Order, 'amount' | 'filled' | 'extra'>,
  remainingNative: number | undefined = order.extra?.remainingNative,
): number | undefined => {
  const known = order.extra?.filledInPlacementUnits;
  const filled = known ?? order.filled;
  if (!Number.isFinite(filled) || filled < 0) return undefined;
  // nothing filled is zero in any unit
  if (known !== undefined || remainingNative === undefined || filled === 0) return filled;
  return sameNativeAmount(filled + remainingNative, order.amount) ? filled : undefined;
};

/**
 * What a resting order has filled, in the unit orders are placed in, given its exact remaining size in that unit. For
 * the risk count, which must not read an unknown fill as none: it takes the ratio of `filled` and `remaining` there.
 * That is exact where the two share a unit. On an inverse row that does not add up it is far too large, so a caller
 * that sends a size refuses such a row first (TEAL-1641).
 */
export const nativeFilledOf = (
  order: Pick<Order, 'amount' | 'filled' | 'remaining' | 'extra'>,
  nativeRemaining: number,
): number => {
  const { filled, remaining } = order;
  if (!(remaining > 0) || !Number.isFinite(filled) || !(filled > 0)) return 0;
  return orderNativeFilled(order, nativeRemaining) || (nativeRemaining * filled) / remaining;
};
