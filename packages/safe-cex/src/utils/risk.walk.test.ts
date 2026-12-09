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
