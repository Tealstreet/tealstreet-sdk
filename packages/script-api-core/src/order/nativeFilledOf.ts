import type { Order } from '@tealstreet/safe-cex/src/types';

import { sameNativeAmount } from './nativeAmountRules';

/**
 * What a resting order has filled, in the unit orders are placed in, given its exact remaining size in that unit.
 *
 * `filled` is in that unit already where the two add up to `amount`, as on Bybit and Bitget inverse, whose `remaining`
 * is in coins. Anywhere else `filled` and `remaining` share a unit, so their ratio converts it. Never use the ratio
 * without this check (TEAL-1641).
 */
export const nativeFilledOf = (
  { amount, filled, remaining }: Pick<Order, 'amount' | 'filled' | 'remaining'>,
  nativeRemaining: number,
): number => {
  if (!(remaining > 0) || !Number.isFinite(filled) || !(filled > 0)) return 0;
  return sameNativeAmount(filled + nativeRemaining, amount) ? filled : (nativeRemaining * filled) / remaining;
};
