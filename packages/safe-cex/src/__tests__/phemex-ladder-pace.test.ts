import { afterEach, expect, it, vi } from 'vitest';

import { FrameStore } from '../store/frameStore';
import { OrderSide, OrderType } from '../types';
import { PhemexExchange } from './reference/phemex/phemex.exchange';

afterEach(() => vi.useRealTimers());

// TEAL-1219: the Rust engine's ladder pace is held by `trading/long_ladder.rs`; this is the reference's.
it('sends a ladder’s first 60 legs at once and later ones 200 ms apart', async () => {
  vi.useFakeTimers();
  const exchange = new PhemexExchange('phemex' as any, { key: 'k', secret: 's' } as any, new FrameStore());
  const started = Date.now();
  const sent: number[] = [];
  exchange.placeOrder = vi.fn(async () => {
    sent.push(Date.now() - started);
    return [String(sent.length)];
  });
  const order = { symbol: 'BTCUSDT', type: OrderType.Limit, side: OrderSide.Buy, amount: 1, price: 1 };
  const placed = exchange.placeOrders(Array(63).fill(order));
  await vi.advanceTimersByTimeAsync(1_000);
  await expect(placed).resolves.toHaveLength(63);
  expect(sent.slice(0, 61).every((at) => at === 0)).toBe(true);
  expect(sent.slice(61)).toEqual([200, 400]);
  exchange.dispose();
});
