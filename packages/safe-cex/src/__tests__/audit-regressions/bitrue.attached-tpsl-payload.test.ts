import { describe, expect, it, vi } from 'vitest';

import { FrameStore } from '../../store/frameStore';
import {
  MarginType,
  Market,
  OrderSide,
  OrderStatus,
  OrderStopTriggerType,
  OrderType,
  Position,
  PositionMode,
  PositionSide,
} from '../../types';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { BitrueExchange } from '../reference/bitrue/bitrue.exchange';
import { ENDPOINTS } from '../reference/bitrue/bitrue.types';

const MARKET: Market = {
  reduceOnlyMarket: false,
  id: 'E-BTC-USDT',
  symbol: 'E-BTC-USDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  contractSize: 0.001,
  precision: { amount: 1, price: 0.1 },
  limits: {
    amount: { min: 1, max: 1_000 },
    leverage: { min: 1, max: 100 },
  },
  info: { minOrderMoney: 5 },
};

const POSITION: Position = {
  id: 'E-BTC-USDT-long',
  symbol: MARKET.symbol,
  side: PositionSide.Long,
  entryPrice: 60_000,
  notional: 600,
  leverage: 7,
  marginType: MarginType.Isolated,
  positionMode: PositionMode.OneWay,
  unrealizedPnl: 0,
  contracts: 0.01,
  liquidationPrice: null,
};

const createExchange = () => {
  const store = new FrameStore();
  applyReferenceFixture(
    store,
    {
      markets: [MARKET],
      positions: [POSITION],
      tickers: [{ symbol: MARKET.symbol, mark: 60_000, last: 60_000, bid: 59_999, ask: 60_001 } as any],
    },
    store.markets.map((row) => row.symbol),
  );
  return new BitrueExchange('bitrue', { key: 'test-key', secret: 'test-secret' }, store);
};

describe('audit regression: Bitrue attached TP/SL payloads', () => {
  it.each([OrderType.Limit, OrderType.StopLoss])(
    'uses a fresh ID when a %s is cancelled and replaced',
    async (type) => {
      const exchange = createExchange();
      const post = vi.fn().mockResolvedValue({ data: { code: '0', data: { orderId: 'replacement-order' } } });
      vi.spyOn(exchange, 'fetchAndSetOrders').mockResolvedValue([]);
      vi.spyOn(exchange, 'cancelOrders').mockResolvedValue(undefined);
      exchange.unlimitedXHR = { post } as any;
      await exchange.updateOrder({
        order: {
          id: 'original-order',
          lastUpdate: 1_000,
          clientOrderId: 'original-caller-id',
          symbol: MARKET.symbol,
          type,
          side: OrderSide.Sell,
          status: OrderStatus.Open,
          amount: 10,
          filled: 0,
          remaining: 0.01,
          price: 59_000,
          reduceOnly: true,
        },
        update: { price: 58_000 },
      });
      expect(post.mock.calls[0][1].clientOrderId).not.toBe('original-caller-id');
      expect(post.mock.calls[0][1].clientOrderId).toEqual(expect.any(String));
    },
  );

  it.each([
    ['long limit', OrderSide.Buy, OrderType.Limit, 'BUY'],
    ['short limit', OrderSide.Sell, OrderType.Limit, 'SELL'],
    ['long market', OrderSide.Buy, OrderType.Market, 'BUY'],
    ['short market', OrderSide.Sell, OrderType.Market, 'SELL'],
  ] as const)('sends %s TP/SL only as parent-attached trigger params', async (_name, side, type, expectedSide) => {
    const exchange = createExchange();
    const post = vi.fn().mockResolvedValue({ data: { code: '0', data: { orderId: 'server-order-id' } } });
    // Rule 5 / #3640: the retained producer refreshes through its native frame helper.
    const refetchOrders = vi.spyOn(exchange, 'fetchAndSetOrders').mockResolvedValue([]);
    exchange.unlimitedXHR = { post } as any;

    await expect(
      exchange.placeOrder({
        symbol: MARKET.symbol,
        type,
        side,
        amount: 10,
        clientOrderId: 'namespace123456789012345',
        price: type === OrderType.Limit ? 60_000 : undefined,
        stopLoss: side === OrderSide.Buy ? 59_000 : 61_000,
        takeProfit: side === OrderSide.Buy ? 61_000 : 59_000,
        slTriggerType: OrderStopTriggerType.LastPrice,
        tpTriggerType: OrderStopTriggerType.MarkPrice,
      }),
    ).resolves.toEqual([]);

    expect(post).toHaveBeenCalledTimes(1);
    const [endpoint, parent] = post.mock.calls[0] as [string, Record<string, unknown>];
    expect(endpoint).toBe(ENDPOINTS.PLACE_ORDER);
    expect(parent).toEqual(
      expect.objectContaining({
        side: expectedSide,
        open: 'OPEN',
        type: type === OrderType.Limit ? 'LIMIT' : 'MARKET',
      }),
    );
    expect(parent.clientOrderId).toBe('namespace123456789012345');
    expect(parent).not.toHaveProperty('conditionOrder');
    if (type === OrderType.Limit) {
      expect(parent.volume).toBe('10');
    } else {
      expect(parent.amount).toEqual(expect.any(Number));
      expect(parent).not.toHaveProperty('volume');
    }

    const children = parent.triggerOrderCreateParams as Array<Record<string, unknown>>;
    expect(children).toHaveLength(2);
    expect(
      new Set([parent.clientOrderId, ...children.map((child) => child.clientOrderId)].map((id) => String(id).slice(-1)))
        .size,
    ).toBe(3);
    expect(children).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          triggerType: 1,
          triggerPriceType: 1,
          triggerPrice: side === OrderSide.Buy ? 59_000 : 61_000,
          type: 'MARKET',
          price: 0,
        }),
        expect.objectContaining({
          triggerType: 2,
          triggerPriceType: 2,
          triggerPrice: side === OrderSide.Buy ? 61_000 : 59_000,
          type: 'MARKET',
          price: 0,
        }),
      ]),
    );
    for (const child of children) {
      expect(child.clientOrderId).toMatch(/^namespac/);
      expect(String(child.clientOrderId).length).toBeLessThan(32);
      expect(child.clientOrderId).not.toBe(parent.clientOrderId);
      expect(child).not.toHaveProperty('side');
      expect(child).not.toHaveProperty('open');
      expect(child).not.toHaveProperty('volume');
      expect(child).not.toHaveProperty('conditionOrder');
    }
    expect(children[0].clientOrderId).not.toBe(children[1].clientOrderId);
    expect(refetchOrders).toHaveBeenCalledWith([MARKET.symbol]);
  });

  it('does not send a sibling conditional when Bitrue rejects the parent', async () => {
    const exchange = createExchange();
    const post = vi.fn().mockResolvedValue({ data: { code: '-2019', msg: 'Parent rejected' } });
    const refetchOrders = vi.spyOn(exchange, 'fetchAndSetOrders');
    exchange.unlimitedXHR = { post } as any;

    await expect(
      exchange.placeOrder({
        symbol: MARKET.symbol,
        type: OrderType.Limit,
        side: OrderSide.Buy,
        amount: 10,
        price: 60_000,
        stopLoss: 59_000,
      }),
    ).rejects.toThrow('Parent rejected');

    expect(post).toHaveBeenCalledTimes(1);
    expect(refetchOrders).not.toHaveBeenCalled();
  });
});

describe('Bitrue protective caller IDs', () => {
  it('honors the caller ID on a standalone close stop with a redundant trigger', async () => {
    const exchange = createExchange();
    const post = vi.fn().mockResolvedValue({ data: { code: '0', data: { orderId: 'stop-id' } } });
    vi.spyOn(exchange, 'fetchAndSetOrders').mockResolvedValue([]);
    exchange.unlimitedXHR = { post } as any;
    await exchange.placeOrder({
      symbol: MARKET.symbol,
      type: OrderType.StopLoss,
      side: OrderSide.Sell,
      amount: 10,
      price: 59000,
      triggerPrice: 59000,
      reduceOnly: true,
      clientOrderId: 'protective123456789012345',
    });
    expect(post.mock.calls[0][1]).toMatchObject({
      clientOrderId: 'protective123456789012345',
      conditionOrder: true,
      open: 'CLOSE',
    });
  });
});
