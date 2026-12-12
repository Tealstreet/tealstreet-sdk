import type {
  AccountGreeks,
  Market,
  OptionChainQuery,
  OptionChainRow,
  OptionChainSummary,
  GreekConvention,
  OptionGreeks,
  Ticker,
} from '../../../types';

/**
 * `bsQuote`. Measured on 2026-10-14 against Black-Scholes on mainnet BTC options, where Bybit's
 * numbers matched to four figures (e.g. vega 84.168 vs 84.163, theta -63.719 vs -63.720), and
 * again on 2026-12-09 over 652 rows (median relative error at most 0.03%). Bybit's docs do not state them.
 */
export const BYBIT_GREEK_UNITS =
  'Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day';
/** Position and coin totals are not the measured per-unit ticker figures. */
export const BYBIT_POSITION_GREEK_UNITS =
  'As /v5/position/list reports them for the whole position; scale not measured';
export const BYBIT_ACCOUNT_GREEK_UNITS = 'As /v5/asset/coin-greeks reports them; scale not measured';

const num = (value: unknown): number => {
  const parsed = parseFloat(String(value ?? ''));
  return Number.isFinite(parsed) ? parsed : 0;
};

/** `BTC-25SEP26-130000-C-USDT`: the strike is the third segment, and `d` marks a decimal point. */
const strikeOf = (symbol: string): number => num(symbol.split('-')[2]?.replace('d', '.'));

/** An `instruments-info?category=option` row as a market, or undefined when it is not tradable. */
export const mapBybitOptionInstrument = (raw: Record<string, any>): Market | undefined => {
  if (raw.status !== 'Trading') return undefined;
  const strike = strikeOf(raw.symbol);
  const right = raw.optionsType === 'Call' ? 'call' : raw.optionsType === 'Put' ? 'put' : undefined;
  if (!strike || !right) return undefined;
  return {
    reduceOnlyMarket: true,
    id: raw.symbol,
    symbol: raw.symbol,
    base: raw.baseCoin,
    quote: raw.quoteCoin,
    active: true,
    precision: {
      amount: num(raw.lotSizeFilter?.qtyStep),
      price: num(raw.priceFilter?.tickSize),
    },
    limits: {
      amount: { min: num(raw.lotSizeFilter?.minOrderQty), max: num(raw.lotSizeFilter?.maxOrderQty) },
      leverage: { min: 1, max: 1 },
      price: { min: num(raw.priceFilter?.minPrice) },
    },
    option: {
      underlying: raw.baseCoin,
      expiry: num(raw.deliveryTime),
      strike,
      right,
      style: 'european',
      settlement: 'cash',
      premiumAsset: raw.quoteCoin,
      settleAsset: raw.settleCoin,
      // Bybit names no chain or index: one chain per base and settle coin (its display name's
      // `BTCUSDT-` family), settling against the base coin's index in the quote coin.
      chain: `${raw.baseCoin}${raw.settleCoin ?? raw.quoteCoin}`,
      index: `${raw.baseCoin}${raw.quoteCoin}`,
      // Only trading options are listed, and none of those has settled.
      settlementPrice: null,
    },
    contractSize: 1,
    isExpiring: true,
    isInverse: false,
    info: raw,
  };
};

/** A published finite number; absent or empty is unknown, never zero. */
const known = (value: unknown): number | null => {
  if (value === undefined || value === null || value === '') return null;
  const parsed = parseFloat(String(value));
  return Number.isFinite(parsed) ? parsed : null;
};

/** No option trades at zero volatility: Bybit's "0" IV is no quote. */
const impliedVolatility = (value: unknown): number | null => {
  const parsed = known(value);
  return parsed !== null && parsed > 0 ? parsed : null;
};

/** Bybit publishes no rho; undefined when it published no greek at all. */
export const mapBybitOptionGreeks = (
  raw: Record<string, any>,
  convention: GreekConvention = 'bsQuote',
  units: string = BYBIT_GREEK_UNITS,
): OptionGreeks | undefined => {
  const greeks = {
    delta: known(raw.delta),
    gamma: known(raw.gamma),
    vega: known(raw.vega),
    theta: known(raw.theta),
    rho: null,
    convention,
    units,
  };
  return [greeks.delta, greeks.gamma, greeks.vega, greeks.theta].some((v) => v !== null) ? greeks : undefined;
};

/** A `/v5/position/list` option row's greeks: totals for the whole position. */
export const mapBybitPositionGreeks = (raw: Record<string, any>): OptionGreeks | undefined =>
  mapBybitOptionGreeks(raw, 'unmeasured', BYBIT_POSITION_GREEK_UNITS);

/** A `tickers?category=option` row as a ticker carrying `option`. Bybit publishes no forward or price band. */
export const mapBybitOptionTicker = (raw: Record<string, any>): Ticker => {
  const underlying = known(raw.underlyingPrice);
  return {
    id: raw.symbol,
    symbol: raw.symbol,
    bid: num(raw.bid1Price),
    ask: num(raw.ask1Price),
    last: num(raw.lastPrice),
    mark: num(raw.markPrice),
    index: num(raw.indexPrice),
    percentage: num(raw.change24h) * 100,
    openInterest: num(raw.openInterest),
    fundingRate: 0,
    fundingTime: 0,
    volume: num(raw.volume24h),
    quoteVolume: num(raw.turnover24h),
    option: {
      markIv: impliedVolatility(raw.markIv),
      bidIv: impliedVolatility(raw.bid1Iv),
      askIv: impliedVolatility(raw.ask1Iv),
      bidSize: known(raw.bid1Size),
      askSize: known(raw.ask1Size),
      underlyingPrice: underlying !== null && underlying > 0 ? underlying : null,
      forwardPrice: null,
      greeks: mapBybitOptionGreeks(raw) ?? null,
      minPrice: null,
      maxPrice: null,
    },
  };
};

/** A `/v5/asset/coin-greeks` row. */
export const mapBybitCoinGreeks = (raw: Record<string, any>): AccountGreeks => ({
  underlying: raw.baseCoin,
  delta: known(raw.totalDelta),
  gamma: known(raw.totalGamma),
  vega: known(raw.totalVega),
  theta: known(raw.totalTheta),
  rho: null,
  convention: 'unmeasured',
  units: BYBIT_ACCOUNT_GREEK_UNITS,
});

export const matchesOptionQuery = (market: Market, query: OptionChainQuery): boolean => {
  const terms = market.option;
  if (!terms || terms.underlying !== query.underlying) return false;
  if (query.chain !== undefined && terms.chain !== query.chain) return false;
  if (query.expiry !== undefined && terms.expiry !== query.expiry) return false;
  if (query.right !== undefined && terms.right !== query.right) return false;
  if (query.strikeMin !== undefined && terms.strike < query.strikeMin) return false;
  if (query.strikeMax !== undefined && terms.strike > query.strikeMax) return false;
  return true;
};

/** Joins markets and tickers for one query, sorted by expiry, then strike, calls before puts. */
export const buildOptionChain = (
  markets: readonly Market[],
  tickers: readonly Ticker[],
  query: OptionChainQuery,
): OptionChainRow[] => {
  const tickerBySymbol = new Map(tickers.map((t) => [t.symbol, t]));
  return markets
    .filter((m) => matchesOptionQuery(m, query))
    .flatMap((market) => {
      const ticker = tickerBySymbol.get(market.symbol);
      return ticker ? [{ market, ticker }] : [];
    })
    .sort(
      (a, b) =>
        a.market.option!.expiry - b.market.option!.expiry ||
        a.market.option!.strike - b.market.option!.strike ||
        a.market.option!.right.localeCompare(b.market.option!.right),
    );
};

/** Every chain the markets list, by underlying then chain, with distinct expiries ascending. */
export const optionChains = (markets: readonly Market[]): OptionChainSummary[] => {
  const chains = new Map<string, OptionChainSummary & { expiries: number[] }>();
  for (const { option } of markets) {
    if (!option) continue;
    const summary = chains.get(option.chain);
    if (summary) summary.expiries.push(option.expiry);
    else
      chains.set(option.chain, {
        chain: option.chain,
        underlying: option.underlying,
        index: option.index,
        premiumAsset: option.premiumAsset,
        settleAsset: option.settleAsset,
        expiries: [option.expiry],
      });
  }
  const byCode = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);
  return [...chains.values()]
    .map((summary) => ({ ...summary, expiries: [...new Set(summary.expiries)].sort((a, b) => a - b) }))
    .sort((a, b) => byCode(a.underlying, b.underlying) || byCode(a.chain, b.chain));
};

/** A query that names none of its underlying's several chains, refused before anything is sent. */
export const ambiguousChainError = (markets: readonly Market[], query: OptionChainQuery): Error | undefined => {
  if (query.chain !== undefined) return undefined;
  const chains = [
    ...new Set(markets.filter((m) => m.option?.underlying === query.underlying).map((m) => m.option!.chain)),
  ].sort();
  return chains.length > 1
    ? new Error(`${query.underlying} has more than one option chain (${chains.join(', ')}); name one with \`chain\``)
    : undefined;
};

export const isOptionMarket = (market: Market | undefined): boolean => market?.option !== undefined;

/**
 * `BTC-25SEP26-130000-C-USDT`, `NVDA-30OCT26-247.5-P-USDT`, `SOL-6NOV26-112d5-P`. Read from the symbol so a contract
 * that is delivering, or already gone from the market list, still routes as an option.
 */
export const isBybitOptionSymbol = (symbol: string): boolean =>
  /^[A-Z0-9]+-\d{1,2}[A-Z]{3}\d{2}-\d+([d.]\d+)?-[CP](-[A-Z]+)?$/.test(symbol);
