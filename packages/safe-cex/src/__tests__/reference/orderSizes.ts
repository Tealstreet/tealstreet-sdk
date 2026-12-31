import type { PlaceOrderOpts } from '../../types';
import type { ReducingOrder } from '../../utils/onlyReduces';

import { onlyReduces } from '../../utils/onlyReduces';
import { adjust } from '../../utils/safe-math';

/** Whole steps in `value`; within float noise of a whole number it is that number (`num::whole_steps`). */
const wholeSteps = (value: number, step: number): number => {
  const quotient = value / step;
  const nearest = Math.round(quotient);
  return Math.abs(quotient - nearest) <= Math.max(1, Math.abs(quotient)) * 1e-12 ? nearest : Math.floor(quotient);
};

type SizedOrder = ReducingOrder & Pick<PlaceOrderOpts, 'amount'>;

const opens = (opts: SizedOrder, step: number, isSpot?: boolean): boolean => !onlyReduces(opts, isSpot) && step > 0;

/**
 * TEAL-1400: the Rust engine's `round_openings_down` (`sdk-rs/engine/src/order_minimum.rs`). An order that can open or
 * grow a position is rounded down to `step`; one that can only reduce is rounded to the nearest step.
 */
export const orderSize = (opts: SizedOrder, step: number, isSpot?: boolean): number =>
  opens(opts, step, isSpot) ? adjust(wholeSteps(opts.amount, step) * step, step) : adjust(opts.amount, step);

/** The same for a venue whose adapter sends the size of an order that can only reduce exactly as entered. */
export const orderSizeAsEntered = (opts: SizedOrder, step: number, isSpot?: boolean): number =>
  opens(opts, step, isSpot) ? orderSize(opts, step, isSpot) : opts.amount;

/**
 * TEAL-1400: the Rust engine's `split_lots` (`sdk-rs/engine/src/num.rs`). `lots` and `rest` add up to exactly `amount`:
 * steps that do not divide evenly go one each to the first lots, and a remainder below `min` is spread over them.
 */
export const splitLots = (amount: number, max: number, min: number, step: number): { lots: number[]; rest: number } => {
  const largest = wholeSteps(max, step);
  const total = Math.round(amount / step);
  if (!(amount > max) || !(largest >= 1) || total <= largest) return { lots: [amount], rest: 0 };
  const count = Math.ceil(total / largest);
  const tail = total % largest;
  const rest = tail * step < min * (1 - 1e-12) ? 0 : tail;
  const even = Math.floor((total - rest) / count);
  const extra = total - rest - even * count;
  const lots = Array.from({ length: count }, (_, index) => adjust((even + (index < extra ? 1 : 0)) * step, step));
  return { lots, rest: adjust(rest * step, step) };
};
