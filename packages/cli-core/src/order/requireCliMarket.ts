import type { Market } from '@tealstreet/safe-cex/src/types';
import { marketsNotLoadedMessage } from '@tealstreet/script-api-core/src/order/marketsNotLoaded';
import { ScriptValidationError } from '@tealstreet/script-api-core/src/order/ScriptValidationError';

import type { ExchangeLike } from '../types';

/** Why the symbol has no market here: the list has not loaded, or it does not hold the symbol. */
export const missingMarketMessage = (exchange: ExchangeLike, symbol: string): string =>
  marketsNotLoadedMessage(symbol, exchange.store?.markets ?? []) ?? `Market not found for ${symbol}`;

/** The symbol's market, or a refusal with the real cause: no order is sized, checked or sent without one. */
export const requireCliMarket = (exchange: ExchangeLike, symbol: string): Market => {
  const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
  if (!market) throw new ScriptValidationError(missingMarketMessage(exchange, symbol));
  return market;
};
