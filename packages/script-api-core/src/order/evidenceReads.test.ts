import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createEvidenceReads } from './evidenceReads';

let work: boolean;
let readable: boolean;
let nextIn: number | undefined;
let read: ReturnType<typeof vi.fn<() => Promise<void>>>;
let reads: ReturnType<typeof createEvidenceReads>;

/** When each read went out, in ms since the test began. */
let times: number[];
let answer: () => Promise<void>;

beforeEach(() => {
  vi.useFakeTimers({ now: 0 });
  work = true;
  readable = true;
  nextIn = undefined;
  times = [];
  answer = async () => undefined;
  read = vi.fn(() => {
    times.push(Date.now());
    return answer();
  });
  reads = createEvidenceReads({ hasWork: () => work, plan: () => ({ ...(readable ? { read } : {}), nextIn }) });
});

afterEach(() => {
  reads.stop();
  vi.useRealTimers();
});

const pass = (ms: number) => vi.advanceTimersByTimeAsync(ms);

describe('createEvidenceReads', () => {
  it('reads after the first wait and backs off while nothing is let go', async () => {
    reads.start('a');
    reads.start('a');
    await pass(30_000);
    expect(times).toEqual([1_500, 3_000, 6_000, 12_000, 27_000]);
  });

  it('stops once nothing counts, and starts none where nothing does', async () => {
    reads.start('a');
    await pass(1_500);
    work = false;
    await pass(120_000);
    expect(times).toHaveLength(2);
    reads.start('a');
    reads.soon('a');
    await pass(120_000);
    expect(times).toHaveLength(2);
  });

  it('reads for new evidence as soon as asked, also right after a read that was already running', async () => {
    reads.soon('a', 1);
    let finish = () => {};
    answer = () => new Promise<void>((resolve) => (finish = resolve));
    await pass(1);
    expect(times).toEqual([1]);
    reads.soon('a', 1);
    await pass(100);
    expect(times).toEqual([1]); // one at a time
    finish();
    await pass(1);
    expect(times).toEqual([1, 102]);
    finish();
    await pass(2_900);
    expect(times).toHaveLength(2); // and the usual wait after that
    await pass(100);
    expect(times).toHaveLength(3);
  });

  it('new evidence brings a later turn forward and never pushes an earlier one back', async () => {
    reads.start('a');
    await pass(13_000);
    expect(times).toHaveLength(4);
    reads.soon('a');
    await pass(1_000);
    reads.soon('a');
    await pass(500);
    expect(times.at(-1)).toBe(14_500);
  });

  it('while reads fail no evidence brings one forward, even after the loop had nothing to read', async () => {
    answer = async () => Promise.reject(new Error('refused'));
    reads.start('a');
    for (let i = 0; i < 240; i++) {
      readable = i % 2 === 0;
      reads.soon('a');
      await pass(500);
    }
    expect(times.length).toBeGreaterThanOrEqual(3);
    expect(times.length).toBeLessThanOrEqual(8);
  });

  it('a read that succeeds ends that', async () => {
    answer = async () => Promise.reject(new Error('refused'));
    reads.start('a');
    await pass(13_000);
    answer = async () => undefined;
    await pass(15_000);
    const before = times.length;
    reads.soon('a');
    await pass(1_500);
    expect(times).toHaveLength(before + 1);
  });

  it('looks again when more may be readable, before the backoff ends', async () => {
    readable = false;
    nextIn = 400;
    reads.start('a');
    await pass(1_600);
    readable = true;
    nextIn = 2_000;
    await pass(9_000);
    expect(times).toEqual([1_900, 3_400, 5_400, 7_400, 9_400]);
  });

  it('a loop stopped while it reads is not taken up again', async () => {
    let finish: () => void = () => undefined;
    answer = () => new Promise((resolve) => (finish = resolve));
    reads.start('a');
    await pass(1_500);
    reads.stop('a');
    finish();
    await pass(120_000);
    expect(times).toEqual([1_500]);
  });
});
