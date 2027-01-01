import { describe, expect, it } from 'vitest';

import {
  type ExchangeName,
  type Market,
  type Order,
  OrderSide,
  OrderStatus,
  OrderType,
  type PlaceOrderOpts,
  type Position,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import { BatchOrderLeftOutError, cutText } from './downSizeReduceOrder';
import { clampReduceOnlyOrder } from './prepareOrder';

const market = {
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  contractSize: 1,
  info: {},
  precision: { amount: 0.1, price: 0.1 },
  limits: { amount: { min: 0.1, max: 1000 } },
} as Market;
const position = (side: PositionSide, contracts = 10) =>
  ({ symbol: 'BTCUSDT', side, contracts, positionMode: PositionMode.Hedged }) as Position;
/** Two of the position, resting where they fill first. */
const ahead = {
  id: 'ahead',
  symbol: 'BTCUSDT',
  type: OrderType.Limit,
  side: OrderSide.Sell,
  price: 49_000,
  amount: 2,
  filled: 0,
  status: OrderStatus.Open,
  reduceOnly: true,
} as Order;
const order = (amount: number, more: Partial<PlaceOrderOpts> = {}): PlaceOrderOpts => ({
  symbol: 'BTCUSDT',
  type: OrderType.Market,
  side: OrderSide.Sell,
  amount,
  reduceOnly: true,
  ...more,
});

/** One call's orders, in turn, as every multi-order path sizes them. */
const send = (
  orders: PlaceOrderOpts[],
  {
    resting = [ahead],
    exchangeName = 'hyperliquid',
    bitget,
  }: { resting?: Order[]; exchangeName?: string; bitget?: 'uta' } = {},
) => {
  const batch: PlaceOrderOpts[] = [];
  const said: string[] = [];
  for (const one of orders) {
    try {
      clampReduceOnlyOrder(one, {
        market,
        exchangeName: exchangeName as ExchangeName,
        positions: [position(PositionSide.Long), position(PositionSide.Short)],
        restingOrders: resting,
        ticker: { mark: 50_000, last: 50_000 } as never,
        bitgetAccountMode: bitget,
        batch,
        onCut: (cut) => said.push(cutText(cut, 0.1)),
      });
    } catch (error) {
      if (!(error instanceof BatchOrderLeftOutError)) throw error;
      said.push(error.message);
    }
  }
  return { sent: batch.map(({ amount }) => amount), said };
};
const CUT =
  'Reduced from 3 to 2: 8 of your BTCUSDT position is reserved by 1 open close order and 2 earlier orders of this batch';

// TEAL-1534: the orders of one call are in no order list yet, so each one counts for the next.
describe('the closes of one call', () => {
  it('are unchanged when they fit together', () => {
    expect(send([order(2), order(2), order(4)])).toEqual({ sent: [2, 2, 4], said: [] });
  });

  it('add up to what is free, and say one cut', () => {
    expect(send([order(3), order(3), order(3)])).toEqual({ sent: [3, 3, 2], said: [CUT] });
  });

  it('leave out one the earlier ones left nothing for, and name it', () => {
    expect(send([order(3), order(3), order(3), order(3)])).toEqual({
      sent: [3, 3, 2],
      said: [
        CUT,
        'Order of 3 not sent: 10 of your BTCUSDT position is reserved by 1 open close order and 3 earlier orders of this batch',
      ],
    });
  });

  it('count each other at any price', () => {
    const rung = (price: number) => order(4, { type: OrderType.Limit, price });
    for (const prices of [
      [51_000, 52_000, 53_000],
      [53_000, 52_000, 51_000],
    ])
      expect(send(prices.map(rung), { resting: [] }).sent).toEqual([4, 4, 2]);
  });

  it('do not count across the two sides of a hedge', () => {
    const buy = order(10, { side: OrderSide.Buy });
    expect(send([order(10), buy], { resting: [] })).toEqual({ sent: [10, 10], said: [] });
  });

  it('keep the full size of a stop and a take profit sent with them', () => {
    const exits = [
      order(10, { type: OrderType.TakeProfit, price: 60_000 }),
      order(10, { type: OrderType.StopLoss, price: 40_000 }),
    ];
    expect(send([...exits, order(10)], { resting: [] })).toEqual({ sent: [10, 10, 10], said: [] });
  });

  // These give way to one close of the whole position, not to several that only add up to it.
  it('keep to what is free on Bitget Unified too', () => {
    const account = { exchangeName: 'bitget', bitget: 'uta' } as const;
    expect(send([order(10)], account).sent).toEqual([10]);
    expect(send([order(5), order(5)], account).sent).toEqual([5, 3]);
    expect(send([order(10), order(10)], account).sent).toEqual([10]);
  });

  // Alone for its coin and side it goes as asked, for the exchange to decide, as a single order does.
  it('send the first one by the rule for a single order', () => {
    const all = { ...ahead, amount: 10 };
    expect(send([order(3)], { resting: [all] })).toEqual({ sent: [3], said: [] });
  });
});
