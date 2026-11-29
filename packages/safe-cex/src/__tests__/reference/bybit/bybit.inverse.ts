import type { Position } from '../../../types';

/**
 * `BTCUSD`, `ETHUSDZ26`. Checked on 2026-10-15 against instruments-info: all 26 inverse symbols match and none of
 * the 906 linear ones do. Read from the symbol so a position or order routes as inverse before its market loads.
 */
export const isBybitInverseSymbol = (symbol: string): boolean => /^[A-Z0-9]+USD([FGHJKMNQUVXZ]\d{2})?$/.test(symbol);

/**
 * An inverse position's settle-coin PnL is `extra.unrealizedPnlNative`, as on `bybitinverse`. The unified balance is
 * in USD, so the coin amount is valued at the price `mapPosition` sized the position at: USD `notional` over coin
 * `contracts`. Unlike the published `unrealizedPnl`, an unknown valuation stays unknown here, as in the native balance.
 */
export const positionUpnlInQuote = (position: Position): number => {
  const upnl = position.unrealizedPnl || 0;
  if (!isBybitInverseSymbol(position.symbol) || !position.contracts) return upnl;
  const notional = position.notional;
  if (typeof notional !== 'number' || !Number.isFinite(notional)) return NaN;
  return ((position.extra?.unrealizedPnlNative ?? NaN) * notional) / position.contracts;
};
