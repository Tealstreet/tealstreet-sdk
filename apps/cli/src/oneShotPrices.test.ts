import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { waitForFirstPrices } from './oneShotPrices';

describe('one-shot commands wait for the first prices', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it('resolves once tickers load, and not before', async () => {
    const exchange = { store: { loaded: { tickers: false } } };
    let done = false;
    const wait = waitForFirstPrices(exchange).then(() => (done = true));
    await vi.advanceTimersByTimeAsync(500);
    expect(done).toBe(false);
    exchange.store.loaded.tickers = true;
    await vi.advanceTimersByTimeAsync(50);
    await wait;
    expect(done).toBe(true);
  });

  it('gives up at the timeout so the command can report the missing price', async () => {
    const wait = waitForFirstPrices({ store: { loaded: { tickers: false } } }, 1_000);
    await vi.advanceTimersByTimeAsync(1_050);
    await expect(wait).resolves.toBeUndefined();
  });

  it('runs on both one-shot paths before the command does', () => {
    const repl = readFileSync(join(__dirname, 'repl.ts'), 'utf8');
    const waits = repl.split('await waitForFirstPrices(').slice(1);
    expect(waits).toHaveLength(2);
    for (const after of waits) expect(after).toContain('processCommandSucceeded(commandString');
  });
});
