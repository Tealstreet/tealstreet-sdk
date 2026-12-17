/**
 * Mirrors native position_output: public inverse PnL is quote-valued; extra.unrealizedPnlNative stays in coin.
 * Value at mark, else the row's sizing price, else the native frame's zero display default (AGT-391, TEAL-146).
 */
export const inverseUnrealizedPnlInQuote = (
  coin: number,
  notional: number | null | undefined,
  contracts: number,
  mark?: number,
): number => {
  const value =
    typeof mark === 'number' && Number.isFinite(mark) && mark > 0
      ? coin * mark
      : typeof notional === 'number' && Number.isFinite(notional) && Number.isFinite(contracts) && contracts !== 0
        ? (coin * Math.abs(notional)) / Math.abs(contracts)
        : NaN;
  return Number.isFinite(value) ? value : 0;
};
