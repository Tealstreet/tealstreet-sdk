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
  // Risk-universe suffixed names (ETH-PERP-42) would map to a duplicate symbol.
  if (row.instrument_type !== 'perp' || row.instrument_name !== `${row.base_currency}-PERP`) return;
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
