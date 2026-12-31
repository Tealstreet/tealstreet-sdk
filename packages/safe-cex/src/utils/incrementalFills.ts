/** `relativeError` is how far `value / qty` may be off, for `derivedPrice`; set whenever `value` is. */
export type IncrementalFill = { qty: number; value?: number; relativeError?: number };

/**
 * Drops binary float noise from arithmetic on venue numbers (a cumulative
 * difference, value / qty): 83578.79999999999 -> 83578.8. Fifteen significant
 * digits is all a double holds exactly (DBL_DIG); the noise sits past it.
 */
export const cleanFloat = (n: number): number => (Number.isFinite(n) ? Number(n.toPrecision(15)) : n);

/**
 * A price known only as a quotient of two differences, without the binary noise of getting there (60321.6999999996).
 * Subtracting two large totals keeps all of their error, so the digits worth keeping follow `relativeError`, not a fixed
 * count. A real average moves by at most ten times what the arithmetic already lost. Same rule as `derived_price` in
 * `sdk-rs/engine/src/execution.rs`. Never pass a price the venue reported.
 */
export const derivedPrice = (numerator: number, denominator: number, relativeError = 0): number => {
  const price = numerator / denominator;
  const decimals = Math.floor(-Math.log10(2 * price * relativeError));
  if (!(price > 0) || !Number.isFinite(decimals)) return price;
  return Number(price.toFixed(Math.min(Math.max(decimals, 0), 100))) || price;
};

/** Up to three half-ulp errors in each total (both endpoints added up), over the difference they leave. */
export const quotientError = (value: number, valueTotals: number, qty: number, qtyTotals: number): number =>
  1.5 * Number.EPSILON * (valueTotals / value + qtyTotals / qty + 1);

const decimalsOf = (n: number): number | undefined => {
  const text = String(n);
  if (text.includes('e')) return undefined;
  return (text.split('.')[1] ?? '').length;
};

/**
 * `a - b` for two venue decimals. A small fill off a large running total keeps
 * noise past fifteen digits (100000.1 - 100000 = 0.100000000005821), so round
 * to the inputs' own decimal places, which is exact for numbers parsed from
 * the venue's strings.
 */
const subtractDecimals = (a: number, b: number): number => {
  const da = decimalsOf(a);
  const db = decimalsOf(b);
  if (da === undefined || db === undefined) return cleanFloat(a - b);
  return Number((a - b).toFixed(Math.min(Math.max(da, db), 20)));
};

/**
 * Turns a venue's CUMULATIVE per-order fill (filled so far, and optionally the
 * traded value so far) into what THIS frame executed. A replayed or older frame
 * yields nothing. `value` is set only when both ends of this execution's traded
 * value are known; without it, price the fill at the order's average. Starts
 * empty, so after a restart the first frame of an order that was already partly
 * filled reports everything filled so far, once.
 */
export const createIncrementalFills = (maxOrders = 500) => {
  const seen = new Map<string, { qty: number; value?: number }>();

  return (orderId: string, cumulativeQty: number, cumulativeValue?: number): IncrementalFill => {
    const previous = seen.get(orderId) ?? { qty: 0, value: 0 };
    const qty = subtractDecimals(cumulativeQty, previous.qty);
    // Nothing fills for free: a zero value is a missing one, and leaves the next report without a start to subtract.
    const total = cumulativeValue !== undefined && cumulativeValue > 0 ? cumulativeValue : undefined;
    // A report that fills nothing can still state the value an earlier one left out.
    if (qty === 0 && previous.value === undefined && total !== undefined) previous.value = total;
    if (!(qty > 0)) return { qty: 0 };

    seen.delete(orderId);
    seen.set(orderId, { qty: cumulativeQty, value: total });
    for (const id of seen.keys()) {
      if (seen.size <= maxOrders) break;
      seen.delete(id);
    }
    if (total === undefined || previous.value === undefined) return { qty };
    const value = subtractDecimals(total, previous.value);
    if (!(value > 0)) return { qty };
    const relativeError = quotientError(value, previous.value + total, qty, previous.qty + cumulativeQty);
    return { qty, value, relativeError };
  };
};
