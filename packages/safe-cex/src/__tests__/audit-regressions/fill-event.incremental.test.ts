import type { Market, OrderFillEvent } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import weexFillPrices from '../../../../../sdk-rs/venues/weex/tests/fixtures/fill-prices.json';
import { FrameStore } from '../../store/frameStore';
import { createIncrementalFills, derivedPrice } from '../../utils/incrementalFills';
import { nativeFixture } from '../cutover/nativeFixture';
import { AsterDEXExchange } from '../reference/asterdex/asterdex.exchange';
import { BybitExchange } from '../reference/bybit/bybit.exchange';
import { BybitInverseExchange } from '../reference/bybit/bybitinverse.exchange';
import { WeexExchange } from '../reference/weex/weex.exchange';

// A fill event reports THIS execution. Consumers add them up (the chaser,
// provisional positions), so a cumulative amount double-counts every partial.

const MARKET: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 100 }, leverage: { min: 1, max: 100 } },
  info: {},
};

const exchanges: Array<{ dispose: () => void }> = [];
afterEach(() => {
  for (const exchange of exchanges.splice(0)) exchange.dispose();
  vi.restoreAllMocks();
});

describe('createIncrementalFills', () => {
  it('turns cumulative fills into executions and ignores replays', () => {
    const executed = createIncrementalFills();
    expect(executed('o1', 1, 100)).toMatchObject({ qty: 1, value: 100 });
    expect(executed('o1', 3, 330)).toMatchObject({ qty: 2, value: 230 });
    expect(executed('o1', 3, 330)).toEqual({ qty: 0 });
    expect(executed('o1', 2, 200)).toEqual({ qty: 0 });
    expect(executed('o2', 5)).toEqual({ qty: 5 });
  });

  it('subtracts running totals without float noise, even far apart in size', () => {
    const executed = createIncrementalFills();
    executed('big', 100000, 1);
    expect(executed('big', 100000.1, 1.001)).toMatchObject({ qty: 0.1, value: 0.001 });
    executed('val', 1, 123456.788);
    expect(executed('val', 2, 123456.789)).toMatchObject({ qty: 1, value: 0.001 });
  });

  // The Rust engine's execution.rs pins the same table.
  const suffixPrice = (lots: number, average: number, last: number, price: number) => {
    const executed = createIncrementalFills();
    const total = lots + last;
    const running = (lots * average + last * price) / total;
    executed('o', lots, lots * average);
    const fill = executed('o', total, total * running);
    return derivedPrice(fill.value!, fill.qty, fill.relativeError);
  };

  it.each([
    [60321.413256789, 60321.7],
    [0.0000123399871, 0.00001234],
    [1.23456789, 1.2345],
    [98765.4321, 98765],
  ])('derives a clean price from running averages: %d, then %d', (average, price) => {
    for (const lots of [1, 20, 57, 111, 400, 9_999, 1_000_000])
      for (const last of [1, 2, 3, 4]) expect(suffixPrice(lots, average, last, price)).toBe(price);
  });

  it('keeps a real average between two price steps', () => {
    const real = 60321.7 + 0.1 / 3;
    for (const lots of [1, 57, 400])
      expect(Math.abs(suffixPrice(lots, 60321.413256789, 3, real) - real)).toBeLessThan(1e-7);
    expect(suffixPrice(57, 60321.413256789, 3, 60321.700001)).toBe(60321.700001);
  });

  it('gives no value while the value before this execution is unknown', () => {
    for (const unknown of [undefined, 0]) {
      const executed = createIncrementalFills();
      executed('o', 10, unknown);
      expect(executed('o', 11, 1100)).toEqual({ qty: 1 });
      expect(executed('o', 12, 1212)).toMatchObject({ qty: 1, value: 112 });
    }
  });

  it('keeps a value that went down refused until more has filled and it fits again', () => {
    const executed = createIncrementalFills();
    executed('o', 4, 400);
    expect(executed('o', 6, 300)).toEqual({ qty: 2, refused: true });
    for (const repeat of [300, 401, 720]) expect(executed('o', 6, repeat)).toEqual({ qty: 0 });
    expect(executed('o', 7, 350)).toEqual({ qty: 1, refused: true });
    expect(executed('o', 8, 1040)).toEqual({ qty: 1 });
    expect(executed('o', 10, 1400)).toMatchObject({ qty: 2, value: 360 });
  });

  it('takes a missing value from a later report of the same amount', () => {
    const executed = createIncrementalFills();
    executed('o', 10);
    expect(executed('o', 10, 1000)).toEqual({ qty: 0 });
    expect(executed('o', 11, 1111)).toMatchObject({ qty: 1, value: 111 });
  });

  it('forgets the oldest orders past its bound', () => {
    const executed = createIncrementalFills(2);
    executed('a', 1);
    executed('b', 1);
    executed('c', 1);
    expect(executed('a', 1)).toEqual({ qty: 1 });
  });
});

describe('Bybit fill events', () => {
  const frame = (status: string, cumExecQty: string, cumExecValue: string) => ({
    orderId: 'bybit-1',
    orderLinkId: '',
    symbol: 'BTCUSDT',
    side: 'Buy',
    orderType: 'Limit',
    price: '50000',
    qty: '3',
    cumExecQty,
    cumExecValue,
    avgPrice: String(Number(cumExecValue) / Number(cumExecQty)),
    leavesQty: String(3 - Number(cumExecQty)),
    orderStatus: status,
    timeInForce: 'GTC',
    positionIdx: 0,
    reduceOnly: false,
    updatedTime: '1000000',
  });

  it('reports each partial once, so the partials sum to the order', () => {
    const store = new FrameStore();
    store.apply(
      nativeFixture(
        { markets: [MARKET] },
        store.markets.map((row) => row.symbol),
      ),
    );
    const exchange = new BybitExchange('bybit', { key: 'k', secret: 's' }, store);
    exchanges.push(exchange);
    const fills: OrderFillEvent[] = [];
    exchange.on('fill', (fill: OrderFillEvent) => fills.push(fill));

    const socket = (exchange as any).privateWebsocket;
    socket.handleOrderTopic([frame('PartiallyFilled', '1', '50000')]);
    socket.handleOrderTopic([frame('PartiallyFilled', '1', '50000')]);
    socket.handleOrderTopic([frame('Filled', '3', '150400')]);

    expect(fills.map((fill) => fill.amount)).toEqual([1, 2]);
    expect(fills.reduce((sum, fill) => sum + fill.amount, 0)).toBe(3);
    // The second execution's own price, not the order's running average.
    expect(fills[1].price).toBe(50200);
  });

  // 4847.5704 / 0.058 is 83578.79999999999 in floats — the price a user saw in
  // the fill toast. Differences of cumulative fields carry the same noise.
  it('reports price and size without float noise', () => {
    const store = new FrameStore();
    store.apply(
      nativeFixture(
        { markets: [MARKET] },
        store.markets.map((row) => row.symbol),
      ),
    );
    const exchange = new BybitExchange('bybit', { key: 'k', secret: 's' }, store);
    exchanges.push(exchange);
    const fills: OrderFillEvent[] = [];
    exchange.on('fill', (fill: OrderFillEvent) => fills.push(fill));

    const socket = (exchange as any).privateWebsocket;
    socket.handleOrderTopic([{ ...frame('Filled', '0.058', '4847.5704'), orderId: 'noise-1' }]);
    socket.handleOrderTopic([{ ...frame('PartiallyFilled', '0.1', '8357.88'), orderId: 'noise-2' }]);
    socket.handleOrderTopic([{ ...frame('Filled', '0.158', '13205.4504'), orderId: 'noise-2' }]);

    expect(fills.map((fill) => [fill.amount, fill.price])).toEqual([
      [0.058, 83578.8],
      [0.1, 83578.8],
      [0.058, 83578.8],
    ]);
  });
});

describe('WEEX fill events', () => {
  // No tape covers WEEX fills; the Rust engine's account tests read the same file.
  it.each(weexFillPrices)('prices $fillValue over $fillSize at $price', ({ fillValue, fillSize, price }) => {
    const store = new FrameStore();
    const exchange = new WeexExchange('weex', { key: 'k', secret: 's', passphrase: 'p' }, store);
    exchanges.push(exchange);
    const fills: OrderFillEvent[] = [];
    exchange.on('fill', (fill: OrderFillEvent) => fills.push(fill));
    (exchange as any).privateWebsocket.handleFills({
      d: [{ id: '1', orderId: '42', symbol: 'BTCUSDT', orderSide: 'BUY', fillSize, fillValue }],
    });
    expect(fills.map((fill) => fill.price)).toEqual([price]);
  });
});

describe('Bybit inverse fill events', () => {
  // Inverse value is base coin, quantity is USD contracts: price = qty / value.
  it('prices each execution as contracts over coin, not its reciprocal', () => {
    const store = new FrameStore();
    store.apply(
      nativeFixture(
        { markets: [{ ...MARKET, id: 'BTCUSD', symbol: 'BTCUSD', quote: 'USD', isInverse: true }] },
        store.markets.map((row) => row.symbol),
      ),
    );
    const exchange = new BybitInverseExchange('bybitinverse', { key: 'k', secret: 's' }, store);
    exchanges.push(exchange);
    const fills: OrderFillEvent[] = [];
    exchange.on('fill', (fill: OrderFillEvent) => fills.push(fill));

    (exchange as any).privateWebsocket.handleOrderTopic([
      {
        orderId: 'inv-1',
        orderLinkId: '',
        symbol: 'BTCUSD',
        side: 'Buy',
        orderType: 'Limit',
        price: '50000',
        qty: '1000',
        cumExecQty: '1000',
        cumExecValue: '0.02',
        avgPrice: '50000',
        leavesQty: '0',
        orderStatus: 'Filled',
        timeInForce: 'GTC',
        positionIdx: 0,
        reduceOnly: false,
        updatedTime: '1000000',
      },
    ]);

    expect(fills).toEqual([expect.objectContaining({ amount: 1000, price: 50000 })]);
  });
});

describe('AsterDEX fill events', () => {
  it('carry the contract fields, so consumers do not read amount as NaN', () => {
    const store = new FrameStore();
    store.apply(
      nativeFixture(
        { markets: [MARKET] },
        store.markets.map((row) => row.symbol),
      ),
    );
    const exchange = new AsterDEXExchange('asterdex', { key: 'k', secret: 's' }, store);
    exchanges.push(exchange as any);
    const fills: OrderFillEvent[] = [];
    exchange.on('fill', (fill: OrderFillEvent) => fills.push(fill));

    const socket = (exchange as any).privateWebsocket;
    const handler = socket.handleOrderUpdate ?? socket.handleOrderTradeUpdate;
    expect(typeof handler).toBe('function');
    handler.call(socket, {
      o: {
        i: 7,
        s: 'BTCUSDT',
        S: 'BUY',
        X: 'PARTIALLY_FILLED',
        x: 'TRADE',
        l: '0.4',
        L: '50100',
        ap: '50000',
        z: '0.4',
        q: '1',
        o: 'LIMIT',
        p: '50000',
      },
    });

    expect(fills).toEqual([expect.objectContaining({ id: '7', orderId: '7', amount: 0.4, price: 50100 })]);
  });

  it('emits nothing for a frame on a filled order that executed nothing', () => {
    const store = new FrameStore();
    store.apply(
      nativeFixture(
        { markets: [MARKET] },
        store.markets.map((row) => row.symbol),
      ),
    );
    const exchange = new AsterDEXExchange('asterdex', { key: 'k', secret: 's' }, store);
    exchanges.push(exchange as any);
    const fills: OrderFillEvent[] = [];
    exchange.on('fill', (fill: OrderFillEvent) => fills.push(fill));
    const socket = (exchange as any).privateWebsocket;
    const handler = socket.handleOrderUpdate ?? socket.handleOrderTradeUpdate;

    handler.call(socket, {
      o: {
        i: 8,
        s: 'BTCUSDT',
        S: 'BUY',
        X: 'PARTIALLY_FILLED',
        x: 'AMENDMENT',
        l: '0',
        L: '0',
        ap: '50000',
        z: '0.4',
        q: '1',
        o: 'LIMIT',
        p: '50000',
      },
    });

    expect(fills).toEqual([]);
  });
});
