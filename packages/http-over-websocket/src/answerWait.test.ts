import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { ANSWER_GRACE_MS, startAnswerWait } from './answerWait';

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

/** The device sleeps: its clock moves on, and its overdue timers run on waking. */
const sleep = (ms: number) => {
  vi.setSystemTime(Date.now() + ms);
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

it('gives a sent write five more seconds after each sleep, and still ends', () => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => true);
  for (let i = 0; i < 3; i++) sleep(60_000);
  expect(expire).not.toHaveBeenCalled();
  vi.advanceTimersByTime(ANSWER_GRACE_MS);
  expect(expire).toHaveBeenCalledOnce();
});

it('never waits forever, though the timers of a hidden tab always run late', () => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => true);
  for (let i = 0; i < 4; i++) sleep(60_000);
  expect(expire).toHaveBeenCalledOnce();
});

it('gives nothing extra to a read or to a request that was not sent', () => {
  const expire = vi.fn();
  startAnswerWait(20_000, expire, () => false);
  sleep(60_000);
  expect(expire).toHaveBeenCalledOnce();
});
