import type { PlaceOrderOpts } from '../../types';

import { OrderTimeInForce, OrderType } from '../../types';

/** AGT-115: mirrors the Rust engine's `PlaceOrderOpts::stop_entry_with_attached_legs`. */
export const stopEntryWithAttachedLegs = (order: PlaceOrderOpts) =>
  order.type !== OrderType.Limit &&
  order.type !== OrderType.Market &&
  [order.stopLoss, order.takeProfit].some((leg) => leg != null && leg !== 0);

/** The Rust engine's `stop_entry_legs_refusal` copy, so both paths say the same thing. */
export const stopEntryLegsRefusal = (venue: string) =>
  `Attaching a stop-loss or take-profit to a stop entry isn't supported on ${venue}. Place the stop-loss after the entry fills.`;

/** AGT-120: mirrors the Rust engine's `PlaceOrderOpts::reduce_only_with_attached_legs`. */
export const reduceOnlyWithAttachedLegs = (order: PlaceOrderOpts) =>
  (order.reduceOnly === true || order.close === true) &&
  [order.stopLoss, order.takeProfit].some((leg) => leg != null && leg !== 0);

/** The Rust engine's `REDUCE_ONLY_LEGS_REFUSAL`, which it applies before any venue sees the order. */
export const REDUCE_ONLY_LEGS_REFUSAL =
  "A stop-loss or take-profit can't be attached to a reduce-only order. Place it as its own order.";

/** TEAL-1181: mirrors the Rust engine's `PlaceOrderOpts::resting_entry_with_attached_legs`. */
export const restingEntryWithAttachedLegs = (order: PlaceOrderOpts) =>
  order.type === OrderType.Limit &&
  order.timeInForce !== OrderTimeInForce.ImmediateOrCancel &&
  order.timeInForce !== OrderTimeInForce.FillOrKill &&
  [order.stopLoss, order.takeProfit].some((leg) => leg != null && leg !== 0);

/** The Rust engine's `resting_entry_legs_refusal`. */
export const restingEntryLegsRefusal = (venue: string) =>
  `${venue} can't attach a stop-loss or take-profit to a limit order that may rest. Place it after the order fills, or use a market order.`;

/** TEAL-1285: as the Rust engine on a Spot venue, whose legs are orders of their own. */
export const spotLimitWithAttachedLegs = (order: PlaceOrderOpts) =>
  order.type === OrderType.Limit && [order.stopLoss, order.takeProfit].some((leg) => leg != null && leg !== 0);

export const spotLimitLegsRefusal = (venue: string) =>
  `${venue} can't attach a stop-loss or take-profit to this limit order. Place it after the order fills.`;

const replacingExchanges = new WeakSet<object>();

/**
 * AGT-120: an amendment's replacement re-places an existing order's own parameters, which the
 * Rust engine never gates (its amend path is not a `PlaceOrders`). The flag is read only by the
 * synchronous gate at the top of `placeOrder`, so it never reaches a concurrent new placement.
 */
export const replacing = <T>(exchange: object, place: () => T): T => {
  replacingExchanges.add(exchange);
  try {
    return place();
  } finally {
    replacingExchanges.delete(exchange);
  }
};

/** The reduce-only legs gate for a single placement; an amendment's replacement is exempt. */
export const refusesReduceOnlyLegs = (exchange: object, order: PlaceOrderOpts) =>
  !replacingExchanges.has(exchange) && reduceOnlyWithAttachedLegs(order);
