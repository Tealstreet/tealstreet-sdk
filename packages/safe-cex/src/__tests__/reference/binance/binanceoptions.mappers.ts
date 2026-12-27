import type {
  AccountGreeks,
  Balance,
  Candle,
  Execution,
  HistoricalOrder,
  Market,
  OptionGreeks,
  Order,
  PlaceOrderOpts,
  Position,
  Ticker,
} from '../../../types';

import { OrderSide, OrderStatus, OrderTimeInForce, OrderType, PositionSide } from '../../../types';
import { inverseObj } from '../../../utils/inverseObj';
import { omitUndefined } from '../../../utils/omitUndefined';
import { adjust } from '../../../utils/safe-math';
import { optionSettlement } from '../optionSettlement';
import { TIME_IN_FORCE } from './binanceoptions.types';

/**
 * `bsQuote`. Measured on 2026-10-20 against Black-Scholes on mainnet: BTC-261225-85000-C gave vega 137.17 and
 * delta 0.448 where the formula gives 137.2 and 0.448, and DOGE-261023-0.08-C (1000 DOGE a contract)
 * gave vega 2.84e-5, which is per DOGE, not per contract. On 2026-12-09, over 658 BTC rows, delta and
 * vega matched to a median 0.00% and gamma and theta to 1.4%. Binance's docs do not state them.
 */
export const BINANCE_OPTION_GREEK_UNITS =
  'Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day';

/** `/eapi/v1/position` carries no greeks, so these are the mark greeks scaled by the position. */
export const BINANCE_POSITION_GREEK_UNITS = `${BINANCE_OPTION_GREEK_UNITS}; multiplied by the signed position size in units of the underlying (quantity × contract unit) from /eapi/v1/mark`;

/** Not measured: it needs a funded options account. */
export const BINANCE_ACCOUNT_GREEK_UNITS = 'As /eapi/v1/marginAccount reports them; scale not measured';

const num = (value: unknown): number => {
  const parsed = parseFloat(String(value ?? ''));
  return Number.isFinite(parsed) ? parsed : 0;
};

/** A published finite number; absent or empty is unknown, never zero. */
const known = (value: unknown): number | null => {
  if (value === undefined || value === null || value === '') return null;
  const parsed = parseFloat(String(value));
  return Number.isFinite(parsed) ? parsed : null;
};

/** Binance sends -1 for an IV it cannot quote, and no option trades at zero volatility. */
const iv = (value: unknown): number | null => {
  const parsed = known(value);
  return parsed !== null && parsed > 0 ? parsed : null;
};

const filterOf = (raw: Record<string, any>, type: string): Record<string, any> | undefined =>
  (raw.filters as Array<Record<string, any>> | undefined)?.find((f) => f.filterType === type);

export type BinanceOptionContract = { baseAsset: string; settleAsset: string };

/** `optionContracts` keyed by underlying (`BTCUSDT`), which is how symbols and account greeks name it. */
export const optionContractsByUnderlying = (raw: Record<string, any>): Map<string, BinanceOptionContract> =>
  new Map(
    ((raw.optionContracts ?? []) as Array<Record<string, any>>).map((c) => [
      c.underlying,
      { baseAsset: c.baseAsset, settleAsset: c.settleAsset },
    ]),
  );

/** An `exchangeInfo.optionSymbols` row as a market, or undefined when it is not trading. */
export const mapBinanceOptionMarket = (
  raw: Record<string, any>,
  contracts: Map<string, BinanceOptionContract>,
): Market | undefined => {
  if (raw.status !== 'TRADING') return undefined;
  const right = raw.side === 'CALL' ? 'call' : raw.side === 'PUT' ? 'put' : undefined;
  const strike = num(raw.strikePrice);
  const contract = contracts.get(raw.underlying);
  if (!right || !strike || !contract) return undefined;
  const lot = filterOf(raw, 'LOT_SIZE');
  const price = filterOf(raw, 'PRICE_FILTER');
  return {
    reduceOnlyMarket: false,
    id: raw.symbol,
    symbol: raw.symbol,
    base: contract.baseAsset,
    quote: raw.quoteAsset,
    active: true,
    precision: { amount: num(lot?.stepSize), price: num(price?.tickSize) },
    limits: {
      amount: { min: num(lot?.minQty ?? raw.minQty), max: num(lot?.maxQty ?? raw.maxQty) },
      leverage: { min: 1, max: 1 },
      price: { min: num(price?.minPrice) },
    },
    option: {
      underlying: contract.baseAsset,
      expiry: num(raw.expiryDate),
      strike,
      right,
      style: 'european',
      settlement: 'cash',
      premiumAsset: raw.quoteAsset,
      settleAsset: contract.settleAsset,
      // Binance names a chain, and the index it settles against, by its underlying (`BTCUSDT`).
      chain: raw.underlying,
      index: raw.underlying,
      // Only trading options are listed, and none of those has settled.
      settlementPrice: null,
    },
    // Prices and quantities are per contract, and a contract is `info.unit` of the underlying.
    contractSize: 1,
    isExpiring: true,
    isInverse: false,
    info: raw,
  };
};

/** A finite number the venue must publish; anything else refuses the row, as Rust's `parse::<f64>` does. */
const required = (value: unknown, message: string): number => {
  const text = String(value ?? '');
  const parsed = Number(text);
  if (text === '' || text.trim() !== text || !Number.isFinite(parsed)) throw new Error(message);
  return parsed;
};

/** All four greeks or none, as the Rust venue requires; Binance publishes no rho. */
export const mapBinanceOptionGreeks = (mark: Record<string, any>): OptionGreeks | undefined => {
  const fields = [mark.delta, mark.gamma, mark.vega, mark.theta];
  if (fields.every((value) => value === undefined || value === null)) return undefined;
  const [delta, gamma, vega, theta] = fields.map((value) => required(value, 'Incomplete option Greeks'));
  return { delta, gamma, vega, theta, rho: null, convention: 'bsQuote', units: BINANCE_OPTION_GREEK_UNITS };
};

/**
 * One `/eapi/v1/mark` row and its `/eapi/v1/ticker` row as a chain ticker carrying `option`.
 * The ticker carries no touch sizes and Binance publishes no forward. `highPriceLimit` and
 * `lowPriceLimit` are the docs' "Current highest buy price" and "Current lowest sell price".
 */
export const mapBinanceOptionChainTicker = (
  mark: Record<string, any>,
  ticker: Record<string, any> | undefined,
): Ticker => {
  // Binance: the index price, or the estimated settlement price in the hour before expiry.
  const underlying = num(ticker?.exercisePrice);
  return {
    ...mapBinanceOptionTicker(ticker ?? { symbol: mark.symbol }, mark),
    option: {
      markIv: iv(mark.markIV),
      bidIv: iv(mark.bidIV),
      askIv: iv(mark.askIV),
      bidSize: null,
      askSize: null,
      underlyingPrice: underlying > 0 ? underlying : null,
      forwardPrice: null,
      greeks: mapBinanceOptionGreeks(mark) ?? null,
      minPrice: known(mark.lowPriceLimit),
      maxPrice: known(mark.highPriceLimit),
    },
  };
};

export const mapBinanceOptionTicker = (ticker: Record<string, any>, mark: Record<string, any> | undefined): Ticker => {
  const last = num(ticker.lastPrice);
  return {
    id: ticker.symbol,
    symbol: ticker.symbol,
    bid: num(ticker.bidPrice),
    ask: num(ticker.askPrice),
    last,
    mark: mark ? num(mark.markPrice) : last,
    index: num(ticker.exercisePrice),
    // A fraction on eapi (705 on an open of 3815 reads 0.185), where Ticker wants a percentage.
    percentage: num(ticker.priceChangePercent) * 100,
    openInterest: 0,
    fundingRate: 0,
    fundingTime: 0,
    volume: num(ticker.volume),
    quoteVolume: num(ticker.amount),
  };
};

/** `/eapi/v1/marginAccount`. Options margin in USDT only today, so totals sum the assets at par. */
export const mapBinanceOptionBalance = (account: Record<string, any>): Balance => {
  const currencies: Record<string, Balance> = {};
  let total = 0;
  let free = 0;
  let used = 0;
  let upnl = 0;
  for (const asset of (account.asset ?? []) as Array<Record<string, any>>) {
    const row = {
      total: num(asset.equity),
      free: num(asset.available),
      used: num(asset.initialMargin),
      upnl: num(asset.unrealizedPNL),
      info: asset,
    };
    currencies[asset.asset] = row;
    total += row.total;
    free += row.free;
    used += row.used;
    upnl += row.upnl;
  }
  return { total, free, used, upnl, currencies, info: account };
};

export const mapBinanceAccountGreeks = (
  account: Record<string, any>,
  contracts: Map<string, BinanceOptionContract>,
): AccountGreeks[] =>
  ((account.greek ?? []) as Array<Record<string, any>>).map((g) => ({
    underlying: contracts.get(g.underlying)?.baseAsset ?? g.underlying,
    delta: required(g.delta, 'Malformed account Greeks'),
    gamma: required(g.gamma, 'Malformed account Greeks'),
    vega: required(g.vega, 'Malformed account Greeks'),
    theta: required(g.theta, 'Malformed account Greeks'),
    rho: null,
    convention: 'unmeasured',
    units: BINANCE_ACCOUNT_GREEK_UNITS,
  }));

/** A `/eapi/v1/position` row, with greeks from that option's `/eapi/v1/mark` row when there is one. */
export const mapBinanceOptionPosition = (
  raw: Record<string, any>,
  market: Market | undefined,
  mark: Record<string, any> | undefined,
  now: number,
): Position => {
  const side = raw.side === 'SHORT' || num(raw.quantity) < 0 ? PositionSide.Short : PositionSide.Long;
  const contracts = Math.abs(num(raw.quantity));
  // An unlisted unit leaves the size in the underlying unknown, so there are no totals.
  const unit = known(market?.info?.unit);
  const perUnit = mark && unit !== null && unit > 0 ? mapBinanceOptionGreeks(mark) : undefined;
  const exposure = (side === PositionSide.Short ? -1 : 1) * contracts * (unit ?? 0);
  // The row's own mark when it carries one, else the polled `/eapi/v1/mark` row's; 0 is no quote.
  const markPrice = known(raw.markPrice ?? mark?.markPrice);
  const priced = markPrice !== null && markPrice > 0;
  const markIv = known(mark?.markIV);
  const settlement = optionSettlement(market, now);
  const scaled = (value: number | null) => (value === null ? null : value * exposure);
  const greeks: OptionGreeks | undefined = perUnit && {
    delta: scaled(perUnit.delta),
    gamma: scaled(perUnit.gamma),
    vega: scaled(perUnit.vega),
    theta: scaled(perUnit.theta),
    rho: null,
    convention: perUnit.convention,
    units: BINANCE_POSITION_GREEK_UNITS,
  };
  return {
    id: raw.symbol,
    symbol: raw.symbol,
    side,
    entryPrice: num(raw.entryPrice),
    // `markValue` is the premium value (`markPrice` × quantity), unknown without a mark.
    notional: priced ? Math.abs(num(raw.markValue)) : null,
    // Options carry no leverage; 1 keeps notional / leverage finite for margin math.
    leverage: 1,
    unrealizedPnl: num(raw.unrealizedPNL),
    contracts,
    liquidationPrice: null,
    extra: { contractsNative: contracts },
    info: raw,
    lastUpdate: now,
    // Binance publishes no per-position margin.
    option: {
      ...(greeks && { greeks }),
      markIv: markIv !== null && markIv > 0 ? markIv : null,
      maintenanceMargin: null,
      ...(settlement && { settlement }),
    },
  };
};

const ORDER_STATUS: Record<string, OrderStatus> = {
  NEW: OrderStatus.Open,
  ACCEPTED: OrderStatus.Open,
  PARTIALLY_FILLED: OrderStatus.Open,
  FILLED: OrderStatus.Closed,
  CANCELLED: OrderStatus.Canceled,
  CANCELED: OrderStatus.Canceled,
  REJECTED: OrderStatus.Canceled,
  EXPIRED: OrderStatus.Canceled,
};

const sideOf = (raw: Record<string, any>) => (raw.side === 'SELL' ? OrderSide.Sell : OrderSide.Buy);

export const mapBinanceOptionOrder = (raw: Record<string, any>, now: number): Order => {
  const amount = num(raw.quantity);
  const filled = num(raw.executedQty);
  return {
    id: String(raw.orderId),
    status: ORDER_STATUS[raw.status] ?? OrderStatus.Open,
    symbol: raw.symbol,
    type: OrderType.Limit,
    side: sideOf(raw),
    price: num(raw.price),
    amount,
    filled,
    remaining: amount - filled,
    reduceOnly: raw.reduceOnly === true,
    ...(raw.clientOrderId ? { clientOrderId: raw.clientOrderId } : {}),
    timeInForce: raw.postOnly === true ? OrderTimeInForce.PostOnly : TIME_IN_FORCE[raw.timeInForce],
    lastUpdate: now,
    info: raw,
  };
};

export const mapBinanceOptionHistoricalOrder = (raw: Record<string, any>): HistoricalOrder => {
  const averagePrice = num(raw.avgPrice);
  return {
    id: String(raw.orderId),
    symbol: raw.symbol,
    side: sideOf(raw),
    type: OrderType.Limit,
    status: ORDER_STATUS[raw.status] ?? OrderStatus.Open,
    price: num(raw.price),
    ...(averagePrice ? { averagePrice } : {}),
    amount: num(raw.quantity),
    filled: num(raw.executedQty),
    reduceOnly: raw.reduceOnly === true,
    createdTime: num(raw.createTime ?? raw.createDate),
    updatedTime: num(raw.updateTime),
  };
};

/**
 * A `/eapi/v1/userTrades` row. The documented TAKER example carries a negative `fee`, so negative is a
 * charge. `realizedProfit` is left off: nothing says whether it is gross or net of the fee.
 */
export const mapBinanceOptionFill = (raw: Record<string, any>): Execution => ({
  id: String(raw.tradeId ?? raw.id),
  timestamp: num(raw.time) / 1000,
  symbol: raw.symbol,
  orderId: String(raw.orderId),
  price: num(raw.price),
  qty: num(raw.quantity),
  side: sideOf(raw),
  commission: -num(raw.fee),
  commissionAsset: raw.quoteAsset,
  maker: raw.liquidity === 'MAKER',
});

export const mapBinanceOptionCandle = ([openTime, open, high, low, close, volume]: unknown[]): Candle => {
  return {
    timestamp: num(openTime) / 1000,
    open: num(open),
    high: num(high),
    low: num(low),
    close: num(close),
    volume: num(volume),
  };
};

/** The `POST /eapi/v1/order` body. Callers have already refused every shape Binance options cannot take. */
export const formatBinanceOptionOrder = (opts: PlaceOrderOpts, market: Market, clientOrderId: string) => {
  const postOnly = opts.timeInForce === OrderTimeInForce.PostOnly;
  return omitUndefined({
    symbol: opts.symbol,
    side: opts.side === OrderSide.Sell ? 'SELL' : 'BUY',
    type: 'LIMIT',
    quantity: `${adjust(opts.amount, market.precision.amount)}`,
    price: `${adjust(opts.price!, market.precision.price)}`,
    timeInForce: postOnly ? 'GTC' : inverseObj(TIME_IN_FORCE)[opts.timeInForce ?? OrderTimeInForce.GoodTillCancel],
    postOnly: postOnly ? true : undefined,
    reduceOnly: opts.reduceOnly ? true : undefined,
    clientOrderId,
  });
};
