/**
 * Open interest with each contract counted once, like the Rust adapter (TEAL-1595).
 * Bybit's `openInterest` adds longs and shorts; `singleOpenInterest` is one side.
 */
export const oneSidedOpenInterest = (ticker: { openInterest?: string; singleOpenInterest?: string }): number =>
  ticker.singleOpenInterest ? parseFloat(ticker.singleOpenInterest) : parseFloat(ticker.openInterest ?? '') / 2;
