type TwapSlicePlan = {
  symbol: string;
  size: number;
  ordersCount: number;
  randomnessPercentage: number;
  /** The amount step and the smallest order the venue takes, in the unit of `size`. */
  step: number;
  minimum: number;
};

const positive = (value: number) => (Number.isFinite(value) && value > 0 ? value : 0);

/** At most 12 decimals, without float noise, trailing zeros or exponent notation. */
const displayAmount = (value: number) => value.toFixed(12).replace(/\.?0+$/, '');

/**
 * Why a new TWAP plan cannot place its slices, with what to change, or null (AGT-286,
 * TEAL-121). The same rule as the Rust start gate (`sdk-rs/algos/twap`
 * `validate::slice_minimum`), whose text is static to spare every venue's wasm: the numbers
 * come from here. Callers read `step` and `minimum` from the engine's `sliceMinimum`.
 */
export const twapSliceMinimumError = (plan: TwapSlicePlan): string | null => {
  const { symbol, size, ordersCount, randomnessPercentage } = plan;
  const step = positive(plan.step);
  const venueMinimum = Math.max(step, positive(plan.minimum));
  // Slices are sent floored to the step, so the real minimum is the first step multiple at
  // or above the venue's (step 0.01, minimum 0.015: a 0.016 slice is sent as 0.01).
  const minimum = step > 0 ? Math.ceil(venueMinimum / step - 1e-9) * step : venueMinimum;
  if (!(minimum > 0) || !(size > 0) || !(ordersCount >= 1)) return null;
  // Randomness skews the smaller slice of each pair down by up to its percentage.
  const skew = 1 - Math.min(Math.max(randomnessPercentage || 0, 0), 100) / 100;
  const smallest = ordersCount >= 2 ? (size / ordersCount) * skew : size;
  if (smallest / minimum + 1e-9 >= 1) return null;

  let fundable = Math.floor((size * skew) / minimum + 1e-9);
  if (fundable < 1 && size / minimum + 1e-9 >= 1) fundable = 1;
  const requiredTotal = (minimum * ordersCount) / (ordersCount >= 2 ? skew : 1);
  const minimumTotal = step > 0 ? Math.ceil(requiredTotal / step - 1e-9) * step : requiredTotal;
  const advice =
    skew === 0 && ordersCount >= 2
      ? fundable === 1
        ? 'use 1 slice or reduce randomness'
        : `use 1 slice with a total size of at least ${displayAmount(minimum)}`
      : fundable >= 2
        ? `use at most ${fundable} slices or a larger size`
        : fundable === 1
          ? 'use 1 slice or a larger size'
          : `use a total size of at least ${displayAmount(minimumTotal)} for ${ordersCount} ${ordersCount === 1 ? 'slice' : 'slices'}`;
  const slice = skew < 1 && ordersCount >= 2 ? 'the smallest slice could be' : 'each slice would be';
  return `TWAP ${symbol} rejected: ${slice} ${displayAmount(smallest)}, below the minimum ${displayAmount(minimum)}; ${advice}`;
};
