import { PositionSide } from '@tealstreet/safe-cex/src/types';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { currentPositions, positionsComplete, provePositions, READ_LIMIT_MS, sideContracts } from './positionProof';

const row = (side: PositionSide, contracts: number, symbol = 'BTCUSDT') => ({ symbol, side, contracts });
const LONG = row(PositionSide.Long, 2);
const asking = (readPositions: () => Promise<unknown>, extra = {}) => ({
  capabilities: { freshPositions: true },
  readPositions,
  ...extra,
});

afterEach(() => vi.useRealTimers());

describe('the positions the exchange has now', () => {
  it('asks the exchange where it can, whatever the store says, then brings the store level', async () => {
    const syncAccountState = vi.fn();
    const store = { positions: [LONG], loaded: { positionsComplete: true } };
    const exchange = asking(async () => ({ open: [], skipped: ['DOGEUSDT'] }), { store, syncAccountState });
    expect(await currentPositions(exchange, true)).toEqual({ open: [], skipped: ['DOGEUSDT'] });
    expect(syncAccountState).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['nothing', undefined],
    ['no skipped list', { open: [] }],
    ['no open list', { skipped: [] }],
    ['a skipped row that is no symbol', { open: [], skipped: [1] }],
    ['a row without a side', { open: [{ symbol: 'BTCUSDT', contracts: 1 }], skipped: [] }],
    ['a row without a size', { open: [{ symbol: 'BTCUSDT', side: 'long', contracts: null }], skipped: [] }],
    ['an empty row', { open: [null], skipped: [] }],
  ])('proves nothing on an answer with %s', async (_name, answer) => {
    expect(await currentPositions(asking(async () => answer), true)).toBeUndefined();
  });

  it('proves nothing when the read fails or never answers, and never falls back to the store', async () => {
    const store = { positions: [LONG], loaded: { positionsComplete: true } };
    const failing = asking(() => Promise.reject(new Error('rate limited')), { store });
    expect(await currentPositions(failing, true)).toBeUndefined();
    vi.useFakeTimers();
    const silent = currentPositions(asking(() => new Promise(() => {}), { store }), true);
    await vi.advanceTimersByTimeAsync(READ_LIMIT_MS);
    expect(await silent).toBeUndefined();
  });

  it('takes the store only where the exchange cannot be asked, and only once proved complete', async () => {
    const readPositions = vi.fn();
    const exchange = { capabilities: { freshPositions: false }, readPositions, store: { positions: [LONG] } };
    expect(await currentPositions(exchange, true)).toEqual({ open: [LONG], skipped: [] });
    expect(await currentPositions(exchange, false)).toBeUndefined();
    expect(readPositions).not.toHaveBeenCalled();
  });

  it('does not count a complete list whose connection dropped since', async () => {
    const stored = (loaded: object) => ({ store: { positions: [], loaded } });
    expect(positionsComplete(stored({ positionsComplete: true }))).toBe(true);
    expect(positionsComplete(stored({ positionsComplete: true, positionsStale: true }))).toBe(false);
    expect(positionsComplete(stored({}))).toBe(false);
    expect(await provePositions(stored({ positionsComplete: true, positionsStale: true }))()).toBeUndefined();
  });
});

it('sums each side of a symbol, and knows nothing of a skipped one', () => {
  const open = [LONG, row(PositionSide.Long, 1), row(PositionSide.Short, -3), row(PositionSide.Long, 9, 'ETHUSDT')];
  expect(sideContracts({ open, skipped: [] }, 'BTCUSDT')).toEqual({ long: 3, short: 3 });
  expect(sideContracts({ open: [], skipped: [] }, 'BTCUSDT')).toEqual({ long: 0, short: 0 });
  expect(sideContracts({ open, skipped: ['BTCUSDT'] }, 'BTCUSDT')).toBeUndefined();
});
