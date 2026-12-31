import type { ExchangeName } from '../types';

import { KNOWN_QUOTES, toBinance } from './symbolConverter';

// Parity copy of sdk-rs/symbols/src/resolver.rs (TEAL-569). Both run
// sdk-rs/symbols/tests/fixtures/symbol-resolution.json; change the three together.
// TS keeps a copy because these are synchronous hot-path helpers and several callers
// (mobile, position-alerts, command bar) load no wasm engine.

/**
 * Quotes a trader means interchangeably when the exact one is not listed. Crypto quotes (`ETHBTC`)
 * are only known from a market's own `quote`, never guessed from a symbol: `WBTC` is not `W`/`BTC`.
 */
const USD_QUOTES = ['USDT', 'USDC', 'USDG', 'USD1', 'FDUSD', 'USDY', 'USDD', 'USD'];

/** ASCII-only, like Rust's `to_ascii_uppercase`: `ß` must not become `SS`. */
const upper = (s: string) => s.replace(/[a-z]+/g, (c) => c.toUpperCase());

export interface BaseQuote {
  base: string;
  /** `null` when the symbol names no recognizable quote (`BTC`, `BTC-PERP`). */
  quote: string | null;
}

function aliasBase(base: string): string {
  // Hyperliquid's lowercase `k` means 1000 (`kPEPE`); a capital K is a ticker (`KAVA`).
  if (/^k[A-Z0-9]/.test(base)) return `1000${upper(base.slice(1))}`;
  const upperBase = upper(base);
  // Kraken spot's DOGE (`XDG/USD`).
  if (upperBase === 'XDG') return 'DOGE';
  return upperBase.startsWith('XBT') ? `BTC${upperBase.slice(3)}` : upperBase;
}

const joinParts = (s: string) => s.replace(/[-_/ ]/g, '');

/**
 * Trims Unicode White_Space plus the BOM, the same set as Rust `trim_input`: JS `trim` keeps U+0085
 * and Rust's `trim` keeps U+FEFF, so neither alone gives parity.
 */
const TRIMMED = /[\s\u0085]/;
function trimInput(s: string): string {
  // A scan from each end: an anchored regex is quadratic on long inner whitespace runs.
  let start = 0;
  let end = s.length;
  while (start < end && TRIMMED.test(s[start])) start++;
  while (end > start && TRIMMED.test(s[end - 1])) end--;
  return s.slice(start, end);
}

/**
 * OKX USD-margined listings (`HYPEUSD_UM`, `HYPE-USD_UM-SWAP`, `AAPLUSD_UM_XPERP310613`) without
 * that tag, or `null` when the symbol has none.
 */
function withoutOkxUsdMarginTag(upperSymbol: string): number | null {
  const at = upperSymbol.indexOf('_UM');
  if (at < 0) return null;
  let tail = upperSymbol.slice(at + 3);
  if (tail.startsWith('_XPERP') && /^-*\d*$/.test(tail.slice(6))) tail = '';
  return tail === '' || tail === '-SWAP' ? at : null;
}

/** Venue spelling noise no market symbol keeps: vendor scope, Kraken/Bitrue prefixes, perp tags, separators. */
function stripDecorations(symbol: string): string {
  let s = trimInput(symbol);
  const pipe = s.indexOf('|');
  if (pipe >= 0) s = s.slice(pipe + 1);
  for (const prefix of ['PF_', 'PI_', 'pf_', 'pi_', 'E-']) {
    if (s.startsWith(prefix)) {
      s = s.slice(prefix.length);
      break;
    }
  }
  const upperS = upper(s);
  const okxTag = withoutOkxUsdMarginTag(upperS);
  if (okxTag !== null) return joinParts(s.slice(0, okxTag));
  for (const [suffix, impliedQuote] of [
    ['-PERP-INTX', 'USDC'],
    ['-SWAP', ''],
    ['_PERP', ''],
    ['-PERP', ''],
    ['PERP', ''],
  ] as const) {
    if (upperS.length > suffix.length && upperS.endsWith(suffix)) {
      return joinParts(s.slice(0, s.length - suffix.length)) + impliedQuote;
    }
  }
  return joinParts(s);
}

function splitQuote(joined: string): BaseQuote {
  const upperJoined = upper(joined);
  for (const quote of KNOWN_QUOTES) {
    if (upperJoined.length > quote.length && upperJoined.endsWith(quote)) {
      return { base: aliasBase(joined.slice(0, joined.length - quote.length)), quote };
    }
  }
  return { base: aliasBase(joined), quote: null };
}

const APPENDS_QUOTE = new Set<string>(['hyperliquid', 'lighter', 'lighter-robinhood']);

/**
 * Base and quote of a written symbol. With `exchange`, the symbol is first read in that venue's
 * spelling (`PF_XBTUSD` on Kraken → BTC/USD). Multipliers stay in the base (`1000PEPE`).
 */
export function baseQuote(symbol: string, exchange?: ExchangeName): BaseQuote {
  const trimmed = trimInput(symbol);
  if (exchange) {
    // Base-only venues (Hyperliquid, Lighter) append their quote; keep a written one.
    if (splitQuote(stripDecorations(trimmed)).quote === null || !APPENDS_QUOTE.has(exchange)) {
      return splitQuote(stripDecorations(toBinance(trimmed, exchange)));
    }
  }
  return splitQuote(stripDecorations(trimmed));
}

/** A venue symbol's canonical (Binance) spelling, uppercased with aliases folded. */
function canonicalOf(symbol: string, exchange: ExchangeName): string {
  const bq = splitQuote(stripDecorations(toBinance(trimInput(symbol), exchange)));
  return bq.base + (bq.quote ?? '');
}

/**
 * `kPEPE` in a market's own `base` means 1000PEPE even where its symbol is uppercased (`KPEPE-PERP`).
 * Other venue `base` values are not trusted over the symbol: Bitunix lists `1000PEPEUSDT` with base
 * `PEPE`, a 1000x price unit.
 */
function thousandBase(market: MarketFacts): string | null {
  if (!market.base.startsWith('k')) return null;
  const base = aliasBase(market.base);
  return base.startsWith('1000') ? base : null;
}

function marketBases(market: MarketFacts, exchange: ExchangeName): string[] {
  const split = baseQuote(market.symbol, exchange);
  // A quote no symbol names (`ETHBTC`, `AAVE/GBP`): the market's own quote marks the split.
  const quote = aliasBase(market.quote);
  const canonical = canonicalOf(market.symbol, exchange);
  const own =
    quote && canonical.length > quote.length && canonical.endsWith(quote)
      ? canonical.slice(0, canonical.length - quote.length)
      : null;
  const bases: string[] = [];
  // The same spelling cut before a different known quote misreads the base: Kraken's
  // `UFD/USD` is not `U` + `FDUSD`. Lighter's `SAMSUNGUSD` (quote USDC) keeps `SAMSUNG`.
  const misread =
    own !== null && split.quote !== null && split.quote !== quote && split.base + split.quote === canonical;
  if (!misread) bases.push(split.base);
  if (own !== null && !bases.includes(own)) bases.push(own);
  const thousand = thousandBase(market);
  return thousand ? [...bases, thousand] : bases;
}

function marketCanonicals(market: MarketFacts, exchange: ExchangeName): string[] {
  const thousand = thousandBase(market);
  const spellings = [canonicalOf(market.symbol, exchange), ...(thousand ? [thousand + upper(market.quote)] : [])];
  // A quote kept in its venue code (Kraken `ETH/XBT`) also reads in that code: `ETHXBT`.
  const venueQuote = upper(market.quote);
  if (aliasBase(market.quote) !== venueQuote) {
    spellings.push(upper(stripDecorations(market.symbol)));
    spellings.push(...marketBases(market, exchange).map((b) => b + venueQuote));
  }
  return spellings;
}

function canonicalGeneric(ticker: string): string {
  const bq = splitQuote(stripDecorations(ticker));
  return bq.base + (bq.quote ?? '');
}

// ---------------------------------------------------------------------------
// TradingView venue table (ported from NX hostedMarketProduct.ts)
// ---------------------------------------------------------------------------

export type TradingViewUnmapped = 'unverified-feed' | 'unverified-product';

export interface TradingViewVenue {
  /** The `EXCHANGE` in `EXCHANGE:TICKER`. */
  venue: string;
  spot: boolean;
  /** `false`: linear only; `true`: inverse only; `null`: per market. */
  inverse: boolean | null;
  perpetualOnly: boolean;
  /** Linear perp quotes TradingView lists; `null` means USDT and USDC. */
  linearQuotes: readonly string[] | null;
}

const tv = (venue: string, extra: Partial<TradingViewVenue> = {}): TradingViewVenue => ({
  venue,
  spot: false,
  inverse: null,
  perpetualOnly: false,
  linearQuotes: null,
  ...extra,
});
const tvPerp = (venue: string, linearQuotes: readonly string[] | null) =>
  tv(venue, { inverse: false, perpetualOnly: true, linearQuotes });
const USDT = ['USDT'] as const;

const TRADINGVIEW_VENUES: Record<ExchangeName, TradingViewVenue | TradingViewUnmapped> = {
  bybit: tv('BYBIT'),
  bybitdemo: tv('BYBIT'),
  hyrotrader: tv('BYBIT'),
  // The built-in demo (TEAL-553) trades Bybit's live USDT perps under Bybit's own symbols.
  paper: tv('BYBIT'),
  bybitinverse: tv('BYBIT', { inverse: true }),
  bybitspot: tv('BYBIT', { spot: true }),
  binance: tv('BINANCE'),
  binancepm: tv('BINANCE'),
  binanceinverse: tv('BINANCE', { inverse: true }),
  binancespot: tv('BINANCE', { spot: true }),
  bitget: tv('BITGET'),
  bitgetusdc: tv('BITGET'),
  bitgetinverse: tv('BITGET', { inverse: true }),
  okx: tv('OKX', { linearQuotes: USDT }),
  okxdemo: tv('OKX', { linearQuotes: USDT }),
  okxspot: tv('OKX', { spot: true }),
  okxdemospot: tv('OKX', { spot: true }),
  okxeu: tv('OKX', { linearQuotes: USDT }),
  okxeudemo: tv('OKX', { linearQuotes: USDT }),
  coinbasespot: tv('COINBASE', { spot: true }),
  krakenspot: tv('KRAKEN', { spot: true }),
  kucoinspot: tv('KUCOIN', { spot: true }),
  woo: tvPerp('WOONETWORK', USDT),
  kucoin: tvPerp('KUCOIN', USDT),
  mexc: tvPerp('MEXC', null),
  bingx: tvPerp('BINGX', null),
  blofin: tvPerp('BLOFIN', null),
  bitunix: tvPerp('BITUNIX', USDT),
  weex: tvPerp('WEEX', USDT),
  coinbase: tv('COINBASE', { inverse: false, linearQuotes: ['USDC'] }),
  cryptocom: tvPerp('CRYPTOCOM', ['USD']),
  hyperliquid: tvPerp('HYPERLIQUID', ['USDC']),
  hyperliquidspot: tv('HYPERLIQUID', { spot: true, inverse: false }),
  kraken: tvPerp('KRAKEN', ['USD']),
  phemex: tvPerp('PHEMEX', USDT),
  binanceoptions: 'unverified-product',
  bingxspot: 'unverified-product',
  bitrue: 'unverified-product',
  apexomni: 'unverified-feed',
  asterdex: 'unverified-feed',
  backpack: 'unverified-feed',
  grvt: 'unverified-feed',
  lighter: 'unverified-feed',
  'lighter-robinhood': 'unverified-feed',
  paradex: 'unverified-feed',
  polymarket: 'unverified-feed',
  woofi: 'unverified-feed',
  kodiakfi: 'unverified-feed',
  mode: 'unverified-feed',
  txflow: 'unverified-feed',
  derive: 'unverified-feed',
  what: 'unverified-feed',
};

/** The TradingView feed and product convention for one Tealstreet venue. */
export function tradingViewVenue(exchange: ExchangeName): TradingViewVenue | TradingViewUnmapped {
  return Object.prototype.hasOwnProperty.call(TRADINGVIEW_VENUES, exchange)
    ? TRADINGVIEW_VENUES[exchange]
    : 'unverified-feed';
}

/** What the resolver and TradingView mapping read from a market, plus its ticker's 24h quote volume. */
export interface MarketFacts {
  id: string;
  symbol: string;
  base: string;
  quote: string;
  active: boolean;
  isReadOnly?: boolean | null;
  isSpot?: boolean | null;
  isInverse?: boolean | null;
  isExpiring?: boolean | null;
  volume24h?: number | null;
}

/**
 * `-27DEC26` (Bybit dated), a futures month code `U26`, or a `_261225`/`-261225` delivery date (Binance
 * COIN-M, OKX, Kraken `FF_`), which those venues leave unflagged.
 */
const isDated = (symbol: string) => /(?:-\d{2}[A-Z]{3}\d{2}|[FGHJKMNQUVXZ]\d{2}|.[-_]\d{6})$/.test(symbol);
/**
 * The venue's own flag when it gives one: a perp may be spelled like a dated contract (`M87`, a month
 * code). Only an unflagged market is judged by its symbol.
 */
const isDatedMarket = (market: MarketFacts) => market.isExpiring ?? isDated(upper(market.symbol));
const alnum = (s: string) => /^[A-Z0-9]+$/.test(s);

/**
 * The market's TradingView symbol (`BYBIT:BTCUSDT.P`), or `null` when its venue or product has no
 * verified TradingView convention. Dated contracts never map.
 */
export function tradingViewSymbol(exchange: ExchangeName, market: MarketFacts): string | null {
  const config = tradingViewVenue(exchange);
  if (typeof config === 'string') return null;
  // Kraken reports its XBT code in `base` and `quote` (`AAVE/XBT`); TradingView writes BTC.
  const asset = (code: string) =>
    exchange === 'kraken' || exchange === 'krakenspot' ? toBinance(upper(code), 'kraken') : upper(code);
  const base = asset(market.base);
  const quote = asset(market.quote);
  if (!alnum(base) || !alnum(quote)) return null;
  const spot = market.isSpot === true || config.spot;
  const inverse = market.isInverse ?? config.inverse ?? false;
  if ((spot && inverse) || (config.spot && market.isSpot === false)) return null;
  if (config.inverse === false && inverse) return null;
  const symbol = upper(market.symbol);
  const id = upper(market.id);
  let venue = config.venue;
  if (exchange === 'hyperliquid' && (id.includes(':') || symbol.includes('|'))) {
    // HIP-3: `XYZ|NFLX-PERP` with id `xyz:NFLX` charts as `HIP3XYZ:NFLXUSDC.P`.
    const scoped = symbol.match(/^([^|]+)\|(.+)-PERP$/);
    const scopedId = id.match(/^([^:]+):(.+)$/);
    if (!scoped || !scopedId || scopedId[1] !== scoped[1] || scopedId[2] !== base || scoped[2] !== base) return null;
    if (scoped[1] === 'XYZ') venue = 'HIP3XYZ';
    else if (scoped[1] === 'PARA') venue = 'HIP3PARA';
    else return null;
  } else if (symbol.includes('|')) return null;
  if (config.perpetualOnly && spot) return null;
  if (exchange === 'kraken' && !symbol.startsWith('PF_')) return null;
  if (market.isExpiring === true || isDated(symbol)) return null;
  if (!spot) {
    const quoteListed = inverse ? quote === 'USD' : (config.linearQuotes ?? ['USDT', 'USDC']).includes(quote);
    // A ccxt-style id names its settlement coin (`BTC/USDT:USDT`).
    const settle = id.match(/^[^:]*\/[^:]*:(.*)$/)?.[1];
    if (!quoteListed || (settle !== undefined && settle !== (inverse ? base : quote))) return null;
  }
  let ticker = toBinance(symbol, exchange);
  if (exchange === 'krakenspot' && base === 'BTC') ticker = toBinance(ticker, 'kraken');
  if (ticker !== `${base}${quote}` || !alnum(ticker)) return null;
  const suffix = spot ? '' : exchange === 'kraken' ? '.PM' : '.P';
  return `${venue}:${ticker}${suffix}`;
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

/** Which rule found the market. Every trigger records input → market and this step. */
export type MatchStep = 'exact' | 'tradingView' | 'canonical' | 'baseQuote';

export interface Resolution {
  /** Index into the `markets` array passed in. */
  index: number;
  step: MatchStep;
}

/** Why `resolveMarket` named no market; each carries the input it refused (Rust `ResolveRefusal`). */
export type ResolveRefusal =
  /**
   * `exchange` is no `ExchangeName`. Its spelling cannot be read, and reading it as some other venue
   * would match the wrong market.
   */
  | { refused: 'unknownExchange'; exchange: string }
  /** No market of the account matches `input`. */
  | { refused: 'noMatch'; input: string };

export const isResolveRefusal = (outcome: Resolution | ResolveRefusal): outcome is ResolveRefusal =>
  'refused' in outcome;

const isExchangeName = (name: string): name is ExchangeName =>
  // `TRADINGVIEW_VENUES` is typed `Record<ExchangeName, …>`, so its keys are exactly `ExchangeName`.
  Object.prototype.hasOwnProperty.call(TRADINGVIEW_VENUES, name);

interface Query {
  raw: string;
  prefix: string | null;
  ticker: string;
  spotExplicit: boolean;
}

/** A ccxt perp id (`BTC/USDT:USDT`) without its settle coin, and whether it had one. */
function withoutCcxtSettle(raw: string): [string, boolean] {
  const colon = raw.lastIndexOf(':');
  if (colon < 0) return [raw, false];
  const pair = raw.slice(0, colon);
  const settle = raw.slice(colon + 1);
  return pair.includes('/') && /^[A-Za-z0-9]+$/.test(settle) ? [pair, true] : [raw, false];
}

function parseQuery(raw: string): Query {
  const [body, ccxtPerp] = withoutCcxtSettle(raw);
  let prefix: string | null = null;
  let rest = body;
  const colon = body.indexOf(':');
  if (colon > 0 && colon < body.length - 1 && /^[A-Za-z0-9]+$/.test(body.slice(0, colon))) {
    prefix = upper(body.slice(0, colon));
    // A TradingView HIP-3 chart writes `DEX:ASSET-PERP` for `DEX|ASSET-PERP`.
    rest = body.slice(colon + 1).replace(':', '|');
  }
  for (const suffix of ['.PM', '.PI', '.P']) {
    if (upper(rest).endsWith(suffix)) {
      rest = rest.slice(0, rest.length - suffix.length);
      break;
    }
  }
  const upperRest = upper(rest);
  const tvSuffix = body.length !== rest.length + (prefix === null ? 0 : prefix.length + 1);
  const perpWritten = ccxtPerp || upperRest.includes('PERP') || upperRest.includes('SWAP') || tvSuffix;
  return {
    raw,
    prefix,
    ticker: rest,
    spotExplicit: !perpWritten && (upperRest.includes('/') || upperRest.endsWith('SPOT')),
  };
}

const eq = (a: string, b: string) => upper(a) === upper(b);

function kindRank(market: MarketFacts, spotExplicit: boolean): number {
  const spot = market.isSpot === true;
  if (spot) return spotExplicit ? 2 : 0;
  if (!isDatedMarket(market)) return spotExplicit ? 1 : 2;
  return spotExplicit ? 0 : 1;
}

const volumeOf = (m: MarketFacts) => (Number.isFinite(m.volume24h) ? (m.volume24h as number) : 0);

/** Picks among junk duplicates: tradable, then perp (spot when written), then 24h volume, then earliest listed. */
function pick(
  markets: readonly MarketFacts[],
  candidates: number[],
  query: Query,
  exchange: ExchangeName,
): number | null {
  const hinted =
    query.prefix === null
      ? []
      : candidates.filter(
          (i) =>
            eq(query.prefix as string, exchange) ||
            tradingViewSymbol(exchange, markets[i])?.split(':')[0] === query.prefix,
        );
  const pool = hinted.length ? hinted : candidates;
  let best: number | null = null;
  for (const i of pool) {
    if (best === null) {
      best = i;
      continue;
    }
    const a = markets[i];
    const b = markets[best];
    const tradable = Number(a.active && !a.isReadOnly) - Number(b.active && !b.isReadOnly);
    const kind = kindRank(a, query.spotExplicit) - kindRank(b, query.spotExplicit);
    const volume = volumeOf(a) - volumeOf(b);
    if (tradable > 0 || (tradable === 0 && (kind > 0 || (kind === 0 && volume > 0)))) best = i;
  }
  return best;
}

function exchangesFor(prefix: string): ExchangeName[] {
  return (Object.keys(TRADINGVIEW_VENUES) as ExchangeName[]).filter((e) => {
    const config = TRADINGVIEW_VENUES[e];
    return eq(prefix, e) || (typeof config !== 'string' && config.venue === prefix);
  });
}

/**
 * Resolves any written symbol to one of the account's own markets, success first (TEAL-566): exact
 * `symbol`/`id`; TradingView form (prefix is a hint, never a filter); canonical spelling; then base +
 * quote, a bare base on `defaultQuote`. A dated contract is reached only by its own symbol or id, and
 * an input naming an expiry only that way (TEAL-676): the later steps drop the expiry, so they would
 * trade a future for a perp, or a perp for a future. Refuses an unknown `exchange` before reading any input, and otherwise only when nothing
 * matches.
 */
export function resolveMarket(
  input: string,
  exchange: string,
  markets: readonly MarketFacts[],
  defaultQuote?: string | null,
): Resolution | ResolveRefusal {
  if (!isExchangeName(exchange)) return { refused: 'unknownExchange', exchange };
  return resolveKnown(trimInput(input), exchange, markets, defaultQuote) ?? { refused: 'noMatch', input };
}

function resolveKnown(
  raw: string,
  exchange: ExchangeName,
  markets: readonly MarketFacts[],
  defaultQuote?: string | null,
): Resolution | null {
  if (!raw) return null;
  const query = parseQuery(raw);
  const found = (step: MatchStep, candidates: number[]): Resolution | null => {
    const index = pick(markets, candidates, query, exchange);
    return index === null ? null : { index, step };
  };
  const all = markets.map((_, i) => i);
  const undated = all.filter((i) => !isDatedMarket(markets[i]));

  const exact = found(
    'exact',
    all.filter((i) => eq(markets[i].symbol, raw) || eq(markets[i].id, raw)),
  );
  if (exact) return exact;

  const { ticker } = query;
  const tradingView = found(
    'tradingView',
    all.filter((i) => {
      const m = markets[i];
      if (eq(m.symbol, ticker) || eq(m.id, ticker)) return true;
      const tvSymbol = tradingViewSymbol(exchange, m);
      return !!tvSymbol && eq(tvSymbol.slice(tvSymbol.indexOf(':') + 1).replace(/\.P[MI]?$/, ''), ticker);
    }),
  );
  if (tradingView) return tradingView;
  // An expiry no listed contract has is refused: the later steps drop it and would trade the perp
  // for the future the input asked for.
  if (isDated(upper(ticker))) return null;

  const spellings = [canonicalGeneric(ticker), canonicalOf(ticker, exchange)];
  if (query.prefix !== null) spellings.push(...exchangesFor(query.prefix).map((e) => canonicalOf(ticker, e)));
  const canonical = found(
    'canonical',
    undated.filter((i) => marketCanonicals(markets[i], exchange).some((c) => spellings.includes(c))),
  );
  if (canonical) return canonical;

  const byBaseQuote = (wanted: BaseQuote): Resolution | null => {
    const byBase = undated.filter((i) => marketBases(markets[i], exchange).includes(wanted.base));
    const quoteOf = (i: number) => aliasBase(markets[i].quote);
    const withQuote = (q: string) => byBase.filter((i) => quoteOf(i) === q);
    const defaulted = defaultQuote ? withQuote(aliasBase(defaultQuote)) : [];
    const tiers =
      wanted.quote === null
        ? // A bare base never lands on a crypto-quoted pair while a USD one is listed.
          [defaulted, byBase.filter((i) => USD_QUOTES.includes(quoteOf(i))), byBase]
        : USD_QUOTES.includes(wanted.quote)
          ? [withQuote(wanted.quote), defaulted, byBase.filter((i) => USD_QUOTES.includes(quoteOf(i)))]
          : [withQuote(wanted.quote)];
    for (const tier of tiers) {
      const hit = found('baseQuote', tier);
      if (hit) return hit;
    }
    return null;
  };
  // A bare ticker that is itself a listed base (`TUSD`, `PYUSD`) is read whole before it is split
  // (`T`/`USD`). A separator or `EXCHANGE:` prefix names a pair (`T/USD`, `KRAKEN:TUSD`), so those
  // read whole only when the split finds nothing (`FX:EURUSD`). A TradingView ticker (`AUSD` for
  // Kraken's A/USD) has already matched above.
  const whole: BaseQuote = { base: aliasBase(stripDecorations(ticker)), quote: null };
  const bare = ticker === query.raw && /^[A-Za-z0-9]+$/.test(ticker);
  const wholeHit = bare ? byBaseQuote(whole) : null;
  if (wholeHit) return wholeHit;
  const wanted = baseQuote(ticker);
  const hit = byBaseQuote(wanted);
  if (hit) return hit;
  if (!bare && wanted.quote !== null) {
    const fallback = byBaseQuote(whole);
    if (fallback) return fallback;
  }
  // TradingView, Hyperliquid's own symbols and typed input lose the case of the `k`
  // (1000) marker: `HYPERLIQUID:KPEPEUSDC.P`, `KPEPE-PERP`, `kpepe`. Tried last, so a
  // listed real K ticker (`KAITO`) always wins.
  if (wanted.base.length > 1 && wanted.base.startsWith('K')) {
    return byBaseQuote({ base: `1000${wanted.base.slice(1)}`, quote: wanted.quote });
  }
  return null;
}
