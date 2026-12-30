import { roundToNearestMultiple, roundToNearestMultipleDown } from '@tealstreet/math/src/roundToNearestMultiple';

/**
 * The order-sizing arithmetic, in the one place it is defined.
 *
 * This used to be a preview-only copy that "mirrored" `roundMarketCloseSize`
 * in `apps/web`, which mirrored an inline copy in `createMarketOrder`. Three
 * statements of one rule, and the drift between them was real: the web close
 * rule fell back unconditionally while `createMarketOrder` gated the fallback
 * on `reduceOnly`.
 *
 * Now `script-api-core/src/order/orderPricing.ts` DELEGATES here. It stays a
 * separate function there because its callers hold a safe-cex `Market` and
 * this package deliberately does not import safe-cex — so the split is a
 * SHAPE adapter over one rule, not a second rule.
 *
 * An opening size rounds down and a reducing one to the nearest step (TEAL-1400);
 * `orderPricing.ts` states which order is which.
 */

export const roundToStep = (value: number, step: number): number =>
  step > 0 ? roundToNearestMultiple(value, step) : value;

/** Down to a multiple of `step`; a value within float noise of a multiple is that multiple. */
export const floorToStep = (value: number, step: number): number =>
  step > 0 ? roundToNearestMultipleDown(value, step) : value;

/**
 * The market-order sizing rule, for both the preview and the host.
 *
 * `reduceOnly` decides whether the collapse-to-zero fallback applies, and that
 * is the divergence this function exists to end: `createMarketOrder` gated the
 * fallback on reduce-only while `roundMarketCloseSize` beside it fell back
 * unconditionally, so the same residual position sized differently depending
 * on which door it came through.
 *
 * The fallback matters because a residual position smaller than one lot step
 * rounds to zero, and a zero-size order is not a no-op — on venues that support
 * infinity stops it reads as the WHOLE position. Falling back to the raw size
 * keeps the residual closable instead of rejecting it client-side.
 *
 * Without `reduceOnly` the order opens or grows a position, so it is rounded down.
 */
export const roundMarketOrderSize = (
  value: number,
  step: number,
  opts: { readonly reduceOnly?: boolean } = {},
): number => {
  if (!opts.reduceOnly) return floorToStep(value, step);
  const rounded = roundToStep(value, step);
  return rounded > 0 ? rounded : value;
};

/** A reduce-only close: `roundMarketOrderSize` with the fallback always on. */
export const roundCloseSize = (value: number, step: number): number =>
  roundMarketOrderSize(value, step, { reduceOnly: true });
