import { describe, expect, it, vi } from 'vitest';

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
import { cutText, formatAmount, ReduceOrderLockedError, type ReduceOrderLock } from './downSizeReduceOrder';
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
    onCut: vi.fn(),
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

// TEAL-1090: a unified account accepted several full-size stops and every close, but the app refused the closes as
// "reserved by 3 open close orders". Classic fills only the free part of an oversized hedge close and reports success.
describe.each([PositionMode.Hedged, PositionMode.OneWay])('Bitget stops beside a full close (%s)', (positionMode) => {
  const size = 0.4872;
  const held = [{ ...positions[0], positionMode }] as Position[];
  const stops = [
    plan('sl-1', OrderType.StopLoss, size),
    plan('sl-2', OrderType.StopLoss, size),
    plan('tp', OrderType.TakeProfit, size),
  ];
  const limit = (amount: number) => ({ ...plan('limit', OrderType.Limit, amount), price: 60000 });
  const send = (exchangeName: string, type: OrderType, restingOrders: Order[], mode: { bitgetAccountMode?: any }) =>
    clampReduceOnlyOrder(type === OrderType.Limit ? { ...close, type, price: 55000 } : close, {
      market,
      exchangeName: exchangeName as ExchangeName,
      positions: held,
      restingOrders,
      ticker: { mark: 50000, last: 50000 } as never,
      onCut: vi.fn(),
      ...mode,
    }).amount;

  describe.each([OrderType.Market, OrderType.Limit])('%s', (type) => {
    it.each(['bitget', 'bitgetusdc'])('closes the whole %s position on a detected unified account', (name) => {
      expect(send(name, type, stops, { bitgetAccountMode: 'uta' })).toBeCloseTo(size, 9);
    });

    // The last row is a caller that passes no mode at all, as mobile does until it is updated.
    it.each([
      ['classic', { bitgetAccountMode: 'classic' }],
      ['unknown', { bitgetAccountMode: undefined }],
      ['not passed (mobile)', {}],
    ])('keeps counting stops when the mode is %s', (_name, mode) => {
      expect(() => send('bitget', type, stops, mode)).toThrow(ReduceOrderLockedError);
      expect(send('bitget', type, [plan('sl', OrderType.StopLoss, 0.2)], mode)).toBeCloseTo(0.2872, 9);
    });
  });

  it('still counts resting reduce-only limits for a limit close on a unified account, and names only them', () => {
    const uta = { bitgetAccountMode: 'uta' };
    expect(send('bitget', OrderType.Limit, [...stops, limit(0.2)], uta)).toBeCloseTo(0.2872, 9);
    expect(() => send('bitget', OrderType.Limit, [...stops, limit(size)], uta)).toThrow(
      '0.4872 of your BTCUSDT position is reserved by 1 open close order; cancel them first',
    );
  });

  // Not proven free: the venue refused a trailing stop on the unified test key.
  it.each([OrderType.TrailingStopLoss, OrderType.Conditional])('still counts a %s on a unified account', (type) => {
    expect(send('bitget', OrderType.Limit, [plan('x', type, 0.2)], { bitgetAccountMode: 'uta' })).toBeCloseTo(
      0.2872,
      9,
    );
  });

  it('never counted stops on bitgetinverse', () => {
    expect(send('bitgetinverse', OrderType.Market, stops, {})).toBeCloseTo(size, 9);
  });
});

// TEAL-1174: Bitget and Bitunix fill a full-size market close and cancel the resting reduce-only limits themselves,
// but the app sent only the part it thought free and called the position closed.
describe('a full market close beside resting reduce-only orders', () => {
  const size = 0.4872;
  const limit = (amount: number, price = 60000) => ({ ...plan('limit', OrderType.Limit, amount), price }) as Order;
  const send = (
    exchangeName: string,
    restingOrders: Order[],
    {
      amount = size,
      mode,
      positionMode = PositionMode.Hedged,
    }: { amount?: number; mode?: 'classic' | 'uta'; positionMode?: PositionMode } = {},
  ) => {
    const cuts: ReduceOrderLock[] = [];
    const sent = clampReduceOnlyOrder(
      { ...close, amount },
      {
        market,
        exchangeName: exchangeName as ExchangeName,
        positions: [{ ...positions[0], positionMode }],
        restingOrders,
        ticker: { mark: 50000, last: 50000 } as never,
        bitgetAccountMode: mode,
        onCut: (cut) => cuts.push(cut),
      },
    ).amount;
    return { sent, cuts };
  };

  it.each([
    ['bitget', 'uta'],
    ['bitgetusdc', 'uta'],
    ['bitunix', undefined],
  ] as const)('sends the whole %s position, whatever rests', (name, mode) => {
    for (const held of [
      [limit(size / 2)],
      [limit(size)],
      [limit(size / 2, 49000)],
      [plan('x', OrderType.TrailingStopLoss, 0.2), limit(0.1)],
    ]) {
      // Bitunix one-way: our own request there is unmeasured, so it keeps the cut (TEAL-1520).
      for (const positionMode of name === 'bitunix'
        ? [PositionMode.Hedged]
        : [PositionMode.Hedged, PositionMode.OneWay]) {
        expect(send(name, held, { mode, positionMode })).toEqual({ sent: size, cuts: [] });
      }
    }
  });

  it('never sends more than the position', () => {
    expect(send('bitget', [limit(0.2)], { mode: 'uta', amount: 2 }).sent).toBeCloseTo(size, 9);
  });

  it.each([
    ['a partial close', { mode: 'uta', amount: 0.4 }, 0.2872],
    ['a Classic account', { mode: 'classic' }, 0.2872],
    ['an unknown account mode', {}, 0.2872],
    ['a partial close in one-way mode', { mode: 'uta', amount: 0.4, positionMode: PositionMode.OneWay }, 0.2872],
  ] as const)('leaves room for the limit, and says so, on %s', (_name, options, expected) => {
    const { sent, cuts } = send('bitget', [limit(0.2)], options);
    expect(sent).toBeCloseTo(expected, 9);
    expect(cuts).toHaveLength(1);
    expect(cutText(cuts[0], 0.0001)).toBe(
      `Reduced from ${'amount' in options ? options.amount : size} to 0.2872: ` +
        '0.2 of your BTCUSDT position is reserved by 1 open close order',
    );
  });

  it.each(['weex', 'bitrue', 'woo', 'hyperliquid', 'grvt', 'coinbase'])(
    'says when an order that fills first cuts a %s close',
    (name) => {
      const { sent, cuts } = send(name, [limit(0.2, 49000)]);
      expect(sent).toBeCloseTo(0.2872, 9);
      expect(cuts).toEqual([expect.objectContaining({ locked: 0.2, orders: 1 })]);
    },
  );

  it('reports no cut when only the position limits the order', () => {
    expect(send('hyperliquid', [limit(0.2)], { amount: 2 }).cuts).toEqual([]);
  });
});

it.each([
  [0.25, 0.25, '0.25'],
  [0.0025, 0.0025, '0.0025'],
  [0.7, 0.1, '0.7'],
  [12.34567, 0.001, '12.346'],
  [1500, 100, '1500'],
  [0.00000003, 1e-8, '3e-8'],
])('formats %s at a step of %s as %s', (amount, step, text) => expect(formatAmount(amount, step)).toBe(text));
