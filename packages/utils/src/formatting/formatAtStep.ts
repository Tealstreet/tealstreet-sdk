/** Decimals past the market's step: an average of several fills may really fall between two steps. */
const EXTRA_DECIMALS = 2;
/** With no step to go by. A price derived from an order's running average is off from about the 14th digit. */
const SIGNIFICANT_DIGITS = 12;

type SteppedMarket = {
  readonly contractSize?: number | null;
  readonly precision?: { readonly price?: number; readonly amount?: number };
};

/** Never "1.234e-7". `toFixed` writes at most 100 decimals. */
const plain = (value: number): string => {
  const shortest = String(value);
  const exponent = /^-?\d(?:\.(\d+))?e([+-]\d+)$/.exec(shortest);
  if (!exponent) return shortest;
  return value.toFixed(Math.min(Math.max((exponent[1]?.length ?? 0) - Number(exponent[2]), 0), 100));
};

const fixed = (value: number, decimals: number): number => Number(value.toFixed(Math.min(Math.max(decimals, 0), 100)));

const toDigits = (value: number, digits: number): string =>
  plain(
    value === 0 || !Number.isFinite(value) ? value : fixed(value, digits - 1 - Math.floor(Math.log10(Math.abs(value)))),
  );

/** Decimals `value` needs for `digits` significant digits, without trailing zeros. */
export const decimalsAt = (value: number, digits: number): number => toDigits(value, digits).split('.')[1]?.length ?? 0;

const atStep = (value: number, step: number | undefined): string =>
  step && step > 0 && Math.abs(value) >= step
    ? plain(fixed(value, decimalsAt(step, SIGNIFICANT_DIGITS) + EXTRA_DECIMALS))
    : toDigits(value, SIGNIFICANT_DIGITS);

/**
 * A price as plain text for a message: its market's step plus two decimals, or 12 significant digits below the step or
 * without a market. No trailing zeros, no float noise (60321.6999999996), and a cheap coin keeps its digits.
 */
export const formatPriceAtStep = (price: number, market?: SteppedMarket): string =>
  atStep(price, market?.precision?.price);

/** The same for an amount in coins. Some venues publish the step in contracts, some in coins: the finer one is used. */
export const formatAmountAtStep = (amount: number, market?: SteppedMarket): string =>
  atStep(amount, (market?.precision?.amount ?? 0) * Math.min(market?.contractSize || 1, 1));

/** Thousands separators for text either of the above wrote: "50124.5" -> "50,124.5". */
export const groupThousands = (text: string): string => {
  const [whole, decimals] = text.split('.');
  const grouped = whole.replace(/\B(?=(\d{3})+$)/g, ',');
  return decimals === undefined ? grouped : `${grouped}.${decimals}`;
};
