import type { Market } from '@tealstreet/safe-cex/src/types';

/**
 * The market is a call or a put. The Rust market frame stamps an option's
 * derivative terms on `option` (full terms) and `info.instrumentKind` (always);
 * never guess from symbol text.
 */
export function isOptionMarket(market: Market | undefined): boolean {
  if (!market) return false;
  const kind = (market.info as { instrumentKind?: unknown } | undefined)?.instrumentKind;
  return market.option !== undefined || kind === 'CALL' || kind === 'PUT';
}

/** TEAL-426 (Sam, 2026-12-09): the same words as the Rust `option_refusal`. */
export function optionRefusal(algo: string, symbol: string): string {
  return `${algo} isn’t available for options: ${symbol} is an option market. Place a limit order instead.`;
}
