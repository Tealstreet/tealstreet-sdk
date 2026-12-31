import { afterEach, describe, expect, it, vi } from 'vitest';

import { FrameStore } from '../../store/frameStore';
import { Market, OrderSide, OrderStatus, OrderTimeInForce, OrderType } from '../../types';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { BitrueExchange } from '../reference/bitrue/bitrue.exchange';

const market: Market = {
  reduceOnlyMarket: false,
  id: 'E-BTC-USDT',
  symbol: 'E-BTC-USDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  contractSize: 10,
  precision: { amount: 10, price: 0.1 },
  limits: { amount: { min: 10, max: 10000 }, leverage: { min: 1, max: 100 } },
  info: { multiplier: 10 },
};
const make = () => {
  vi.useFakeTimers();
  const store = new FrameStore();
  applyReferenceFixture(
    store,
    { markets: [market] },
    store.markets.map((row) => row.symbol),
  );
  const exchange = new BitrueExchange('bitrue', { key: 'key', secret: 'secret' }, store);
  const fills = vi.fn();
  exchange.on('fill', fills);
  return { exchange, socket: exchange.privateWebsocket, store, fills };
};
const row = (z: number, status = 'PART_FILLED', extra: Record<string, unknown> = {}) => ({
  E: 100 + z,
  e: 'ORDER_TRADE_UPDATE',
  o: {
    s: 'E_BTCUSDT',
    i: '2334151155877155281',
    S: 'BUY',
    o: 'MARKET',
    x: 'TRADE',
    X: status,
    q: '100',
    z: String(z),
    l: '999',
    p: '100',
    ap: '101',
    L: '111',
    ...extra,
  },
});
/** An order this session saw before anything filled, so every fill of it is new. */
const opened = () => {
  const made = make();
  made.socket.handleOrderTradeUpdate(row(0, 'NEW', { x: 'NEW', l: undefined, L: undefined, ap: '0' }) as any);
  return made;
};
afterEach(() => vi.useRealTimers());
describe('Bitrue futures private execution contract', () => {
  // `l` and `L` are absent, so only the running average prices these.
  const averaged = (z: number, ap: string | undefined, x = 'TRADE') =>
    row(z, 'PART_FILLED', { x, ap, l: undefined, L: undefined }) as any;
  const priced = (fills: ReturnType<typeof make>['fills']) =>
    fills.mock.calls.map(([fill]) => [fill.price, fill.amount]);

  it('announces nothing that may be older than the session when it first sees an order', () => {
    const { socket, fills } = make();
    socket.handleOrderTradeUpdate(averaged(3, '110'));
    socket.handleOrderTradeUpdate(averaged(3, '110'));
    expect(fills).not.toHaveBeenCalled();
    // It is the starting point: 4 * 115 - 3 * 110.
    socket.handleOrderTradeUpdate(averaged(4, '115'));
    expect(priced(fills)).toEqual([[130, 10]]);

    const stated = make();
    stated.socket.handleOrderTradeUpdate(row(3, 'PART_FILLED', { l: '1', L: '120', ap: '110' }) as any);
    expect(priced(stated.fills)).toEqual([[120, 10]]);
  });

  it.each(['TRADE', 'NEW'])('never prices a fill from a total that went down, repeated by a %s row', (repeat) => {
    const { socket, fills } = opened();
    socket.handleOrderTradeUpdate(averaged(5, '112'));
    // 6 * 50 is below 5 * 112: no price, never 300 - 560.
    socket.handleOrderTradeUpdate(averaged(6, '50'));
    socket.handleOrderTradeUpdate(averaged(6, '50', repeat));
    socket.handleOrderTradeUpdate(averaged(7, '100'));
    // Both ends are trusted again: 8 * 101 - 7 * 100.
    socket.handleOrderTradeUpdate(averaged(8, '101'));
    expect(priced(fills)).toEqual([
      [112, 50],
      [0, 10],
      [100, 10],
      [108, 10],
    ]);
  });

  it('announces a fill without an average, and the next one at the average', () => {
    const { socket, fills } = opened();
    socket.handleOrderTradeUpdate(averaged(1, '100'));
    socket.handleOrderTradeUpdate(averaged(2, undefined));
    socket.handleOrderTradeUpdate(averaged(3, '110'));
    expect(priced(fills)).toEqual([
      [100, 10],
      [0, 10],
      [110, 10],
    ]);
  });

  it.each([
    ['LIMIT', OrderTimeInForce.GoodTillCancel],
    ['IOC', OrderTimeInForce.ImmediateOrCancel],
    ['FOK', OrderTimeInForce.FillOrKill],
    ['POST_ONLY', OrderTimeInForce.PostOnly],
  ] as const)(
    'exposes the native %s time in force when lookup finds a fresh private row',
    async (type, timeInForce) => {
      const { exchange, socket, store, fills } = make();
      const fetchOrders = vi.spyOn(exchange, 'fetchOrders').mockResolvedValue([]);
      socket.handleOrderTradeUpdate(row(0, 'NEW', { o: type, x: 'NEW', c: 'caller-bitrue-1' }) as any);
      expect(store.orders[0]).toMatchObject({ type: OrderType.Limit, timeInForce });
      expect(await exchange.findOrderByClientOrderId(market.symbol, 'caller-bitrue-1')).toMatchObject({
        found: true,
        order: { id: '2334151155877155281', timeInForce },
      });
      applyReferenceFixture(
        store,
        { orders: [{ ...store.orders[0], timeInForce: OrderTimeInForce.GoodTillCancel }] },
        store.markets.map((row) => row.symbol),
      );
      socket.handleOrderTradeUpdate(row(0, 'NEW', { o: type, x: 'NEW', c: 'caller-bitrue-1' }) as any);
      expect(store.orders[0].timeInForce).toBe(timeInForce);
      expect(fetchOrders).not.toHaveBeenCalled();
      expect(fills).not.toHaveBeenCalled();
      exchange.dispose();
    },
  );
  it('preserves a known time in force when a private delta omits that metadata', () => {
    const { exchange, socket, store } = make();
    socket.handleOrderTradeUpdate(row(0, 'NEW', { o: 'LIMIT', x: 'NEW' }) as any);
    applyReferenceFixture(
      store,
      { orders: [{ ...store.orders[0], timeInForce: OrderTimeInForce.PostOnly }] },
      store.markets.map((row) => row.symbol),
    );
    socket.handleOrderTradeUpdate(row(0, 'NEW', { o: 'LIMIT', x: 'NEW' }) as any);
    expect(store.orders[0].timeInForce).toBe(OrderTimeInForce.PostOnly);
    exchange.dispose();
  });
  it('scales native cumulative fills once, uses the execution price and derives remaining from totals', () => {
    const { socket, store, fills } = opened();
    socket.handleOrderTradeUpdate(row(2) as any);
    expect(store.orders[0]).toMatchObject({ amount: 100, filled: 20, remaining: 80 });
    socket.handleOrderTradeUpdate(row(4, 'PART_FILLED', { L: '112' }) as any);
    socket.handleOrderTradeUpdate(row(4, 'PART_FILLED', { L: '112' }) as any);
    socket.handleOrderTradeUpdate(row(3) as any);
    expect(store.orders[0]).toMatchObject({ filled: 40, remaining: 60 });
    expect(fills.mock.calls.map(([fill]) => [fill.price, fill.amount])).toEqual([
      [111, 20],
      [112, 20],
    ]);
  });
  it('retains terminal state after reconciliation and allows a final filled upgrade', () => {
    const { socket, store } = make();
    socket.handleOrderTradeUpdate(row(0, 'CANCELED', { x: 'CANCEL' }) as any);
    socket.handleOrderTradeUpdate(row(0, 'NEW', { x: 'NEW' }) as any);
    expect(store.orders[0].status).toBe(OrderStatus.Canceled);
    applyReferenceFixture(
      store,
      { orders: [] },
      store.markets.map((row) => row.symbol),
    );
    socket.handleOrderTradeUpdate(row(0, 'NEW', { x: 'NEW' }) as any);
    expect(store.orders).toEqual([]);
    socket.handleOrderTradeUpdate(row(10, 'FILLED') as any);
    socket.handleOrderTradeUpdate(row(10, 'CANCELED', { x: 'CANCEL' }) as any);
    expect(store.orders[0].status).toBe(OrderStatus.Closed);
  });
  it('derives an execution price from cumulative traded value when L is absent', () => {
    for (const first of [
      { ap: '100', L: undefined },
      { ap: '0', L: '100' },
    ]) {
      const { socket, fills } = opened();
      socket.handleOrderTradeUpdate(row(2, 'PART_FILLED', first) as any);
      socket.handleOrderTradeUpdate(row(4, 'PART_FILLED', { ap: '105', L: undefined }) as any);
      expect(fills.mock.calls.map(([fill]) => [fill.price, fill.amount])).toEqual([
        [100, 20],
        [110, 20],
      ]);
    }
  });
  it('does not re-emit executions already included in an authoritative order snapshot', () => {
    const { socket, store, fills } = make();
    applyReferenceFixture(
      store,
      {
        orders: [
          {
            id: '2334151155877155281',
            symbol: market.symbol,
            type: OrderType.Limit,
            side: OrderSide.Buy,
            status: OrderStatus.Open,
            price: 100,
            amount: 100,
            filled: 40,
            remaining: 60,
            reduceOnly: false,
            lastUpdate: 0,
          },
        ],
      },
      store.markets.map((row) => row.symbol),
    );
    socket.handleOrderTradeUpdate(row(4) as any);
    expect(fills).not.toHaveBeenCalled();
  });
  it('keeps numeric 64-bit IDs exact and echoes the private ping timestamp', () => {
    const { socket, store } = make();
    socket.onMessage({ data: JSON.stringify(row(2)).replace('"2334151155877155281"', '2334151155877155281') } as any);
    expect(store.orders[0].id).toBe('2334151155877155281');
    const send = vi.spyOn(socket, 'send').mockImplementation(() => undefined);
    socket.handlePingEvent({ event: 'ping', ts: '1635221621062' });
    expect(send).toHaveBeenCalledWith('{"event":"pong","ts":"1635221621062"}');
    expect(socket.getWatchdogStaleThresholdMs()).toBe(20000);
  });
  it('reseeds cumulative value when REST advances beyond the last stream execution', () => {
    const { socket, store, fills } = opened();
    socket.handleOrderTradeUpdate(row(1, 'PART_FILLED', { ap: '100', L: undefined }) as any);
    applyReferenceFixture(
      store,
      { orders: [{ ...store.orders[0], filled: 30, remaining: 70, info: { avgPrice: 110 } }] },
      store.markets.map((row) => row.symbol),
    );
    socket.handleOrderTradeUpdate(row(4, 'PART_FILLED', { ap: '115', L: undefined }) as any);
    expect(fills.mock.calls.map(([fill]) => [fill.price, fill.amount])).toEqual([
      [100, 10],
      [130, 10],
    ]);
  });
});
