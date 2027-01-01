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
import type { ReduceOrderLock } from './downSizeReduceOrder';
import { clampReduceOnlyOrder } from './prepareOrder';

const SIZE = 1;
const STOP = 0.4;
const LIMIT = 0.3;
const LAST = 50000;
const market = {
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  isSpot: false,
  // One contract is one coin, so sizes read the same on MEXC, which refuses an unknown contract size.
  contractSize: 1,
  info: {},
  precision: { amount: 0.0001, price: 0.1 },
  limits: { amount: { min: 0.0001, max: 1000 }, leverage: { min: 1, max: 100 } },
} as Market;

const resting = (type: OrderType, amount: number, price: number) =>
  ({
    id: `${type}-${price}`,
    symbol: 'BTCUSDT',
    type,
    side: OrderSide.Sell,
    price,
    amount,
    filled: 0,
    remaining: amount,
    status: OrderStatus.Open,
    reduceOnly: true,
  }) as Order;
const stop = resting(OrderType.StopLoss, STOP, 45000);
const takeProfitLimit = resting(OrderType.Limit, LIMIT, 60000);
/** Priced through the market, so it fills before the close does. */
const limitAhead = resting(OrderType.Limit, LIMIT, 49000);

type Account = { mode?: PositionMode; bitget?: 'classic' | 'uta' };

/** A market close of a long, full unless sized: what goes to the exchange, and what the trader is told was cut. */
const close = (
  exchangeName: string,
  held: Order[],
  { mode = PositionMode.Hedged, bitget }: Account = {},
  amount = SIZE,
) => {
  const cuts: ReduceOrderLock[] = [];
  const sent = clampReduceOnlyOrder(
    { symbol: 'BTCUSDT', type: OrderType.Market, side: OrderSide.Sell, amount, reduceOnly: true },
    {
      market,
      exchangeName: exchangeName as ExchangeName,
      positions: [{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: SIZE, positionMode: mode } as Position],
      restingOrders: held,
      ticker: { mark: LAST, last: LAST } as never,
      bitgetAccountMode: bitget,
      onCut: (cut) => cuts.push(cut),
    },
  ).amount;
  return { sent, cuts };
};

// One row per exchange family. Nothing here says the exchange fills the whole close beside resting
// orders; that is measured or documented per exchange in docs/reduce-only-market.md.
const SENT_WHOLE = [
  'binance',
  'binanceinverse',
  'bybit',
  'bybitinverse',
  'okx',
  'kucoin',
  'kraken',
  'bingx',
  'blofin',
  'phemex',
  'hyperliquid',
  'asterdex',
  'apexomni',
  'paradex',
  'lighter',
  'backpack',
  'orderly',
  'derive',
  'cryptocom',
  'grvt',
  'woo',
  'bitrue',
  'weex',
  'mexc',
  'coinbase',
  'bitgetinverse',
];

describe.each([PositionMode.Hedged, PositionMode.OneWay])(
  'a full market close beside a stop and a limit (%s)',
  (mode) => {
    it.each(SENT_WHOLE)('is sent whole on %s', (name) => {
      expect(close(name, [stop, takeProfitLimit], { mode })).toEqual({ sent: SIZE, cuts: [] });
    });
  },
);

describe('Bitget and Bitunix', () => {
  it.each([
    ['bitunix', { mode: PositionMode.Hedged }],
    ['bitunix', { mode: PositionMode.OneWay }],
    ['bitget', { mode: PositionMode.Hedged, bitget: 'uta' }],
    ['bitgetusdc', { mode: PositionMode.Hedged, bitget: 'uta' }],
    ['bitget', { mode: PositionMode.OneWay, bitget: 'uta' }],
    ['bitgetusdc', { mode: PositionMode.OneWay, bitget: 'uta' }],
  ] as const)('sends it whole on %s %o', (name, account) => {
    expect(close(name, [stop, takeProfitLimit], account)).toEqual({ sent: SIZE, cuts: [] });
  });

  // Classic fills only what resting close orders leave, so the rest stays open and must be named.
  it.each([
    ['Classic, hedge mode', { mode: PositionMode.Hedged, bitget: 'classic' }, STOP],
    ['Classic, one-way mode', { mode: PositionMode.OneWay, bitget: 'classic' }, STOP],
    ['an undetected account', { mode: PositionMode.Hedged }, STOP],
  ] as const)('cuts it, and says so, on %s', (_name, account, held) => {
    const { sent, cuts } = close('bitget', [stop, takeProfitLimit], account);
    expect(sent).toBeCloseTo(SIZE - held, 9);
    expect(cuts).toEqual([expect.objectContaining({ locked: held, total: SIZE })]);
  });
});

// An order priced through the market fills first. Unified Bitget was measured to fill the whole close beside any
// resting order, in both modes. Bitunix was in hedge mode only: its one-way close keeps the cut, and says so.
it.each([
  ['bitget', { mode: PositionMode.Hedged, bitget: 'uta' }, true],
  ['bitget', { mode: PositionMode.OneWay, bitget: 'uta' }, true],
  ['bitunix', { mode: PositionMode.Hedged }, true],
  ['bitunix', { mode: PositionMode.OneWay }, false],
] as const)('beside a limit that fills first, %s %o goes whole: %s', (name, account, whole) => {
  const { sent, cuts } = close(name, [stop, takeProfitLimit, limitAhead], account);
  expect(sent).toBeCloseTo(whole ? SIZE : SIZE - LIMIT, 9);
  expect(cuts).toEqual(whole ? [] : [expect.objectContaining({ locked: LIMIT, orders: 1 })]);
});

// The only cut outside Bitget: an order priced through the market, which fills first.
it.each(['weex', 'bitrue', 'woo', 'hyperliquid', 'grvt', 'coinbase', 'bitgetinverse'])(
  'leaves room on %s only for a limit that fills first, and says so',
  (name) => {
    const { sent, cuts } = close(name, [stop, takeProfitLimit, limitAhead]);
    expect(sent).toBeCloseTo(SIZE - LIMIT, 9);
    expect(cuts).toEqual([expect.objectContaining({ locked: LIMIT, orders: 1 })]);
  },
);

// TEAL-1534: resting orders used to come off the size asked for, so a close of 0.5 beside a resting 0.3 went out as 0.2,
// though 0.7 of the position was free.
describe.each(['weex', 'bitrue', 'woo', 'hyperliquid', 'grvt', 'coinbase', 'bitgetinverse', 'bitunix', 'mexc'])(
  'a partial close on %s with 0.3 of 1 taken by an order that fills first',
  (name) => {
    const free = SIZE - LIMIT;
    it.each([
      ['enough is free', 0.5],
      ['just enough is free', free],
    ])('keeps its size when %s', (_case, amount) => {
      const { sent, cuts } = close(name, [limitAhead], {}, amount);
      expect(sent).toBeCloseTo(amount, 9);
      expect(cuts).toEqual([]);
    });

    it('sends the free part when it does not fit, and says so', () => {
      if (name === 'mexc') {
        expect(() => close(name, [limitAhead], {}, 0.8)).toThrow('cancel conflicting orders');
        return;
      }
      const { sent, cuts } = close(name, [limitAhead], {}, 0.8);
      expect(sent).toBeCloseTo(free, 9);
      expect(cuts).toEqual([expect.objectContaining({ requested: 0.8, locked: LIMIT, orders: 1 })]);
    });

    it('goes out as asked when nothing is free, for the exchange to decide', () => {
      const all = resting(OrderType.Limit, SIZE, 49000);
      expect(close(name, [all], {}, 0.2)).toEqual({ sent: 0.2, cuts: [] });
    });
  },
);

it('keeps a partial close that fits beside what Bitget Classic holds', () => {
  const classic = { bitget: 'classic' } as const;
  expect(close('bitget', [stop], classic, 0.5)).toEqual({ sent: 0.5, cuts: [] });
  expect(close('bitget', [stop], classic, 0.8).sent).toBeCloseTo(SIZE - STOP, 9);
});
