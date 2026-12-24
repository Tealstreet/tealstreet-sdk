import type { OrderType } from '@tealstreet/safe-cex/src/types';

import { OrderType as OrderTypes } from '@tealstreet/safe-cex/src/types';
import { isStopLikeOrderType } from './orderPricing';

/** An order's size in contracts, fills included, and its price: a limit, or a stop's trigger. NaN when unknown. */
export interface AmendTerms {
  readonly total: number;
  readonly price: number;
}

export interface AmendFatFingerInput {
  /** Quote currency; anything not above zero means off. */
  readonly limit: number;
  readonly type: `${OrderType}`;
  readonly reduceOnly: boolean;
  /** A stop on the whole position, which can only close. */
  readonly closesPosition: boolean;
  /** The resting entry this stop or take profit is attached to; absent when to none. */
  readonly entry?: AmendTerms;
  readonly current: AmendTerms;
  readonly next: AmendTerms;
  /** Not above zero when unknown. */
  readonly markPrice: number;
  readonly isInverse: boolean;
  /** Stays the caller's: the host prices options, the plan refuses them. */
  readonly notionalOf: (total: number, price: number) => number;
}

export type AmendFatFingerProblem =
  { readonly kind: 'overLimit'; readonly notional: number } | { readonly kind: 'unknownSize' | 'unknownPrice' };

/**
 * The fat finger limit for one edit (TEAL-1167, TEAL-1177), used by the Agent's plan and by the host as it sends.
 *
 * Refuses only an edit that raises the order's value past the limit, so an order over it can be lowered. Exempt:
 * reduce-only orders, standalone take profits, whole-position stops, and an attached stop or take profit that stays
 * within its entry's size. Above it the entry's price counts too, since Bitget and ApeX Omni resize the entry with
 * it. Moving a trigger is never refused.
 */
export const amendFatFingerProblem = (input: AmendFatFingerInput): AmendFatFingerProblem | undefined => {
  const { limit, type, current, next, entry, markPrice, isInverse, notionalOf } = input;
  if (!(limit > 0) || input.reduceOnly || input.closesPosition) return undefined;
  if (type === OrderTypes.TakeProfit && !entry) return undefined;
  const isStop = isStopLikeOrderType(type as OrderType);
  // From an unknown size, any size edit may be a raise; a price edit leaves both unknown.
  const raisesSize = !Object.is(next.total, current.total) && !(next.total <= current.total);
  const raisesPrice = next.price > current.price || (next.price > 0 && !(current.price > 0));
  if (!raisesSize && (isStop || !raisesPrice)) return undefined;
  if (isStop && entry && next.total <= entry.total * (1 + 1e-9)) return undefined;
  if (!Number.isFinite(next.total)) return { kind: 'unknownSize' };
  // At its trigger alone, a stop could be lowered, enlarged while it looks cheap, then raised again unchecked.
  const priceOf = (price: number) => (isStop ? Math.max(price, markPrice, entry?.price ?? 0) : price);
  // An inverse contract is worth the same at any price.
  const prices = [next.price, ...(isStop ? [markPrice] : []), ...(isStop && entry ? [entry.price] : [])];
  if (!isInverse && !prices.every((price) => price > 0 && Number.isFinite(price))) return { kind: 'unknownPrice' };
  const notional = notionalOf(next.total, priceOf(next.price));
  if (!Number.isFinite(notional)) return { kind: 'unknownPrice' };
  if (notional <= limit || notional <= notionalOf(current.total, priceOf(current.price))) return undefined;
  return { kind: 'overLimit', notional };
};
