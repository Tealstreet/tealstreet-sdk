import type { ExchangeName } from '@tealstreet/safe-cex/src/types';
import {
  baseQuote,
  isResolveRefusal,
  type MarketFacts,
  resolveMarket,
  tradingViewSymbol,
  tradingViewVenue,
} from '@tealstreet/safe-cex/src/utils/symbolResolver';

/** A bare base means its USDT pair, as the CLI has always read `btc`. */
export const DEFAULT_QUOTE = 'USDT';

/** The one market typed text names, or why it names none and what the account lists instead. */
export type TypedMarket<M> = { market: M } | { refusal: string };

type Product = 'spot' | 'perp' | 'linear' | 'inverse';

interface MarketFilter {
  fits: (market: MarketFacts) => boolean;
  refusal: string;
}

const same = (a: string, b: string) => a.toUpperCase() === b.toUpperCase();
const lettersOf = (symbol: string) => symbol.toUpperCase().replace(/[^A-Z0-9]/g, '');

const isSpot = (exchange: ExchangeName, market: MarketFacts) => {
  const venue = tradingViewVenue(exchange);
  return market.isSpot ?? (typeof venue === 'string' ? exchange.endsWith('spot') : venue.spot);
};
const isInverse = (exchange: ExchangeName, market: MarketFacts) => {
  const venue = tradingViewVenue(exchange);
  return market.isInverse ?? (typeof venue !== 'string' && venue.inverse === true);
};
const fitsProduct = (exchange: ExchangeName, market: MarketFacts, product: Product) => {
  const spot = isSpot(exchange, market);
  if (product === 'spot' || spot) return product === 'spot' && spot;
  // A dated contract is no perp.
  if (product === 'perp') return market.isExpiring !== true;
  return isInverse(exchange, market) === (product === 'inverse');
};

/** `BYBIT` for bybit, bybitspot, bybitdemo and the venues that trade Bybit's own markets. */
const namesVenue = (prefix: string, exchange: ExchangeName) => {
  const venue = tradingViewVenue(exchange);
  const family = exchange.replace(/(spot|inverse|usdc|pm|eu|demo|-robinhood)+$/, '');
  return (typeof venue !== 'string' && same(prefix, venue.venue)) || same(prefix, exchange) || same(prefix, family);
};

/** The product a spelling names by itself, without its prefix or TradingView suffix. */
const spelledProduct = (ticker: string): Product | null => {
  if (/^PI_/i.test(ticker)) return 'inverse';
  if (/^PF_/i.test(ticker) || /_UM(-SWAP|_XPERP.*)?$/i.test(ticker)) return 'linear';
  // Perp tags, Bitrue's `E-` and KuCoin's futures `M` (`XBTUSDTM`).
  return /.PERP(ETUAL)?(-INTX)?$|[-_/ ]SWAP$|^E-|.USD[TC]?M$/i.test(ticker) ? 'perp' : null;
};

const PRODUCT_PHRASES: Record<Product, string> = {
  spot: 'a spot market',
  perp: 'a perp',
  linear: 'a perp',
  inverse: 'an inverse perp',
};

/** The venue, builder DEX and product a spelling names, as a filter; null when it names only a base and quote. */
const typedFilter = (text: string, exchange: ExchangeName, markets: readonly MarketFacts[]): MarketFilter | null => {
  // `BTC/USDT:USDT`: a ccxt perp names its settle coin.
  const settle = /^(?:[^:]+:)?([^:/]+)\/[^:/]+:([A-Za-z0-9]+)$/.exec(text);
  const typed = settle ? text.slice(0, text.lastIndexOf(':')) : text;
  const prefix = /^([A-Za-z0-9]+):(?=.)/.exec(typed)?.[1] ?? null;
  const isVenue = prefix !== null && namesVenue(prefix, exchange);
  const isOtherVenue = prefix !== null && typeof tradingViewVenue(prefix.toLowerCase() as ExchangeName) !== 'string';
  if (prefix !== null && !isVenue && (isOtherVenue || !markets.some((m) => m.symbol.includes('|')))) {
    return { fits: () => false, refusal: `${text} names ${prefix.toUpperCase()}, but this is a ${exchange} account` };
  }

  // Hyperliquid's builder DEXes: `flx:nvda`, `FLX|NVDA-PERP`, TradingView's `HIP3XYZ:NVDAUSDC.P`.
  const rest = isVenue ? typed.slice(prefix.length + 1) : typed;
  const scope = /^([A-Za-z0-9]+)[:|](?=.)/.exec(rest)?.[1] ?? null;
  const dex = scope?.toUpperCase().replace(/^HIP3(?=.)/, '') ?? null;
  const body = scope === null ? rest : rest.slice(scope.length + 1);
  const suffix = /\.P[MI]?$/i.exec(body)?.[0].toUpperCase() ?? null;
  const ticker = suffix ? body.slice(0, -suffix.length) : body;

  let product: Product | null = null;
  if (settle) product = same(baseQuote(settle[1]).base, baseQuote(settle[2]).base) ? 'inverse' : 'linear';
  else if (suffix) product = suffix === '.PI' ? 'inverse' : suffix === '.PM' ? 'linear' : 'perp';
  // A coin may itself end in PERP.
  else if (!markets.some((m) => same(m.base, ticker))) product = spelledProduct(ticker);
  const venue = tradingViewVenue(exchange);
  const isChartVenue = isVenue && typeof venue !== 'string' && same(prefix, venue.venue);
  const isPair = baseQuote(ticker).quote !== null || markets.some((m) => same(m.base + m.quote, ticker));
  // TradingView marks every perp, so `BYBIT:BTCUSDT` is the spot pair.
  if (!product && isChartVenue && dex === null && isPair) product = 'spot';
  if (!product && prefix === null && dex === null) return null;

  return {
    fits: (market) => {
      if (dex !== null && !market.symbol.toUpperCase().startsWith(`${dex}|`)) return false;
      if (dex === null && isVenue && market.symbol.includes('|')) return false;
      if (product && !fitsProduct(exchange, market, product)) return false;
      if (settle && product === 'linear' && !same(market.quote, settle[2])) return false;
      if (!isChartVenue || !suffix || dex !== null) return true;
      // `KRAKEN:BTCUSD.P` is no Kraken chart; its perp is `KRAKEN:BTCUSD.PM`.
      const chart = tradingViewSymbol(exchange, market);
      const isOwnName = same(market.symbol, ticker) || same(market.id, ticker);
      return !chart || isOwnName || same(chart.slice(chart.lastIndexOf('.')), suffix);
    },
    refusal:
      dex !== null
        ? `${dex} lists no ${ticker} on ${exchange}`
        : `${text} names ${product ? PRODUCT_PHRASES[product] : ticker}, which ${exchange} does not list`,
  };
};

/** Listed symbols only, never typed text, so it is bounded by the venues' own catalogues. */
const listedBases = new Map<string, string>();
const listedBase = (symbol: string, exchange: ExchangeName) => {
  const key = `${exchange} ${symbol}`;
  let base = listedBases.get(key);
  if (base === undefined) listedBases.set(key, (base = baseQuote(symbol, exchange).base));
  return base;
};

const preferUnscoped = <M extends MarketFacts>(markets: readonly M[]) => {
  const unscoped = markets.filter((m) => !m.symbol.includes('|'));
  return unscoped.length ? unscoped : markets;
};

/** The one market the text names, or none and every listing of that asset it could mean. */
const readListed = <M extends MarketFacts>(text: string, exchange: ExchangeName, markets: readonly M[]) => {
  const first = resolveMarket(text, exchange, markets, DEFAULT_QUOTE);
  if (isResolveRefusal(first)) return undefined;
  const market = markets[first.index];
  if (first.step === 'exact') return { market, choices: [market] };

  const base = listedBase(market.symbol, exchange);
  const choices = [market];
  let rest = markets.filter((m) => m !== market && listedBase(m.symbol, exchange) === base);
  while (rest.length) {
    const next = resolveMarket(text, exchange, rest, DEFAULT_QUOTE);
    if (isResolveRefusal(next)) break;
    choices.push(rest[next.index]);
    rest = rest.filter((_, i) => i !== next.index);
  }
  const prefix = /^([A-Za-z0-9]+):/.exec(text)?.[1];
  const chartVenue = tradingViewSymbol(exchange, market)?.split(':')[0];
  if (first.step === 'tradingView' && prefix && chartVenue && same(chartVenue, prefix)) return { market, choices };

  const typed = baseQuote(
    text
      .replace(/^[A-Za-z0-9]+:(?=.)/, '')
      .replace(/\.P[MI]?$/i, '')
      .replace(/^(.*\/.*):[A-Za-z0-9]+$/, '$1'),
  );
  const canonical = typed.base + (typed.quote ?? '');
  // `TUSD` is a whole base when the market is TrueUSD, not `T` in `USD`.
  const isBare = typed.quote === null || base === canonical;
  const quote = market.quote.toUpperCase();
  // Lighter's `EURUSD` settles in USDC, but `EUR/USD` still spells that symbol out.
  const isSpelledOut = lettersOf(market.symbol) === canonical;
  const isOtherQuote = first.step === 'baseQuote' && !isBare && !isSpelledOut && quote !== typed.quote;
  const needsQuote = isBare && quote !== DEFAULT_QUOTE && choices.some((m) => m.quote.toUpperCase() !== quote);
  // `BTC-PERP` beside a listed `BTCPERP` (Bybit's USDC perp) is not BTCUSDT.
  const isSpelledLikeAnother = choices.some((m) => m !== market && lettersOf(m.symbol) === lettersOf(text));
  if (isOtherQuote || needsQuote || isSpelledLikeAnother) return { market: undefined, choices };
  // Hyperliquid's `BTC-PERP` is the plain reading of `btc`; a builder DEX's `HYNA|BTC-PERP` has to be named.
  const peers = preferUnscoped(
    choices.filter(
      (m) => m.active && same(m.quote, quote) && !!m.isSpot === !!market.isSpot && !!m.isInverse === !!market.isInverse,
    ),
  );
  return { market: peers.length > 1 ? undefined : (peers[0] ?? market), choices };
};

/**
 * safe-cex `resolveMarket` without its guesses, by the command bar's rule (NX `command-core`
 * `args/typedMarket.ts`, TEAL-581): an order never goes to a venue, product or quote the user did
 * not type. `undefined` when no listing matches at all.
 */
export function readTypedMarket<M extends MarketFacts>(
  input: string,
  exchange: ExchangeName,
  markets: readonly M[],
): TypedMarket<M> | undefined {
  const text = input.trim();
  const isListed = markets.some((m) => same(m.symbol, text) || same(m.id, text));
  const filter = isListed ? null : typedFilter(text, exchange, markets);
  const reading = readListed(text, exchange, filter ? markets.filter(filter.fits) : markets);
  if (reading?.market) return { market: reading.market };
  const choices = (reading ?? readListed(text, exchange, markets))?.choices;
  if (!choices) return undefined;
  const listed = [...new Set(choices.map((m) => m.symbol))].slice(0, 4);
  const action = listed.length === 1 ? `type ${listed[0]} for that market` : 'type one of these';
  if (filter && !reading) return { refusal: `${filter.refusal}. It lists ${listed.join(', ')}: ${action}.` };
  return {
    refusal:
      listed.length === 1
        ? `${exchange} does not list ${text}: ${action}.`
        : `${text} on ${exchange} could be ${listed.join(', ')}: ${action}.`,
  };
}
