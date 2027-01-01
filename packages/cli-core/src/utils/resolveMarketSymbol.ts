import type { ExchangeName, Market } from '@tealstreet/safe-cex/src/types';
import {
  baseQuote,
  isResolveRefusal,
  resolveMarket,
  tradingViewVenue,
} from '@tealstreet/safe-cex/src/utils/symbolResolver';

import type { ExchangeLike } from '../types';
import { DEFAULT_QUOTE, readTypedMarket } from './typedMarket';

/**
 * `btc`, `kpepe`: letters and digits naming no quote and no perp tag (`BTCPERP`, `BTC-SWAP` name one),
 * or the resolved market's whole base even where it ends in a quote (`TUSD`, `PYUSD`).
 */
const isBareBase = (input: string, base: string) => {
  const typed = input.trim();
  if (typed.toUpperCase() === base.toUpperCase()) return true;
  return /^[A-Za-z0-9]+$/.test(typed) && !/(PERP|SWAP)$/i.test(typed) && baseQuote(typed).quote === null;
};

const resolve = (exchange: Pick<ExchangeLike, 'name' | 'store'>, input: string) => {
  const markets = exchange.store?.markets ?? [];
  const volume = new Map((exchange.store?.tickers ?? []).map((ticker) => [ticker.symbol, ticker.quoteVolume]));
  // safe-cex breaks ties between duplicate listings by 24h quote volume.
  const facts = markets.map((market) => ({ ...market, volume24h: volume.get(market.symbol) }));
  const name = exchange.name as ExchangeName;
  const outcome = resolveMarket(input, name, facts, DEFAULT_QUOTE);
  return { markets, facts, name, hit: isResolveRefusal(outcome) ? null : outcome };
};

const readMarket = (exchange: Pick<ExchangeLike, 'name' | 'store'>, input: string) =>
  readTypedMarket(input, exchange.name as ExchangeName, exchange.store?.markets ?? []);

/**
 * The market a typed symbol names on this exchange (TEAL-582): its symbol or venue id, this venue's
 * TradingView ticker, another spelling of the same base and quote, or a bare base on USDT.
 * `undefined` when nothing matches, and when the text names another venue, product or quote or fits
 * several markets; `marketRefusal` then says why.
 *
 * `preferred` (the markets held, for `pos btc`, which only displays) decides only for a bare base and
 * only between listings of the same asset. Conditions never pass it: a chain's order and its
 * condition must name one market.
 */
export function resolveMarketSymbol(
  exchange: Pick<ExchangeLike, 'name' | 'store'>,
  input: string,
  preferred?: (market: Market) => boolean,
): string | undefined {
  if (preferred) {
    const { markets, facts, name, hit } = resolve(exchange, input);
    if (hit?.step === 'baseQuote' && isBareBase(input, markets[hit.index].base)) {
      const held = facts.filter((_, i) => preferred(markets[i]));
      const heldHit = resolveMarket(input, name, held, DEFAULT_QUOTE);
      // Only another listing of the same asset: the `k` (1000) fallback can reach a different one.
      if (!isResolveRefusal(heldHit) && held[heldHit.index].base === markets[hit.index].base) {
        return held[heldHit.index].symbol;
      }
    }
  }
  const reading = readMarket(exchange, input);
  return reading && 'market' in reading ? reading.market.symbol : undefined;
}

/** Why typed text that reads like a listed market names none here, with the choices. */
export function marketRefusal(
  exchange: Pick<ExchangeLike, 'name' | 'store'> | null | undefined,
  input: string,
): string | undefined {
  if (!exchange?.store?.markets?.length) return undefined;
  const reading = readMarket(exchange, input);
  return reading && 'refusal' in reading ? reading.refusal : undefined;
}

/** The refusal `symbol` prints for typed text that names no market here. */
export const symbolRefusal = (exchange: Pick<ExchangeLike, 'name' | 'store'> | null | undefined, input: string) =>
  marketRefusal(exchange, input) ??
  `Unknown symbol "${input.trim().toUpperCase()}" on ${exchange?.name ?? 'this exchange'}.`;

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

/** A TradingView ticker whose `EXCHANGE:` prefix is this venue (the resolver reads it only as a hint). */
const namesThisVenue = (input: string, exchange: string) => {
  const colon = input.indexOf(':');
  if (colon <= 0) return false;
  const prefix = input.slice(0, colon).trim().toUpperCase();
  const venue = tradingViewVenue(exchange as ExchangeName);
  return prefix === exchange.toUpperCase() || (typeof venue !== 'string' && prefix === venue.venue);
};

/**
 * For `whitelist` / `fatfinger`, whose lists every account reads. The focused account's market is
 * stored only when the text names it on this account alone: its symbol or id, a bare base, or a
 * TradingView ticker prefixed with this venue. Text that reads as a market here only by translation
 * (another venue's spelling or ticker, a stand-in quote, `BTC/USDT:USDT`) gets `readsAs`, and the
 * command refuses it: stored as typed it would cap nothing here, stored as the market it might mean
 * another account's. Text no market here matches is kept as typed, for the account that lists it.
 */
export function resolveSharedListSymbol(
  exchange: Pick<ExchangeLike, 'name' | 'store'> | null | undefined,
  input: string,
): { symbol: string; readsAs?: string } {
  const typed = input.trim().toUpperCase();
  if (!exchange?.store?.markets?.length) return { symbol: typed };
  const { markets, hit } = resolve(exchange, input);
  if (!hit) return { symbol: typed };
  const market = markets[hit.index].symbol.toUpperCase();
  const named =
    resolveMarketSymbol(exchange, input) === markets[hit.index].symbol &&
    (hit.step === 'exact' ||
      (hit.step === 'baseQuote' && isBareBase(input, markets[hit.index].base)) ||
      (hit.step === 'tradingView' && namesThisVenue(input, exchange.name)));
  if (named) return { symbol: market };
  return market === typed ? { symbol: typed } : { symbol: typed, readsAs: market };
}

/** Why a shared-list entry was refused: the text reads as another market on this account. */
export const readsAsOtherMarket = (typed: string, exchange: string | undefined, readsAs: string, command: string) =>
  `${typed} reads as ${readsAs} on ${exchange}, so nothing was stored. To guard ${readsAs}, run: ${command}. ` +
  `To guard another account's ${typed}, focus that account first.`;
