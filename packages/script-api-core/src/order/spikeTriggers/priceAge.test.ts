import type { SpikePriceReceipt } from './host';

import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { trackPriceAge } from './priceAge';

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

it('calls a price stalled after 10 seconds of silence, or half a shorter window, and before its first row', () => {
  let deliver!: (rows: readonly SpikePriceReceipt[]) => void;
  const unsubscribe = vi.fn();
  const prices = trackPriceAge({ subscribeTickerReceipts: (listener) => ((deliver = listener), unsubscribe) });
  const row = { symbol: 'BTCUSDT', last: 100, lastIsTrade: true, lastReported: false };
  expect(prices.stalled('BTCUSDT', 60_000)).toBe(true);
  deliver([row]);
  vi.advanceTimersByTime(4_999);
  expect(prices.stalled('BTCUSDT', 10_000)).toBe(false);
  vi.advanceTimersByTime(1);
  expect([10_000, 60_000].map((windowMs) => prices.stalled('BTCUSDT', windowMs))).toEqual([true, false]);
  vi.advanceTimersByTime(5_000);
  expect(prices.stalled('BTCUSDT', 60_000)).toBe(true);
  // the same price again is still a live feed
  deliver([row]);
  expect(prices.stalled('BTCUSDT', 60_000)).toBe(false);
  prices.stop();
  expect(unsubscribe).toHaveBeenCalledOnce();
});
