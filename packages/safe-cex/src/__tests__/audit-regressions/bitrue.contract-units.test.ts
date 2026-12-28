import { afterEach, expect, it, vi } from 'vitest';

import { fillEventUnits } from '../../exchanges/fillEventUnits';
import { FrameStore } from '../../store/frameStore';
import { MarginType, OrderSide, OrderType, PositionMode, PositionSide } from '../../types';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { BitrueExchange } from '../reference/bitrue/bitrue.exchange';

const symbol = 'E-BTC-USDT';
/** Contract sizes on Bitrue's public list, from a fraction of a coin to many. */
const SIZES = [0.0001, 0.001, 0.1, 0.3, 1, 3, 25, 100, 1000];

const setup = async (multiplier: number) => {
  const store = new FrameStore();
  const exchange = new BitrueExchange('bitrue', { key: 'test-key', secret: 'test-secret' }, store);
  const post = vi.fn().mockResolvedValue({ data: { code: '0', data: { orderId: '456' } } });
  const listed = {
    symbol,
    pricePrecision: 1,
    multiplier,
    minOrderVolume: 1,
    maxMarketVolume: 1_200_000,
    minOrderMoney: 5,
    status: 1,
  };
  exchange.unlimitedXHR = { get: vi.fn().mockResolvedValue({ data: [listed] }), post } as any;
  exchange.xhr = { post } as any;
  vi.spyOn(exchange, 'callMethodInWorker').mockResolvedValue([]);
  const [market] = await exchange.fetchMarkets();
  applyReferenceFixture(
    store,
    {
      markets: [market],
      positions: [
        {
          id: 'long',
          symbol,
          side: PositionSide.Long,
          entryPrice: 2000,
          notional: 0,
          leverage: 7,
          marginType: MarginType.Cross,
          positionMode: PositionMode.OneWay,
          unrealizedPnl: 0,
          contracts: 500 * multiplier,
          liquidationPrice: null,
        } as any,
      ],
      tickers: [{ symbol, mark: 2000, last: 2000, bid: 1999, ask: 2001 } as any],
    },
    [symbol],
  );
  return { exchange, market, post };
};
afterEach(() => vi.restoreAllMocks());

it.each(SIZES)('publishes and sends whole contracts of %s coins', async (multiplier) => {
  const { exchange, market, post } = await setup(multiplier);
  expect(market).toMatchObject({
    contractSize: multiplier,
    precision: { amount: 1 },
    limits: { amount: { min: 1, max: 1_200_000 } },
  });
  for (const [type, side, reduceOnly] of [
    [OrderType.Limit, OrderSide.Buy, false],
    [OrderType.StopLoss, OrderSide.Sell, true],
    [OrderType.Market, OrderSide.Sell, true],
  ] as const)
    for (const amount of [1, 40, 130]) {
      post.mockClear();
      await exchange.placeOrder({ symbol, type, side, amount, price: 1800, reduceOnly });
      expect(post.mock.calls.map((call) => call[1].volume)).toEqual([String(amount)]);
    }
});

it.each([
  [0.0001, 130, 26.0667],
  [0.001, 40, 80.6667],
  [100, 1, 266_666.6667],
])('spends what the contracts are worth on an opening market order (%s coins)', async (multiplier, amount, money) => {
  const { exchange, post } = await setup(multiplier);
  await exchange.placeOrder({ symbol, type: OrderType.Market, side: OrderSide.Buy, amount });
  expect(post.mock.calls.map((call) => call[1].amount)).toEqual([money]);
});

it('counts fills in coins, as the engine emits them', () => {
  expect(fillEventUnits('bitrue')).toBe('base');
});
