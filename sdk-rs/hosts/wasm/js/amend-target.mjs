const ORDER_TYPES = new Set([
  'market', 'limit', 'conditional', 'stop_market', 'take_profit_market', 'trailing_stop_market',
]);
const MARKETS = new Set(['perp', 'builderPerp', 'spot']);

/** Copy only the closed facts of an amended order (`engine/src/error.rs` `AmendTarget`). */
export function amendTargetOf(value) {
  try {
    if (!value || typeof value !== 'object' || Array.isArray(value)) return undefined;
    const { orderType, reduceOnly, market } = value;
    if (!ORDER_TYPES.has(orderType) || typeof reduceOnly !== 'boolean' || !MARKETS.has(market)) return undefined;
    return { orderType, reduceOnly, market };
  } catch {
    return undefined;
  }
}
