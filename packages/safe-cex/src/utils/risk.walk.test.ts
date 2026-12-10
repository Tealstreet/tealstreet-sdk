import { describe, expect, it } from 'vitest';

import {
  Market,
  Order,
  OrderSide,
  OrderStatus,
  OrderType,
  Position,
  PositionMode,
  PositionSide,
  Ticker,
} from '../types';
import { calculateOrdersRisk, walkLossDirection } from './risk';

const market = { symbol: 'BTCUSDT', takerFee: 0.0005, makerFee: 0.0002 } as Market;
const ticker = { symbol: 'BTCUSDT', last: 60_000 } as Ticker;

const order = (overrides: Partial<Order>): Order => ({
  id: 'o',
  status: OrderStatus.Open,
  symbol: 'BTCUSDT',
  type: OrderType.Limit,
  side: OrderSide.Buy,
  price: 0,
  amount: 1,
  filled: 0,
  remaining: 1,
  reduceOnly: false,
  lastUpdate: 0,
  ...overrides,
});

const position = (overrides: Partial<Position>): Position => ({
  id: 'p',
  symbol: 'BTCUSDT',
  side: PositionSide.Long,
  entryPrice: 60_000,
  notional: 6_000,
  leverage: 10,
  positionMode: PositionMode.OneWay,
  unrealizedPnl: 0,
  realizedPnl: 0,
  contracts: 0.1,
  liquidationPrice: 0,
  lastUpdate: 0,
  ...overrides,
});

// A long with a loss-side limit entry, a partial stop and a full stop beneath it.
const ladder = [
  order({ id: 'entry', price: 59_800, amount: 0.05, remaining: 0.05 }),
  order({
    id: 'partial',
    type: OrderType.StopLoss,
    side: OrderSide.Sell,
    price: 59_500,
    amount: 0.05,
    remaining: 0.05,
    reduceOnly: true,
  }),
  order({
    id: 'full',
    type: OrderType.StopLoss,
    side: OrderSide.Sell,
    price: 59_000,
    amount: 0,
    remaining: 0,
    reduceOnly: true,
  }),
  order({ id: 'beyond', price: 58_000, amount: 0.02, remaining: 0.02 }),
];

describe('calculateOrdersRisk loss walk (pinned across the walkLossDirection extraction)', () => {
  it('keeps every loss-side profile byte-for-byte', () => {
    const risk = calculateOrdersRisk([market], [ticker], [position({})], ladder);
    expect(risk).toMatchInlineSnapshot(`
      {
        "entry": [
          {
            "fee": 0.598,
            "orderLinePosSide": "long",
            "orderLineText": "UPnL: -20.00",
            "orderPnl": 0,
            "positionSize": 0.15000000000000002,
            "rollingUnrealizedPnl": -20,
            "totalRealizedPnl": 0,
          },
        ],
        "full": [
          {
            "fee": 2.9500000000000006,
            "isLookingLikeAFullStop": true,
            "orderLinePosSide": "long",
            "orderLineText": "PnL: -115.00",
            "orderPnl": -93.33333333333212,
            "positionSize": 0,
            "rollingUnrealizedPnl": -93.33333333333212,
            "totalRealizedPnl": -114.99999999999818,
          },
        ],
        "partial": [
          {
            "fee": 0.595,
            "orderLinePosSide": "long",
            "orderLineText": "RPnL: -21.67 UPnL: -65.00",
            "orderPnl": -21.66666666666606,
            "positionSize": 0.10000000000000002,
            "rollingUnrealizedPnl": -64.9999999999982,
            "totalRealizedPnl": -21.66666666666606,
          },
        ],
      }
    `);
  });
});

describe('calculateOrdersRisk parity across the branches the walk replaced', () => {
  // Each snapshot was generated against the pre-extraction risk.ts (merge base); sizes are
  // chosen so `sizeBefore - sizeAfter` does not round-trip in floating point.
  const stop = (overrides: Partial<Order>) =>
    order({ type: OrderType.StopLoss, side: OrderSide.Sell, reduceOnly: true, ...overrides });

  it('prices a reduce-only partial stop fee from its own size', () => {
    const risk = calculateOrdersRisk(
      [market],
      [ticker],
      [position({})],
      [
        stop({ id: 'tenth', price: 59_500, amount: 0.01, remaining: 0.01 }),
        stop({ id: 'odd', price: 59_400, amount: 0.03, remaining: 0.03 }),
        stop({ id: 'full', price: 59_000, amount: 0, remaining: 0 }),
      ],
    );
    expect(risk).toMatchInlineSnapshot(`
      {
        "full": [
          {
            "fee": 1.7700000000000005,
            "isLookingLikeAFullStop": true,
            "orderLinePosSide": "long",
            "orderLineText": "PnL: -83.00",
            "orderPnl": -60.00000000000001,
            "positionSize": 0,
            "rollingUnrealizedPnl": -60.00000000000001,
            "totalRealizedPnl": -83,
          },
        ],
        "odd": [
          {
            "fee": 0.3564,
            "orderLinePosSide": "long",
            "orderLineText": "RPnL: -18.00 UPnL: -54.00",
            "orderPnl": -18,
            "positionSize": 0.06000000000000001,
            "rollingUnrealizedPnl": -54.00000000000001,
            "totalRealizedPnl": -23,
          },
        ],
        "tenth": [
          {
            "fee": 0.119,
            "orderLinePosSide": "long",
            "orderLineText": "RPnL: -5.00 UPnL: -50.00",
            "orderPnl": -5,
            "positionSize": 0.09000000000000001,
            "rollingUnrealizedPnl": -50,
            "totalRealizedPnl": -5,
          },
        ],
      }
    `);
  });

  it('keeps a short ladder ending at a sized trailing stop', () => {
    const risk = calculateOrdersRisk(
      [market],
      [ticker],
      [position({ side: PositionSide.Short, contracts: -1.1, notional: 66_000 })],
      [
        order({ id: 'entry', side: OrderSide.Sell, price: 60_300, amount: 0.7, remaining: 0.7 }),
        stop({ id: 'partial', side: OrderSide.Buy, price: 60_500, amount: 0.3, remaining: 0.3 }),
        stop({ id: 'trail', side: OrderSide.Buy, type: OrderType.TrailingStopLoss, price: 61_000, amount: 0.2 }),
        stop({ id: 'after', side: OrderSide.Buy, price: 61_500, amount: 0, remaining: 0 }),
      ],
    );
    expect(risk).toMatchInlineSnapshot(`
      {
        "entry": [
          {
            "fee": 8.442,
            "orderLinePosSide": "short",
            "orderLineText": "UPnL: -330.00",
            "orderPnl": 0,
            "positionSize": 1.8,
            "rollingUnrealizedPnl": -330,
            "totalRealizedPnl": 0,
          },
        ],
        "partial": [
          {
            "fee": 3.63,
            "orderLinePosSide": "short",
            "orderLineText": "RPnL: -115.00 UPnL: -690.00",
            "orderPnl": -115.00000000000072,
            "positionSize": 1.5,
            "rollingUnrealizedPnl": -690.0000000000044,
            "totalRealizedPnl": -115.00000000000072,
          },
        ],
        "trail": [
          {
            "fee": 45.75,
            "isLookingLikeAFullStop": true,
            "orderLinePosSide": "short",
            "orderLineText": "PnL: -1,440.00",
            "orderPnl": -1325.0000000000036,
            "positionSize": 0,
            "rollingUnrealizedPnl": -1325.0000000000036,
            "totalRealizedPnl": -1440.0000000000043,
          },
        ],
      }
    `);
  });

  it('keeps a non-reduce-only trigger that flips the position', () => {
    const risk = calculateOrdersRisk(
      [market],
      [ticker],
      [position({ contracts: 0.3 })],
      [
        stop({ id: 'flip', price: 59_500, amount: 0.7, remaining: 0.7, reduceOnly: false }),
        order({ id: 'beyond', price: 59_000, amount: 0.1, remaining: 0.1 }),
      ],
    );
    expect(risk).toMatchInlineSnapshot(`
      {
        "flip": [
          {
            "fee": 8.33,
            "orderLinePosSide": "long",
            "orderLineText": "PnL: -150.00",
            "orderPnl": -150,
            "positionSize": -0.39999999999999997,
            "rollingUnrealizedPnl": -150,
            "totalRealizedPnl": -150,
          },
        ],
      }
    `);
  });

  it('skips a symbol with no price and walks both sides of a flat one-way book', () => {
    const risk = calculateOrdersRisk(
      [market],
      [ticker],
      [
        position({ contracts: 0, notional: 0 }),
        position({ id: 'q', symbol: 'ETHUSDT', contracts: 1.1, entryPrice: 3_000 }),
      ],
      [
        order({ id: 'buy', price: 59_700, amount: 0.3, remaining: 0.3 }),
        order({ id: 'sell', side: OrderSide.Sell, price: 60_400, amount: 0.3, remaining: 0.3 }),
        stop({ id: 'noPrice', symbol: 'ETHUSDT', price: 2_900, amount: 0.3, remaining: 0.3 }),
      ],
    );
    expect(risk).toMatchInlineSnapshot(`
      {
        "buy": [
          {
            "fee": 3.582,
            "orderLinePosSide": "long",
            "orderLineText": "Opens Long",
            "orderPnl": 0,
            "positionSize": 0.3,
            "rollingUnrealizedPnl": -0,
            "totalRealizedPnl": 0,
          },
        ],
        "sell": [
          {
            "fee": 3.624,
            "orderLinePosSide": "short",
            "orderLineText": "Opens Short",
            "orderPnl": 0,
            "positionSize": 0.3,
            "rollingUnrealizedPnl": -0,
            "totalRealizedPnl": 0,
          },
        ],
      }
    `);
  });
});

describe('walkLossDirection', () => {
  it('re-averages entries, closes partial slices and ends at the full stop', () => {
    const steps = walkLossDirection({ size: 0.1, entryPrice: 60_000 }, ladder);
    expect(steps.map(({ order: o, ...step }) => ({ id: o.id, ...step }))).toEqual([
      { id: 'entry', kind: 'entry', entryBefore: 60_000, sizeBefore: 0.1, realized: 0, sizeAfter: 0.15000000000000002 },
      {
        id: 'partial',
        kind: 'partialStop',
        entryBefore: 59_933.33333333332,
        sizeBefore: 0.15000000000000002,
        realized: 0.05,
        sizeAfter: 0.10000000000000002,
      },
      {
        id: 'full',
        kind: 'fullStop',
        entryBefore: 59_933.33333333332,
        sizeBefore: 0.10000000000000002,
        realized: 0.10000000000000002,
        sizeAfter: 0,
      },
    ]);
  });

  it('reads sizes through the accessor, so callers can walk native units', () => {
    const native = new Map([
      ['entry', 3],
      ['partial', 2],
    ]);
    const steps = walkLossDirection({ size: 10, entryPrice: 60_000 }, ladder.slice(0, 2), (o) => native.get(o.id) ?? 0);
    expect(steps.map((s) => [s.kind, s.sizeAfter])).toEqual([
      ['entry', 13],
      ['partialStop', 11],
    ]);
  });

  it('stops walking once partial stops have closed everything', () => {
    const steps = walkLossDirection({ size: 0.05, entryPrice: 60_000 }, ladder.slice(1));
    expect(steps.map((s) => s.order.id)).toEqual(['partial']);
    expect(steps[0].sizeAfter).toBe(0);
  });
});
