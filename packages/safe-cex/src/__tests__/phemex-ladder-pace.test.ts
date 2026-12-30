import { afterEach, expect, it, vi } from 'vitest';

import { FrameStore } from '../store/frameStore';
import { OrderSide, OrderType } from '../types';
import { PhemexExchange } from './reference/phemex/phemex.exchange';

afterEach(() => vi.useRealTimers());

// TEAL-1219: the Rust engine's ladder pace is held by `trading/long_ladder.rs`; this is the reference's.
const sentAt = async (place: (exchange: PhemexExchange) => Promise<string[]>, lots: number) => {
  vi.useFakeTimers();
  const exchange = new PhemexExchange('phemex' as any, { key: 'k', secret: 's' } as any, new FrameStore());
  const started = Date.now();
  const sent: number[] = [];
  const internals = exchange as any;
  internals.formatCreateOrder = async () => Array(lots).fill({});
  internals.mapOrderUpdate = () => [];
  internals.unlimitedXHR = {
    put: async () => {
      sent.push(Date.now() - started);
      return { data: { code: 0, data: { orderID: String(sent.length) } } };
    },
  };
  const placed = place(exchange);
  await vi.advanceTimersByTimeAsync(1_000);
  await expect(placed).resolves.toHaveLength(sent.length);
  exchange.dispose();
  return sent;
};
const order = { symbol: 'BTCUSDT', type: OrderType.Limit, side: OrderSide.Buy, amount: 1, price: 1 };

it('sends a ladder’s first 61 legs at once and later ones 200 ms apart', async () => {
  const sent = await sentAt((exchange) => exchange.placeOrders(Array(63).fill(order)), 1);
  expect(sent).toEqual([...Array(61).fill(0), 200, 400]);
});

// TEAL-1227: its first three requests take no turn, so 61 more go at once.
it('spaces one order split into many lots the same way', async () => {
  const sent = await sentAt((exchange) => exchange.placeOrder(order as any), 66);
  expect(sent).toEqual([...Array(64).fill(0), 200, 400]);
});
