import { afterEach, expect, it, vi } from 'vitest';

import { createPulse } from './pulse';

afterEach(() => vi.restoreAllMocks());

it.each([
  ['both clocks ran on', 60_000, 60_000, true],
  ['the monotonic clock stopped during the sleep', 60_000, 0, true],
  ['the wall clock was set back during the sleep', -3_600_000, 60_000, true],
  ['the page paused for less than 10 s', 9_000, 9_000, false],
  ['only the wall clock was set back', -3_600_000, 1_000, false],
])('tells whether the page slept when %s', (_, wall, steady, overdue) => {
  const now = Date.now();
  const at = performance.now();
  const date = vi.spyOn(Date, 'now').mockReturnValue(now);
  const monotonic = vi.spyOn(performance, 'now').mockReturnValue(at);
  const pulse = createPulse();
  expect(pulse.overdue()).toBe(false);
  date.mockReturnValue(now + wall);
  monotonic.mockReturnValue(at + steady);
  expect(pulse.overdue()).toBe(overdue);
  pulse.beat();
  expect(pulse.overdue()).toBe(false);
});
