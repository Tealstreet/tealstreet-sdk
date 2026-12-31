import type { Candle, Market, Ticker } from '../../../types';
import type { DeriveCandle, DeriveDecimal, DeriveInstrument, DeriveSlimTicker } from './derive.types';

const HOUR_MS = 3_600_000;

/** Absent or null keeps the caller's previous value. */
export const deriveNumber = (value: DeriveDecimal): number | undefined => {
  if (value === null || value === undefined || value === '') return undefined;
  const n = Number(value);
  if (!Number.isFinite(n)) throw new Error('Invalid Derive numeric value');
  return n;
};

export const mapDeriveMarket = (row: DeriveInstrument): Market | undefined => {
  // Risk-universe suffixed perp names would map to a duplicate symbol.
  if (row.instrument_type === 'perp' && row.instrument_name === `${row.base_currency}-PERP`) return commonMarket(row);
};

const commonMarket = (row: DeriveInstrument): Market | undefined => {
  const amount = deriveNumber(row.amount_step) ?? 0;
  const price = deriveNumber(row.tick_size) ?? 0;
  const min = deriveNumber(row.minimum_amount) ?? 0;
  if (!(amount > 0) || !(price > 0) || !(min > 0)) return;
  const margin = row.perp_details?.srm_perp_margin_requirements;
  const initial = deriveNumber(margin?.im_perp_req);
  const leverage = deriveNumber(margin?.max_leverage) ?? (initial && initial > 0 ? 1 / initial : 1);
  return {
    reduceOnlyMarket: true,
    id: row.instrument_name,
    symbol: `${row.base_currency}${row.quote_currency}`,
    base: row.base_currency,
    quote: row.quote_currency,
    active: row.is_active,
    precision: { amount, price },
    limits: {
      amount: { min, max: deriveNumber(row.maximum_amount) ?? Number.MAX_SAFE_INTEGER },
      leverage: { min: 1, max: leverage },
    },
    contractSize: 1,
    isExpiring: false,
    isInverse: false,
    isSpot: false,
    isPerpetual: true,
    takerFee: deriveNumber(row.taker_fee_rate),
    makerFee: deriveNumber(row.maker_fee_rate),
  };
};

export const mapDeriveOptionMarket = (row: DeriveInstrument): Market | undefined => {
  const details = row.option_details;
  if (
    row.instrument_type !== 'option' ||
    !details ||
    !row.instrument_name ||
    !row.base_currency ||
    !row.quote_currency ||
    !details.index ||
    row.risk_universe_id == null ||
    !Number.isSafeInteger(details.expiry * 1000) ||
    details.expiry <= 0
  )
    return;
  const strike = deriveNumber(details.strike);
  const right = details.option_type === 'C' ? 'call' : details.option_type === 'P' ? 'put' : undefined;
  const market = commonMarket(row);
  if (!market || !right || strike === undefined || strike <= 0) return;
  const chain = `${row.base_currency}-USD${row.risk_universe_id === 1 ? '' : `@${row.risk_universe_id}`}`;
  return {
    ...market,
    symbol: market.id,
    isExpiring: true,
    isPerpetual: false,
    isReadOnly: true,
    reduceOnlyMarket: false,
    option: {
      underlying: market.base,
      strike,
      expiry: details.expiry * 1000,
      right,
      style: 'european',
      settlement: 'cash',
      premiumAsset: market.quote,
      settleAsset: market.quote,
      chain,
      index: details.index,
      settlementPrice: deriveNumber(details.settlement_price) ?? null,
    },
  };
};

export const emptyDeriveTicker = (market: Market): Ticker => ({
  id: market.id,
  symbol: market.symbol,
  bid: 0,
  ask: 0,
  last: 0,
  mark: 0,
  index: 0,
  percentage: 0,
  openInterest: 0,
  fundingRate: 0,
  fundingTime: 0,
  volume: 0,
  quoteVolume: 0,
});

export const mapDeriveTicker = (ticker: Ticker, row: DeriveSlimTicker): Ticker => {
  const mark = deriveNumber(row.M);
  const change = deriveNumber(row.stats?.p);
  return {
    ...ticker,
    bid: deriveNumber(row.b) ?? ticker.bid,
    ask: deriveNumber(row.a) ?? ticker.ask,
    // The slim ticker has no last-trade price; Derive marks are fill-anchored.
    last: mark ?? ticker.last,
    mark: mark ?? ticker.mark,
    index: deriveNumber(row.I) ?? ticker.index,
    percentage: change === undefined ? ticker.percentage : change * 100,
    openInterest: deriveNumber(row.stats?.oi) ?? ticker.openInterest,
    fundingRate: row.f === null ? 0 : (deriveNumber(row.f) ?? ticker.fundingRate),
    fundingTime: row.t == null ? ticker.fundingTime : Math.floor(row.t / HOUR_MS) * HOUR_MS + HOUR_MS,
    volume: deriveNumber(row.stats?.c) ?? ticker.volume,
    quoteVolume: deriveNumber(row.stats?.v) ?? ticker.quoteVolume,
  };
};

const positive = (value: DeriveDecimal): number | null => {
  const n = deriveNumber(value);
  return n !== undefined && n > 0 ? n : null;
};

export const mapDeriveOptionTicker = (ticker: Ticker, row: DeriveSlimTicker): Ticker => {
  const prices = mapDeriveTicker(ticker, row);
  const p = row.option_pricing;
  const delta = deriveNumber(p?.d) ?? null;
  const gamma = deriveNumber(p?.g) ?? null;
  const theta = deriveNumber(p?.t) ?? null;
  const vega = deriveNumber(p?.v) ?? null;
  const rho = deriveNumber(p?.r) ?? null;
  const bid = positive(row.b);
  const ask = positive(row.a);
  return {
    ...prices,
    bid: bid ?? 0,
    ask: ask ?? 0,
    fundingRate: 0,
    fundingTime: 0,
    option: {
      markIv: positive(p?.i),
      bidIv: bid === null ? null : positive(p?.bi),
      askIv: ask === null ? null : positive(p?.ai),
      bidSize: bid === null ? null : (deriveNumber(row.B) ?? null),
      askSize: ask === null ? null : (deriveNumber(row.A) ?? null),
      underlyingPrice: positive(row.I),
      forwardPrice: positive(p?.f),
      minPrice: deriveNumber(row.minp) ?? null,
      maxPrice: deriveNumber(row.maxp) ?? null,
      greeks: [delta, gamma, theta, vega, rho].every((value) => value === null)
        ? null
        : {
            delta,
            gamma,
            theta,
            vega,
            rho,
            convention: 'bsQuote',
            units:
              'Black-Scholes in USDC per underlying unit, using the venue forward: vega per vol point, theta per calendar day; rho as published (premium times years)',
          },
    },
  };
};

export const mapDeriveCandle = (row: DeriveCandle): Candle => ({
  timestamp: row.timestamp,
  open: deriveNumber(row.open_price) ?? 0,
  high: deriveNumber(row.high_price) ?? 0,
  low: deriveNumber(row.low_price) ?? 0,
  close: deriveNumber(row.close_price) ?? 0,
  volume: deriveNumber(row.volume_contracts) ?? 0,
});

export type DeriveCandleWindow = { start_timestamp: number; end_timestamp: number };

/** The candle request window: OHLCVOptions ranges are milliseconds, Derive takes seconds.
 * Without `from`, it reaches back `limit` periods (500 by default, at most 1000) from `to`. */
export const deriveCandleWindow = (
  period: number,
  now: number,
  opts: { from?: number; to?: number; limit?: number },
): DeriveCandleWindow | undefined => {
  const to = opts.to ?? now;
  const from = opts.from ?? to - period * 1000 * Math.min(opts.limit ?? 500, 1000);
  if (!Number.isFinite(from) || !Number.isFinite(to) || from < 0 || from > to) return undefined;
  return { start_timestamp: Math.floor(from / 1000), end_timestamp: Math.floor(to / 1000) };
};
