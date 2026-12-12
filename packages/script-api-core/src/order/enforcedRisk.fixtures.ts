import type { Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskCandidate } from './enforcedRisk';
import type { EnforcedRiskMaxLoss } from './enforcedRiskSettings';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { DEFAULT_ENFORCED_RISK_BUFFER_BPS } from './enforcedRiskSettings';

/**
 * Named enforced-risk scenarios (TEAL-452 design §4.6, §9.4). Not a test file, so mobile's
 * `yarn sync` ships it: the shared suite and each client's parity test build from these.
 * Fee 0.05% and buffer 5 bps throughout, as in the design's worked examples.
 */

export const LINEAR_BTCUSDT: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 1_000 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  isInverse: false,
  takerFee: 0.0005,
};

/** Coin-margined inverse: 1 contract = 1 USD, balance held in BTC. */
export const INVERSE_BTCUSD: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSD',
  symbol: 'BTCUSD',
  base: 'BTC',
  quote: 'USD',
  active: true,
  precision: { amount: 1, price: 0.5 },
  limits: { amount: { min: 1, max: 10_000_000 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  isInverse: true,
  takerFee: 0.0005,
};

/** Quanto: 1 contract = 1 USD per ETH-dollar, settled in BTC (PnL divides by the BTC price). */
export const QUANTO_ETHUSD: Market = {
  reduceOnlyMarket: false,
  id: 'ETHUSD',
  symbol: 'ETHUSD',
  base: 'ETH',
  quote: 'USD',
  active: true,
  precision: { amount: 1, price: 0.05 },
  limits: { amount: { min: 1, max: 10_000_000 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  isInverse: false,
  takerFee: 0.0005,
  info: { isQuanto: true },
};

let orderSeq = 0;
const baseOrder = (overrides: Partial<Order>): Order => ({
  id: `o${++orderSeq}`,
  status: OrderStatus.Open,
  symbol: 'BTCUSDT',
  type: OrderType.Limit,
  side: OrderSide.Buy,
  price: 0,
  amount: 0,
  filled: 0,
  remaining: 0,
  reduceOnly: false,
  lastUpdate: 0,
  ...overrides,
});

/** A protective stop-market. `size` 0 (the default) is a whole-position stop. */
export const stopOrder = (side: PositionSide, price: number, size = 0, overrides: Partial<Order> = {}): Order =>
  baseOrder({
    type: OrderType.StopLoss,
    side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
    price,
    amount: size,
    remaining: size,
    reduceOnly: true,
    ...overrides,
  });

export const limitEntry = (side: PositionSide, price: number, size: number, overrides: Partial<Order> = {}): Order =>
  baseOrder({
    type: OrderType.Limit,
    side: side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell,
    price,
    amount: size,
    remaining: size,
    ...overrides,
  });

export const openPosition = (
  side: PositionSide,
  nativeSize: number,
  entryPrice: number,
  market: Market = LINEAR_BTCUSDT,
  overrides: Partial<Position> = {},
): Position => ({
  id: `${market.symbol}:${side}`,
  symbol: market.symbol,
  side,
  entryPrice,
  // base units on linear, quote notional on inverse, so `nativePositionSize` derives the same size
  contracts: market.isInverse ? nativeSize / entryPrice : nativeSize,
  notional: market.isInverse ? nativeSize : nativeSize * entryPrice,
  leverage: 10,
  positionMode: PositionMode.OneWay,
  unrealizedPnl: 0,
  realizedPnl: 0,
  liquidationPrice: 0,
  lastUpdate: 0,
  extra: { contractsNative: nativeSize },
  ...overrides,
});

export interface BookOptions {
  market?: Market;
  balanceInQuote?: boolean;
  btcPrice?: number;
  adjustedBalance?: number;
  maxLoss?: EnforcedRiskMaxLoss;
  bufferBps?: number;
  positions?: Position[];
  orders?: Order[];
  referencePrice?: number;
  plannedStops?: EnforcedRiskBook['plannedStops'];
  /** Defaults to the planned stops: a host that never held a farther bracket records them alone. */
  farthestBrackets?: EnforcedRiskBook['farthestBrackets'];
  reduceOnlyMarket?: boolean;
  attachedStopOnResting?: boolean;
  extraEntries?: EnforcedRiskBook['extraEntries'];
  positionsLoaded?: boolean;
}

export const enforcedRiskBook = ({
  market = LINEAR_BTCUSDT,
  balanceInQuote = !market.isInverse && !market.info?.isQuanto,
  btcPrice,
  adjustedBalance = market.isInverse || market.info?.isQuanto ? 0.5 : 10_000,
  maxLoss = { kind: 'percentOfAdjustedBalance', value: 1 },
  bufferBps = DEFAULT_ENFORCED_RISK_BUFFER_BPS,
  positions = [],
  orders = [],
  referencePrice = 60_000,
  plannedStops,
  farthestBrackets = plannedStops ?? {},
  reduceOnlyMarket = true,
  attachedStopOnResting = true,
  extraEntries,
  positionsLoaded = true,
}: BookOptions = {}): EnforcedRiskBook => ({
  ctx: { market, balanceInQuote, btcPrice },
  policy: { kind: 'enforced', maxLoss, bufferBps },
  adjustedBalance,
  positions,
  positionsLoaded,
  orders: orders.map((order) => ({ ...order, symbol: market.symbol })),
  nativeRemaining: (order) => order.extra?.remainingNative ?? order.remaining,
  referencePrice,
  lotStep: market.precision.amount,
  plannedStops,
  farthestBrackets,
  reduceOnlyMarket,
  attachedStopOnResting,
  extraEntries,
});

export const marketBuy = (askPrice: number, nativeSize: number, extra: Partial<EnforcedRiskCandidate> = {}) => ({
  side: OrderSide.Buy,
  legs: [{ price: askPrice, nativeSize, marketFilled: true }],
  ...extra,
});

export const marketSell = (bidPrice: number, nativeSize: number, extra: Partial<EnforcedRiskCandidate> = {}) => ({
  side: OrderSide.Sell,
  legs: [{ price: bidPrice, nativeSize, marketFilled: true }],
  ...extra,
});

export const limitBuy = (price: number, nativeSize: number, extra: Partial<EnforcedRiskCandidate> = {}) => ({
  side: OrderSide.Buy,
  legs: [{ price, nativeSize, marketFilled: false }],
  ...extra,
});

/** The design's worked examples, by letter (§4.6). */
export const workedExamples = {
  /** A1: flat, planned stop 59,000, market buy at a 60,000 ask. */
  linearFirstEntry: () => enforcedRiskBook({ plannedStops: { long: 59_000 } }),
  /** A2: filled 0.089 @ 60,000, full stop at 59,000. */
  linearAddMore: (stop = 59_000) =>
    enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.089, 60_000)],
      orders: [stopOrder(PositionSide.Long, stop, 0, { id: 'stop' })],
    }),
  /** B: coin-margined inverse, 0.5 BTC adjusted balance, 1%. */
  inverseFirstEntry: () => enforcedRiskBook({ market: INVERSE_BTCUSD, plannedStops: { long: 59_000 } }),
  /** C: inverse with a fixed $300 max loss. */
  inverseFixedAmount: () =>
    enforcedRiskBook({
      market: INVERSE_BTCUSD,
      maxLoss: { kind: 'amount', value: 300 },
      plannedStops: { long: 59_000 },
    }),
  /** D: long 0.1 @ 60,000 with the stop moved up to 61,000, market at 62,000. */
  lockedProfit: () =>
    enforcedRiskBook({
      referencePrice: 62_000,
      positions: [openPosition(PositionSide.Long, 0.1, 60_000)],
      orders: [stopOrder(PositionSide.Long, 61_000, 0, { id: 'stop' })],
    }),
  /** E: long 0.1 @ 60,000, partial stop 0.05 at 59,500, full stop at 59,000. */
  ladder: (partialAt = 59_500) =>
    enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.1, 60_000)],
      orders: [
        stopOrder(PositionSide.Long, partialAt, 0.05, { id: 'partial' }),
        stopOrder(PositionSide.Long, 59_000, 0, { id: 'full' }),
      ],
    }),
  /** E, last paragraph: the "full" stop is sized at 0.05 too, so new size has no stop. */
  sizedLadder: () =>
    enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.1, 60_000)],
      orders: [
        stopOrder(PositionSide.Long, 59_500, 0.05, { id: 'partial' }),
        stopOrder(PositionSide.Long, 59_000, 0.05, { id: 'last' }),
      ],
    }),
} as const;

/** R1: long 0.2 @ 60,000 stopped at 59,000 — about $212 at risk against a $100 max. */
export const overRiskedBook = () =>
  enforcedRiskBook({
    positions: [openPosition(PositionSide.Long, 0.2, 60_000)],
    orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })],
  });
