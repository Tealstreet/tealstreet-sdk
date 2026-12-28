import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { BEAT_MS, createAwakeClock } from '../../exchanges/rust/awakeClock';

let skipped = 0;
beforeEach(() => {
  skipped = 0;
  vi.useFakeTimers();
  const running = performance.now.bind(performance);
  vi.spyOn(performance, 'now').mockImplementation(() => running() + skipped);
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});
/** The page does not run for `ms`, on a device whose clock keeps going. */
const stop = (ms: number) => void (skipped += ms);

it.each([
  ['a sleep of 27 s', 27_000, true],
  ['a busy page of 3 s', 3_000, true],
  ['just over a second', 1_001, true],
  ['just under a second', 999, false],
])('leaves out %s while a write is unanswered', (_, ms, leftOut) => {
  const clock = createAwakeClock();
  const start = clock.now();
  const answered = clock.awaitAnswer();
  vi.advanceTimersByTime(BEAT_MS * 4);
  // The page stops just before its next read is due, so all of it is overdue.
  vi.advanceTimersByTime(BEAT_MS - 1);
  stop(ms + 1);
  const passed = clock.now() - start;
  expect(passed).toBe(leftOut ? BEAT_MS * 5 : BEAT_MS * 5 + ms);
  answered();
});

it('counts every second when no write waits, before or after', () => {
  const clock = createAwakeClock();
  const start = clock.now();
  stop(27_000);
  expect(clock.now() - start).toBe(27_000);
  clock.awaitAnswer()();
  stop(27_000);
  expect(clock.now() - start).toBe(54_000);
});

it('keeps running on time through a long wait, and stops reading once every write is answered', () => {
  const clock = createAwakeClock();
  const start = clock.now();
  const [first, second] = [clock.awaitAnswer(), clock.awaitAnswer()];
  vi.advanceTimersByTime(60_000);
  expect(clock.now() - start).toBe(60_000);
  first();
  first();
  expect(vi.getTimerCount()).toBe(1);
  second();
  expect(vi.getTimerCount()).toBe(0);
});

it('leaves out one slow tick of a hidden tab that never slept, then runs on, and never goes back', () => {
  const clock = createAwakeClock();
  let last = clock.now();
  const start = last;
  const answered = clock.awaitAnswer();
  for (const passed of [1_000, 61_000, 121_000]) {
    stop(60_000 - BEAT_MS);
    vi.advanceTimersToNextTimer();
    const now = clock.now();
    expect(now).toBeGreaterThanOrEqual(last);
    last = now;
    expect(last - start).toBeLessThanOrEqual(passed);
  }
  expect(last - start).toBeGreaterThan(119_000);
  // The next write gets its own.
  const next = clock.awaitAnswer();
  last = clock.now();
  stop(60_000);
  expect(clock.now() - last).toBeLessThan(1_000);
  next();
  answered();
});
