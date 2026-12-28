import type { SpikePriceReceipt } from './host';

import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { trackPriceAge } from './priceAge';
import { armSpikeRule } from './rules';
import { spikeRule } from './testRule';

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

const rule = (id: string, windowMs: number) =>
  armSpikeRule(spikeRule({ id, trigger: { ...spikeRule().trigger, windowMs } }), 1_000);

it('calls a price stalled by the window of the rule that fired, not of another on the symbol', () => {
  let deliver!: (rows: readonly SpikePriceReceipt[]) => void;
  const unsubscribe = vi.fn();
  const prices = trackPriceAge({ subscribeTickerReceipts: (listener) => ((deliver = listener), unsubscribe) }, () => [
    rule('short', 10_000),
    { unreadable: true },
    rule('minute', 60_000),
  ]);
  const stalled = () => ['short', 'minute', 'gone'].map((id) => prices.stalled('BTCUSDT', id));
  const row = { symbol: 'BTCUSDT', last: 100, lastIsTrade: true, lastReported: false };
  expect(stalled()).toEqual([true, true, true]);
  deliver([row]);
  vi.advanceTimersByTime(4_999);
  expect(stalled()).toEqual([false, false, true]);
  vi.advanceTimersByTime(1);
  expect(stalled()).toEqual([true, false, true]);
  vi.advanceTimersByTime(5_000);
  expect(stalled()).toEqual([true, true, true]);
  // the same price again is still a live feed
  deliver([row]);
  expect(stalled()).toEqual([false, false, true]);
  prices.stop();
  expect(unsubscribe).toHaveBeenCalledOnce();
});
