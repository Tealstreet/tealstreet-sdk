/**
 * AGT-391: a published `unrealizedPnl` is quote-valued on every market; inverse venues report it in the settle
 * coin, which stays in `extra.unrealizedPnlNative`. Mirrors native `position_output::unrealized_pnl`: valued at the
 * row's sizing price (USD `notional` over coin `contracts`), else the mark, else 0 as the native frame publishes.
 */
export const inverseUnrealizedPnlInQuote = (
  coin: number,
  notional: number | null | undefined,
  contracts: number,
  mark?: number,
): number => {
  const value =
    typeof notional === 'number' && Number.isFinite(notional) && contracts !== 0
      ? (coin * Math.abs(notional)) / Math.abs(contracts)
      : coin * (mark && mark > 0 ? mark : NaN);
  return Number.isFinite(value) ? value : 0;
};
