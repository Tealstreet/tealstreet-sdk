import { describe, expect, it } from 'vitest';

import {
  type ExchangeName,
  type Market,
  type Order,
  OrderSide,
  OrderStatus,
  OrderType,
  type Position,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import { ReduceOrderLockedError } from './downSizeReduceOrder';
import { clampReduceOnlyOrder } from './prepareOrder';

const market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  isSpot: false,
  info: {},
  precision: { amount: 0.0001, price: 0.1 },
  limits: { amount: { min: 0.0001, max: 1000 }, leverage: { min: 1, max: 100 } },
} as Market;
const positions = [
  {
    symbol: 'BTCUSDT',
    side: PositionSide.Long,
    contracts: 0.4872,
    positionMode: PositionMode.OneWay,
  } as Position,
];
const plan = (id: string, type: OrderType, amount: number) =>
  ({
    id,
    symbol: 'BTCUSDT',
    type,
    side: OrderSide.Sell,
    price: type === OrderType.TakeProfit ? 60000 : 40000,
    amount,
    filled: 0,
    remaining: amount,
    status: OrderStatus.Open,
    reduceOnly: true,
  }) as Order;
const restingOrders = [plan('tp', OrderType.TakeProfit, 0.1451), plan('sl', OrderType.StopLoss, 0.1451)];
const close = { symbol: 'BTCUSDT', type: OrderType.Market, side: OrderSide.Sell, amount: 0.4872, reduceOnly: true };
const clamp = (exchangeName: ExchangeName, held = restingOrders, bitgetAccountMode?: 'classic' | 'uta') =>
  clampReduceOnlyOrder(close, {
    market,
    exchangeName,
    positions,
    restingOrders: held,
    ticker: { mark: 50000, last: 50000 } as never,
    bitgetAccountMode,
  } as never);

describe('the scripts/OEMS reduce-only clamp on a venue whose close orders lock position size', () => {
  // AGT-44: was 0.197, TP + SL summed; the pair are alternatives, so only the larger (0.1451) is held.
  it('caps a Bitget Classic close to the part its sized TP/SL plans leave free', () => {
    expect(clamp('bitget' as ExchangeName, restingOrders, 'classic').amount).toBeCloseTo(0.3421, 9);
  });

  it('refuses a Bitget Classic close the plans hold entirely', () => {
    const whole = [plan('tp', OrderType.TakeProfit, 0.4872)];
    expect(() => clamp('bitget' as ExchangeName, whole, 'classic')).toThrow(ReduceOrderLockedError);
  });

  it('leaves a downsizing venue without locks capping at the position only', () => {
    expect(clamp('hyperliquid' as ExchangeName).amount).toBeCloseTo(0.4872, 9);
  });

  // Its order amounts are native contracts and position.contracts the coin size: not nettable yet.
  it('keeps the lock off for bitgetinverse', () => {
    expect(clamp('bitgetinverse' as ExchangeName).amount).toBeCloseTo(0.4872, 9);
  });
});

// TEAL-1090 (unified account): the venue accepted several full-size stops and every close, but the app refused
// the closes as "reserved by 3 open close orders".
describe('Bitget stops and take profits hold no position size', () => {
  const stops = [
    plan('sl-1', OrderType.StopLoss, 0.4872),
    plan('sl-2', OrderType.StopLoss, 0.4872),
    plan('tp', OrderType.TakeProfit, 0.4872),
    plan('trail', OrderType.TrailingStopLoss, 0.4872),
  ];
  const limit = (amount: number) => ({ ...plan('limit', OrderType.Limit, amount), price: 60000 });

  it.each([
    ['bitget', 'uta'],
    ['bitget', undefined],
    ['bitgetusdc', 'uta'],
    ['bitgetinverse', undefined],
  ] as [ExchangeName, 'uta' | undefined][])(
    'closes the whole %s position (%s) beside several full stops, at market and at a limit',
    (exchangeName, bitgetAccountMode) => {
      expect(clamp(exchangeName, stops, bitgetAccountMode).amount).toBeCloseTo(0.4872, 9);
      const atLimit = clampReduceOnlyOrder(
        { ...close, type: OrderType.Limit, price: 55000 },
        {
          market,
          exchangeName,
          positions,
          restingOrders: stops,
          bitgetAccountMode,
        },
      );
      expect(atLimit.amount).toBeCloseTo(0.4872, 9);
    },
  );

  it('still counts resting reduce-only limits, and names only them', () => {
    expect(clamp('bitget' as ExchangeName, [...stops, limit(0.2)], 'uta').amount).toBeCloseTo(0.2872, 9);
    expect(() => clamp('bitget' as ExchangeName, [...stops, limit(0.4872)], 'uta')).toThrow(
      '0.4872 of your BTCUSDT position is reserved by 1 open close order; cancel them first',
    );
  });
});
