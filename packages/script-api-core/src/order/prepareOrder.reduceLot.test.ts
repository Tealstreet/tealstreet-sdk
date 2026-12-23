import type { ExchangeName, Market, Order, PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { describe, expect, it } from 'vitest';
import { downSizeReduceOrder } from './downSizeReduceOrder';
import { clampReduceOnlyOrder } from './prepareOrder';

const PRICE = 100;

/** `size` coins per contract; `step` as the venue publishes it. */
const marketOf = (size: number, step: number): Market => ({
  reduceOnlyMarket: false,
  id: 'X',
  symbol: 'X',
  base: 'X',
  quote: 'USD',
  active: true,
  isSpot: false,
  info: {},
  contractSize: size,
  precision: { amount: step, price: 0.01 },
  limits: { amount: { min: step, max: 1e9 }, leverage: { min: 1, max: 10 } },
});

const longOf = (contracts: number, size: number): Position => ({
  id: 'p',
  symbol: 'X',
  side: PositionSide.Long,
  entryPrice: PRICE,
  notional: contracts * size * PRICE,
  leverage: 1,
  unrealizedPnl: 0,
  contracts: contracts * size,
  liquidationPrice: 0,
  positionMode: PositionMode.OneWay,
});

const closeOf = (amount: number): PlaceOrderOpts => ({
  symbol: 'X',
  type: OrderType.Market,
  side: OrderSide.Sell,
  amount,
  reduceOnly: true,
});

/** A resting close in front of the new one; order rows carry coins. */
const aheadOf = (contracts: number, size: number): Order => ({
  id: 'ahead',
  symbol: 'X',
  type: OrderType.Limit,
  side: OrderSide.Sell,
  status: OrderStatus.Open,
  price: PRICE - 1,
  amount: contracts * size,
  filled: 0,
  remaining: contracts * size,
  reduceOnly: true,
});

const sent = (
  exchangeName: ExchangeName,
  market: Market,
  amount: number,
  held: number,
  restingOrders: Order[] = [],
): number =>
  clampReduceOnlyOrder(closeOf(amount), {
    market,
    exchangeName,
    positions: [longOf(held, market.contractSize ?? 1)],
    restingOrders,
    ticker: { mark: PRICE, last: PRICE } as never,
  }).amount;

// Coinbase dated futures: whole contracts, a published step of 1 contract, positions and orders in coin.
describe.each([
  ['BIP', 0.01],
  ['ETP', 0.1],
  ['one coin', 1],
  ['SLP', 5],
])('a Coinbase dated future of %s (%d coins per contract)', (_name, size) => {
  const market = marketOf(size, 1);

  it.each([
    [5, 14],
    [7, 14],
    [14, 14],
    [50, 60],
    [60, 60],
    [60, 500],
    [140, 500],
  ])('sends a close of %d of %d contracts as asked', (amount, held) => {
    expect(sent('coinbase', market, amount, held)).toBe(amount);
  });

  it('cuts a close larger than the position to the position', () => {
    expect(sent('coinbase', market, 20, 14)).toBe(14);
  });

  it('leaves room for a resting close in front', () => {
    expect(sent('coinbase', market, 14, 14, [aheadOf(5, size)])).toBe(9);
    expect(sent('coinbase', market, 60, 500, [aheadOf(10, size)])).toBe(50);
  });
});

describe('venues whose reduce-only orders are not downsized', () => {
  it.each([
    ['okx', 0.01, 0.01],
    ['okx', 1000, 0.01],
    ['kucoin', 0.01, 1],
    ['kucoin', 100, 1],
    ['blofin', 0.001, 0.1],
    ['blofin', 1000, 0.01],
  ] as [ExchangeName, number, number][])('%s (%d coins per contract) sends what was asked', (venue, size, step) => {
    for (const amount of [0.6, 1.4, 60, 140, 600]) {
      expect(sent(venue, marketOf(size, step), amount, 500, [aheadOf(10, size)])).toBe(amount);
    }
  });
});

describe('MEXC, whose published step is already in coin', () => {
  it.each([0.0001, 0.01, 100])('keeps whole-contract closes and refuses the rest (%d coins)', (size) => {
    const market = marketOf(size, size);
    for (const amount of [5, 14, 60, 140]) expect(sent('mexc', market, amount, 500)).toBe(amount);
    expect(() => sent('mexc', market, 0.6, 500)).toThrow('not a multiple of lot step');
    expect(() => sent('mexc', market, 60, 500, [aheadOf(10, size)])).toThrow('downsizing would send 50');
  });
});

it('compares an inverse close with its position in the same quote units', () => {
  const inverse = { ...marketOf(100, 1), isInverse: true };
  const run = (amount: number) => downSizeReduceOrder(inverse, closeOf(amount), [longOf(5, 100)], [], PRICE).amount;
  expect(run(60)).toBe(60);
  expect(run(600)).toBe(500);
});
