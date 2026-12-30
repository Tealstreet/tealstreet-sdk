import { afterEach, expect, it, vi } from 'vitest';

import { LadderPace } from './reference/ladderPace';

afterEach(() => vi.useRealTimers());

const sent = async (pace: LadderPace, orders: number) => {
  vi.useFakeTimers();
  const started = Date.now();
  const at: number[] = [];
  const placed = (async () => {
    for (let order = 0; order < orders; order++) {
      await pace.turn(orders);
      at.push(Date.now() - started);
    }
  })();
  await vi.runAllTimersAsync();
  await placed;
  return at;
};
const mostIn = (at: number[], windowMs: number) =>
  Math.max(...at.map((from) => at.filter((time) => time >= from && time < from + windowMs).length));

// TEAL-1219: the same figures as `order_pace.rs` and each Rust venue's `order_limit`.
it.each([
  ['Phemex', 500, 60_000],
  ['Derive', 5, 5_000],
  ['AsterDEX', 300, 10_000],
])('keeps a long %s ladder inside its order limit', async (_, orders, windowMs) => {
  expect(mostIn(await sent(LadderPace.per(orders, windowMs), 340), windowMs)).toBeLessThanOrEqual(orders);
});

it('keeps a long Kraken Spot ladder under its order counter', async () => {
  let count = 0;
  let last = 0;
  for (const at of await sent(LadderPace.counter(60, 1), 340)) {
    count = Math.max(0, count - (at - last) / 1_000) + 1;
    last = at;
    expect(count).toBeLessThan(60);
  }
});

it('never holds an order placed alone', async () => {
  const pace = LadderPace.per(5, 5_000);
  await sent(pace, 20);
  expect(await sent(pace, 1)).toEqual([0]);
});
