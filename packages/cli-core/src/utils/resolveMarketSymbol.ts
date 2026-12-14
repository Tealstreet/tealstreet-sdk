import type { ExchangeName, Market } from '@tealstreet/safe-cex/src/types';
import { baseQuote, resolveMarket } from '@tealstreet/safe-cex/src/utils/symbolResolver';

import type { ExchangeLike } from '../types';

/** A bare base means its USDT pair, as the CLI has always read `btc`. */
const DEFAULT_QUOTE = 'USDT';

/** `btc`, `kpepe`: letters and digits naming no quote and no perp tag (`BTCPERP`, `BTC-SWAP` name one). */
const isBareBase = (input: string) => {
  const typed = input.trim();
  return /^[A-Za-z0-9]+$/.test(typed) && !/(PERP|SWAP)$/i.test(typed) && baseQuote(typed).quote === null;
};

const resolve = (exchange: Pick<ExchangeLike, 'name' | 'store'>, input: string) => {
  const markets = exchange.store?.markets ?? [];
  const volume = new Map((exchange.store?.tickers ?? []).map((ticker) => [ticker.symbol, ticker.quoteVolume]));
  // safe-cex breaks ties between duplicate listings by 24h quote volume.
  const facts = markets.map((market) => ({ ...market, volume24h: volume.get(market.symbol) }));
  const name = exchange.name as ExchangeName;
  return { markets, facts, name, hit: resolveMarket(input, name, facts, DEFAULT_QUOTE) };
};

/**
 * The market a typed symbol names on this exchange, through safe-cex `resolveMarket` (TEAL-582):
 * its symbol or venue id, a TradingView `EXCHANGE:TICKER.P` (a webhook's `{{ticker}}`), another
 * venue's spelling, base + quote, or a bare base on USDT. Never a typed prefix: the old local
 * matcher took `SFPUSDT` for `SUSDT`. `undefined` when nothing matches.
 *
 * `preferred` (the markets held, for `pos btc`, which only displays) decides only for a bare base and
 * only between listings of the same asset. Conditions never pass it: a chain's order and its
 * condition must name one market. A written quote, perp
 * tag, TradingView ticker, symbol or id is never traded for a held market on another quote or
 * expiry (`BTCUSDT` is not a held `BTCPERP`, `BTC-PERP` is not a held quarterly).
 */
export function resolveMarketSymbol(
  exchange: Pick<ExchangeLike, 'name' | 'store'>,
  input: string,
  preferred?: (market: Market) => boolean,
): string | undefined {
  const { markets, facts, name, hit } = resolve(exchange, input);
  if (hit && preferred && hit.step === 'baseQuote' && isBareBase(input)) {
    const held = facts.filter((_, i) => preferred(markets[i]));
    const heldHit = resolveMarket(input, name, held, DEFAULT_QUOTE);
    // Only another listing of the same asset: the `k` (1000) fallback can reach a different one.
    if (heldHit && held[heldHit.index].base === markets[hit.index].base) return held[heldHit.index].symbol;
  }
  return hit ? markets[hit.index].symbol : undefined;
}

/**
 * For `symbol`, which runs before the exchange has markets: the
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

/**
 * For `whitelist` / `fatfinger`, whose lists every account reads: the focused account's market only
 * when it names that market itself (its symbol or id, its own TradingView ticker, or a bare base),
 * otherwise the text as typed, uppercased. Another venue's spelling or a stablecoin stand-in names a
 * market on some other account: `BTCUSDT` typed on a Hyperliquid focus must not cap `BTC-PERP`.
 */
export function resolveSharedListSymbol(
  exchange: Pick<ExchangeLike, 'name' | 'store'> | null | undefined,
  input: string,
): string {
  const typed = input.trim().toUpperCase();
  if (!exchange?.store?.markets?.length) return typed;
  const { markets, hit } = resolve(exchange, input);
  if (!hit) return typed;
  const named = hit.step === 'exact' || hit.step === 'tradingView' || (hit.step === 'baseQuote' && isBareBase(input));
  return named ? markets[hit.index].symbol.toUpperCase() : typed;
}
