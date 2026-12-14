import type { ExchangeName, Market } from '@tealstreet/safe-cex/src/types';
import { resolveMarket } from '@tealstreet/safe-cex/src/utils/symbolResolver';

import type { ExchangeLike } from '../types';

/** A bare base means its USDT pair, as the CLI has always read `btc`. */
const DEFAULT_QUOTE = 'USDT';

/**
 * The market a typed symbol names on this exchange, through safe-cex `resolveMarket` (TEAL-582):
 * its symbol or venue id, a TradingView `EXCHANGE:TICKER.P` (a webhook's `{{ticker}}`), another
 * venue's spelling, base + quote, or a bare base on USDT. Never a typed prefix: the old local
 * matcher took `SFPUSDT` for `SUSDT`. `undefined` when nothing matches.
 *
 * `among` narrows the markets considered, so `pos eth` can read only the markets held.
 */
export function resolveMarketSymbol(
  exchange: Pick<ExchangeLike, 'name' | 'store'>,
  input: string,
  among: (market: Market) => boolean = () => true,
): string | undefined {
  const markets = (exchange.store?.markets ?? []).filter(among);
  const volume = new Map((exchange.store?.tickers ?? []).map((ticker) => [ticker.symbol, ticker.quoteVolume]));
  // safe-cex breaks ties between duplicate listings by 24h quote volume.
  const facts = markets.map((market) => ({ ...market, volume24h: volume.get(market.symbol) }));
  const hit = resolveMarket(input, exchange.name as ExchangeName, facts, DEFAULT_QUOTE);
  return hit ? markets[hit.index].symbol : undefined;
}

/**
 * For commands that run before the exchange has markets (`symbol`, `whitelist`, `fatfinger`): the
 * resolved market once markets are listed, `undefined` when they are and none matches, and the
 * typed text uppercased while there is nothing to resolve against.
 */
export function resolveSymbolIfListed(
  exchange: Pick<ExchangeLike, 'name' | 'store'> | null | undefined,
  input: string,
): string | undefined {
  if (!exchange?.store?.markets?.length) return input.trim().toUpperCase();
  return resolveMarketSymbol(exchange, input);
}
