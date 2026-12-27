import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { ANSWER_GRACE_MS, LATE_MS, startAnswerWait } from './answerWait';

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

/** The device sleeps until `late` after the next timer was due, and runs it on waking. */
const sleep = (late: number) => {
  vi.setSystemTime(Date.now() + late);
  vi.advanceTimersToNextTimer();
};

it('ends on time when the device is awake', () => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => true);
  vi.advanceTimersByTime(19_999);
  expect(expire).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1);
  expect(expire).toHaveBeenCalledOnce();
});

it.each([
  ['a sleep that ends 8 s after the limit', 28_000, false],
  ['just over the threshold', 20_000 + LATE_MS + 1, false],
  ['just under the threshold', 20_000 + LATE_MS, true],
])('%s', (_, wokeAfter, ends) => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => true);
  sleep(wokeAfter - 20_000);
  expect(expire).toHaveBeenCalledTimes(ends ? 1 : 0);
  vi.advanceTimersByTime(ANSWER_GRACE_MS);
  expect(expire).toHaveBeenCalledOnce();
});

it('gives a sent write five more seconds after each sleep, three times at most, and still ends', () => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => true);
  for (let i = 0; i < 3; i++) sleep(120_000);
  expect(expire).not.toHaveBeenCalled();
  sleep(120_000);
  expect(expire).toHaveBeenCalledOnce();
});

it('ends after two slow ticks in a hidden tab that never slept', () => {
  const expire = vi.fn();
  const sentAt = Date.now();
  startAnswerWait(20_000, expire, () => true);
  // Chrome runs the timers of a long-hidden tab once a minute.
  sleep(40_000);
  expect([Date.now() - sentAt, expire.mock.calls.length]).toEqual([60_000, 0]);
  sleep(60_000 - ANSWER_GRACE_MS);
  expect([Date.now() - sentAt, expire.mock.calls.length]).toEqual([120_000, 1]);
});

it('gives nothing extra to a read or to a request that was not sent', () => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => false);
  sleep(60_000);
  expect(expire).toHaveBeenCalledOnce();
});
