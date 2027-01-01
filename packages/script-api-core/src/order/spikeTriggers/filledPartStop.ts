/**
 * Only tealstreet-next still reads this list. Use the engine's `attachedStopStartsWhenWhole` instead; the file goes once
 * that app does too (TEAL-1292).
 */
const STOP_STARTS_WHEN_WHOLE = new Set<string>(['hyperliquid']);

export const stopStartsOnlyWhenWhole = (exchangeName: string | undefined): boolean =>
  STOP_STARTS_WHEN_WHOLE.has(exchangeName ?? '');
