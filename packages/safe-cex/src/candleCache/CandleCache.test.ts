import type { Candle, Timeframe } from '../types';
import type { CandleCacheSparseChunk } from './types';

import { describe, expect, it, vi } from 'vitest';

import { getCandleStartTime } from '../utils/getCandleStartTime';
import { MemoryCandleCacheBackend } from './backends/MemoryCandleCacheBackend';
import { CandleCache, cleanCandles, fetchOHLCVWithExchange, getCandleCacheKey } from './CandleCache';

const createCandle = (timestamp: number): Candle => ({
  timestamp,
  open: 100,
  high: 110,
  low: 90,
  close: 105,
  volume: 1000,
});

const alignTimestamp = (timestamp: number, interval: Timeframe): number =>
  getCandleStartTime(interval, timestamp / 1000) * 1000;

describe('CandleCache', () => {
  it.each([
    { fromMs: NaN },
    { toMs: NaN },
    { fromMs: Infinity },
    { toMs: -Infinity },
    { limit: NaN },
    { limit: Infinity },
    { limit: 0 },
    { limit: -1 },
    { nowMs: NaN },
    { nowMs: Infinity },
    { fromMs: undefined as unknown as number },
    { toMs: undefined as unknown as number },
    { fromMs: -60_000 },
    { toMs: -60_000 },
    { fromMs: 1_700_000_000_002, toMs: 1_700_000_000_001 },
  ])('skips an invalid range before backend hydration or fetching: %j', async (invalid) => {
    const backend = new MemoryCandleCacheBackend();
    const hydrate = vi.spyOn(backend, 'loadAllChunks');
    const cache = new CandleCache({ backend });
    const fetcher = vi.fn().mockResolvedValue([]);
    const result = await cache.fetch({
      cacheKey: 'hyperliquid-BTCUSDT-1m',
      interval: '1m',
      fromMs: 1_700_000_000_000,
      toMs: 1_700_000_060_000,
      limit: 2,
      nowMs: 1_700_000_120_000,
      fetcher,
      ...invalid,
    });
    expect(result).toEqual([]);
    expect(fetcher).not.toHaveBeenCalled();
    expect(hydrate).not.toHaveBeenCalled();
  });

  it('fetches a single missing candle between cached endpoints with mixed epoch units', async () => {
    const cache = new CandleCache();
    const start = alignTimestamp(1_700_000_000_000, '1m');
    const request = {
      cacheKey: 'hyperliquid-BTCUSDT-1m',
      interval: '1m' as const,
      fromMs: start / 1000,
      toMs: start + 120_000,
      limit: 3,
      nowMs: start + 180_000,
    };
    await cache.fetch({
      ...request,
      fetcher: vi.fn().mockResolvedValue([createCandle(start), createCandle(start + 120_000)]),
    });
    const fetcher = vi.fn().mockResolvedValue([createCandle(start + 60_000)]);
    const candles = await cache.fetch({ ...request, fetcher });
    expect(fetcher).toHaveBeenCalledWith({ interval: '1m', from: start + 60_000, to: start + 60_000, limit: 1 });
    expect(candles.map((candle) => candle.timestamp)).toEqual([start, start + 60_000, start + 120_000]);
    fetcher.mockClear();
    await cache.fetch({ ...request, nowMs: start + 90_000, fetcher });
    expect(fetcher).not.toHaveBeenCalled();
  });

  it('cleans duplicate candles by timestamp', () => {
    const cleaned = cleanCandles([createCandle(2), createCandle(1), createCandle(1)]);
    expect(cleaned.map((candle) => candle.timestamp)).toEqual([1, 2]);
  });

  it('creates stable cache keys', () => {
    expect(getCandleCacheKey('binance', 'BTCUSDT', '5m')).toBe('binance-BTCUSDT-5m');
    // Their saved candles held volume in contracts or dollars, so they must not be read again.
    for (const exchange of ['mexc', 'kucoin', 'bitunix', 'binanceinverse'] as const) {
      expect(getCandleCacheKey(exchange, 'BTCUSDT', '5m')).toBe(`${exchange}-BTCUSDT-5m-coins`);
      expect(getCandleCacheKey(exchange, 'BTCUSDT', '1M' as Timeframe)).toBe(`${exchange}-BTCUSDT-1M-cal-coins`);
    }
  });

  it('keeps clear/version API', () => {
    const cache = new CandleCache();
    const v1 = cache.getVersion();
    cache.reset();
    expect(cache.getVersion()).toBe(v1 + 1);
  });

  it('fetches and reuses cached candles without owning exchange lifecycle', async () => {
    const interval: Timeframe = '5m';
    const intervalMs = 5 * 60 * 1000;
    const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
    const cache = new CandleCache({ backend: new MemoryCandleCacheBackend() });
    const baseTime = alignTimestamp(1700000000000, interval);

    const fetcher = vi
      .fn()
      .mockResolvedValueOnce(Array.from({ length: 5 }, (_, i) => createCandle(baseTime + i * intervalMs)))
      .mockResolvedValueOnce(Array.from({ length: 3 }, (_, i) => createCandle(baseTime + (5 + i) * intervalMs)));

    const result1 = await cache.fetch({
      cacheKey,
      interval,
      fromMs: baseTime,
      toMs: baseTime + 4 * intervalMs,
      limit: 10,
      fetcher: (opts) => fetcher({ ...opts, symbol: 'BTCUSDT' }),
    });

    expect(result1).toHaveLength(5);
    expect(fetcher).toHaveBeenCalledTimes(1);

    const result2 = await cache.fetch({
      cacheKey,
      interval,
      fromMs: baseTime + 2 * intervalMs,
      toMs: baseTime + 7 * intervalMs,
      limit: 10,
      fetcher: (opts) => fetcher({ ...opts, symbol: 'BTCUSDT' }),
    });

    expect(fetcher).toHaveBeenCalledTimes(2);
    expect(fetcher.mock.calls[1][0]).toMatchObject({
      symbol: 'BTCUSDT',
      interval,
      from: baseTime + 5 * intervalMs,
      to: baseTime + 7 * intervalMs,
      limit: 7,
    });
    expect(result2).toHaveLength(6);
  });

  it('passes fetch requests without fabricating a symbol', async () => {
    const interval: Timeframe = '5m';
    const cache = new CandleCache();
    const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
    const alignedTime = alignTimestamp(1700000000000, interval);
    const fetcher = vi.fn().mockResolvedValue([]);

    await cache.fetch({
      cacheKey,
      interval,
      fromMs: alignedTime,
      toMs: alignedTime,
      limit: 1,
      fetcher,
      usePersistentBackend: false,
      nowMs: alignedTime + 60 * 1000,
    });

    expect(fetcher).toHaveBeenCalledWith({
      interval,
      from: alignedTime,
      to: alignedTime,
      limit: 1,
    });
  });

  it('uses nowMs consistently when capping future ranges', async () => {
    const interval: Timeframe = '5m';
    const intervalMs = 5 * 60 * 1000;
    const cache = new CandleCache();
    const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
    const customNow = alignTimestamp(1700000000000, interval) + 10 * intervalMs;
    const fetcher = vi.fn().mockResolvedValue([]);

    // Request one candle past nowMs — the cap should pull `to` back to customNow
    // and credit the limit by exactly the one clipped future candle (10 → 9).
    const result = await cache.fetch({
      cacheKey,
      interval,
      fromMs: customNow - intervalMs,
      toMs: customNow + intervalMs,
      limit: 10,
      fetcher,
      usePersistentBackend: false,
      nowMs: customNow,
    });

    expect(fetcher).toHaveBeenCalledWith({
      interval,
      from: customNow - intervalMs,
      to: customNow,
      limit: 9,
    });
    expect(result).toEqual([]);
  });

  it('short-circuits when the entire requested range is in the future', async () => {
    const interval: Timeframe = '5m';
    const intervalMs = 5 * 60 * 1000;
    const cache = new CandleCache();
    const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
    const customNow = alignTimestamp(1700000000000, interval) + 10 * intervalMs;
    const fetcher = vi.fn().mockResolvedValue([]);

    // Asking for 10 candles in a 24h window entirely past nowMs — the future-clip
    // should drive `limit` non-positive and short-circuit the fetch entirely so we
    // don't hit the network for candles that don't exist yet.
    const result = await cache.fetch({
      cacheKey,
      interval,
      fromMs: customNow + intervalMs,
      toMs: customNow + 24 * 60 * 60 * 1000,
      limit: 10,
      fetcher,
      usePersistentBackend: false,
      nowMs: customNow,
    });

    expect(fetcher).not.toHaveBeenCalled();
    expect(result).toEqual([]);
  });

  it('supports exchange-backed fetching without making the cache own exchange startup', async () => {
    const interval: Timeframe = '5m';
    const cache = new CandleCache();
    const cacheKey = getCandleCacheKey('bitrue', 'BTCUSDT', interval);
    const alignedTime = alignTimestamp(1700000000000, interval);
    const fetchOHLCV = vi.fn().mockResolvedValue([createCandle(1700000000000)]);
    const callMethodInWorker = vi.fn().mockResolvedValue([createCandle(1700000000000)]);

    await cache.fetchWithExchange({
      cacheKey,
      exchange: {
        name: 'bitrue',
        fetchOHLCV,
        callMethodInWorker,
      },
      symbol: 'BTCUSDT',
      interval,
      fromMs: 1700000000000,
      toMs: 1700000000000,
      limit: 1,
      usePersistentBackend: false,
    });

    expect(callMethodInWorker).toHaveBeenCalledWith('fetchOHLCV', {
      symbol: 'BTCUSDT',
      interval,
      from: alignedTime,
      to: alignedTime,
      limit: 1,
    });
    expect(fetchOHLCV).not.toHaveBeenCalled();
  });

  it('supports read-through shared backends for distributed services', async () => {
    const interval: Timeframe = '5m';
    const intervalMs = 5 * 60 * 1000;
    const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
    const backend = new MemoryCandleCacheBackend();
    const cacheA = new CandleCache({ backend, backendReadMode: 'read-through' });
    const cacheB = new CandleCache({ backend, backendReadMode: 'read-through' });
    const baseTime = alignTimestamp(1700000000000, interval);

    const fetcherA = vi
      .fn()
      .mockResolvedValueOnce(Array.from({ length: 5 }, (_, i) => createCandle(baseTime + i * intervalMs)));

    const resultA = await cacheA.fetch({
      cacheKey,
      interval,
      fromMs: baseTime,
      toMs: baseTime + 4 * intervalMs,
      limit: 10,
      fetcher: (opts) => fetcherA({ ...opts, symbol: 'BTCUSDT' }),
    });

    expect(resultA).toHaveLength(5);
    expect(fetcherA).toHaveBeenCalledTimes(1);

    const fetcherB = vi.fn().mockResolvedValue([]);
    const resultB = await cacheB.fetch({
      cacheKey,
      interval,
      fromMs: baseTime,
      toMs: baseTime + 4 * intervalMs,
      limit: 10,
      fetcher: (opts) => fetcherB({ ...opts, symbol: 'BTCUSDT' }),
    });

    expect(resultB).toHaveLength(5);
    expect(fetcherB).not.toHaveBeenCalled();

    const backfillFetcher = vi
      .fn()
      .mockResolvedValueOnce(Array.from({ length: 3 }, (_, i) => createCandle(baseTime + (5 + i) * intervalMs)));

    const resultB2 = await cacheB.fetch({
      cacheKey,
      interval,
      fromMs: baseTime + 2 * intervalMs,
      toMs: baseTime + 7 * intervalMs,
      limit: 10,
      fetcher: (opts) => backfillFetcher({ ...opts, symbol: 'BTCUSDT' }),
    });

    expect(resultB2).toHaveLength(6);
    expect(backfillFetcher).toHaveBeenCalledTimes(1);

    const verifyFetcher = vi.fn().mockResolvedValue([]);
    const resultA2 = await cacheA.fetch({
      cacheKey,
      interval,
      fromMs: baseTime + 2 * intervalMs,
      toMs: baseTime + 7 * intervalMs,
      limit: 10,
      fetcher: (opts) => verifyFetcher({ ...opts, symbol: 'BTCUSDT' }),
    });

    expect(resultA2).toHaveLength(6);
    expect(verifyFetcher).not.toHaveBeenCalled();
  });

  it('releases hydration slots after timeout so queued hydrations can proceed', async () => {
    vi.useFakeTimers();

    const interval: Timeframe = '5m';
    const loadAllChunks = vi
      .fn()
      .mockImplementationOnce(() => new Promise<Map<number, CandleCacheSparseChunk>>(() => {}))
      .mockResolvedValueOnce(new Map());
    const cache = new CandleCache({
      backendReadMode: 'hydrate-once',
      hydrationTimeoutMs: 10,
      maxConcurrentHydrations: 1,
      backend: {
        loadAllChunks,
        persistChunks: vi.fn().mockResolvedValue(undefined),
      },
    });
    const baseTime = alignTimestamp(1700000000000, interval);
    const fetcher = vi.fn().mockResolvedValue([]);

    const firstFetch = cache.fetch({
      cacheKey: getCandleCacheKey('binance', 'BTCUSDT', interval),
      interval,
      fromMs: baseTime,
      toMs: baseTime,
      limit: 1,
      fetcher,
    });

    const secondFetch = cache.fetch({
      cacheKey: getCandleCacheKey('binance', 'ETHUSDT', interval),
      interval,
      fromMs: baseTime,
      toMs: baseTime,
      limit: 1,
      fetcher,
    });

    await vi.advanceTimersByTimeAsync(25);
    await expect(firstFetch).resolves.toEqual([]);
    await expect(secondFetch).resolves.toEqual([]);

    expect(loadAllChunks).toHaveBeenCalledTimes(2);

    vi.useRealTimers();
  });

  it('does not let a timed-out hydration overwrite freshly fetched candles', async () => {
    const interval: Timeframe = '5m';
    const intervalSeconds = 5 * 60;
    const baseTime = alignTimestamp(1700000000000, interval);
    const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
    const chunkSize = 100;
    const candleIndex = Math.floor(baseTime / 1000 / intervalSeconds);
    const chunkKey = Math.floor(candleIndex / chunkSize);
    const offset = candleIndex % chunkSize;
    const staleCandle = { ...createCandle(baseTime), close: 101 };
    const freshCandle = { ...createCandle(baseTime), close: 109 };
    const staleChunk = new Array<Candle | undefined>(chunkSize);
    staleChunk[offset] = staleCandle;

    const { promise: hydration, resolve: resolveHydration } =
      Promise.withResolvers<Map<number, CandleCacheSparseChunk>>();
    const cache = new CandleCache({
      chunkSize,
      hydrationTimeoutMs: 1,
      backend: {
        loadAllChunks: vi.fn().mockReturnValue(hydration),
        persistChunks: vi.fn().mockResolvedValue(undefined),
      },
    });
    const fetcher = vi.fn().mockResolvedValue([freshCandle]);

    await expect(
      cache.fetch({
        cacheKey,
        interval,
        fromMs: baseTime,
        toMs: baseTime,
        limit: 1,
        fetcher,
        nowMs: baseTime + intervalSeconds * 1000,
      }),
    ).resolves.toEqual([freshCandle]);

    resolveHydration(new Map([[chunkKey, staleChunk]]));
    await hydration;
    await Promise.resolve();

    const cached = await cache.fetch({
      cacheKey,
      interval,
      fromMs: baseTime,
      toMs: baseTime,
      limit: 1,
      fetcher,
      nowMs: baseTime + intervalSeconds * 1000,
    });

    expect(cached).toEqual([freshCandle]);
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it('falls back to direct exchange fetch when worker routing is disabled', async () => {
    const fetchOHLCV = vi.fn().mockResolvedValue([createCandle(1700000000000)]);

    await fetchOHLCVWithExchange({
      exchange: {
        name: 'binance',
        fetchOHLCV,
        callMethodInWorker: vi.fn(),
      },
      symbol: 'BTCUSDT',
      interval: '5m',
      fromMs: 1700000000000,
      toMs: 1700000000000,
      limit: 1,
      useWorker: false,
    });

    expect(fetchOHLCV).toHaveBeenCalledWith({
      symbol: 'BTCUSDT',
      interval: '5m',
      from: 1700000000000,
      to: 1700000000000,
      limit: 1,
    });
  });
});

describe('CandleCache calendar candles', () => {
  const utc = (year: number, month: number, day: number, hour = 0) => Date.UTC(year, month - 1, day, hour);

  const monthStarts = (from: [number, number], count: number) =>
    Array.from({ length: count }, (_, i) => Date.UTC(from[0], from[1] - 1 + i, 1));

  it('namespaces 1w and 1M keys away from entries written on the old boundaries', () => {
    expect(getCandleCacheKey('bybit', 'BTCUSDT', '1M' as Timeframe)).toBe('bybit-BTCUSDT-1M-cal');
    expect(getCandleCacheKey('bybit', 'BTCUSDT', '1w', true)).toBe('bybit-testnet-BTCUSDT-1w-cal');
    expect(getCandleCacheKey('bybit', 'BTCUSDT', '1d')).toBe('bybit-BTCUSDT-1d');
  });

  it('requests and caches every calendar month: 28, 29, 30 and 31 days and a year rollover', async () => {
    const interval = '1M' as Timeframe;
    const cacheKey = getCandleCacheKey('bybit', 'BTCUSDT', interval);
    const cache = new CandleCache({ backend: new MemoryCandleCacheBackend() });
    // Jan 2024 .. Apr 2025: Feb 2024 (29), Feb 2025 (28), Apr (30), Jan (31), Dec -> Jan.
    const starts = monthStarts([2024, 1], 16);
    const nowMs = utc(2025, 4, 15, 12);
    const fetcher = vi.fn().mockResolvedValueOnce(starts.map(createCandle));

    // Ask through June: Jan 2024 .. Jun 2025 is 18 candles, two of them future.
    const first = await cache.fetch({
      cacheKey,
      interval,
      fromMs: utc(2024, 1, 10),
      toMs: utc(2025, 6, 20),
      limit: 18,
      fetcher,
      nowMs,
    });

    // The request stops at the current month, inclusive, and the future clip
    // credits exactly May and June back.
    expect(fetcher).toHaveBeenCalledWith({ interval, from: starts[0], to: utc(2025, 4, 1), limit: 16 });
    expect(first.map((candle) => candle.timestamp)).toEqual(starts);

    const refetch = vi.fn().mockResolvedValueOnce([createCandle(utc(2025, 4, 1))]);
    const second = await cache.fetch({
      cacheKey,
      interval,
      fromMs: utc(2024, 1, 10),
      toMs: nowMs,
      limit: 16,
      fetcher: refetch,
      nowMs,
    });

    // Every closed month came back from the cache, no two sharing a slot; only
    // the forming April is asked for again.
    expect(refetch).toHaveBeenCalledWith({ interval, from: utc(2025, 4, 1), to: utc(2025, 4, 1), limit: 1 });
    expect(second.map((candle) => candle.timestamp)).toEqual(starts);
  });

  it('persists 1M chunks a fresh cache can read back at the same offsets', async () => {
    const interval = '1M' as Timeframe;
    const cacheKey = getCandleCacheKey('bybit', 'BTCUSDT', interval);
    const backend = new MemoryCandleCacheBackend();
    // Nov 2025 .. Feb 2026, with February still forming.
    const starts = monthStarts([2025, 11], 4);
    const nowMs = utc(2026, 2, 10);

    await new CandleCache({ backend }).fetch({
      cacheKey,
      interval,
      fromMs: starts[0],
      toMs: nowMs,
      limit: 4,
      fetcher: vi.fn().mockResolvedValueOnce(starts.map(createCandle)),
      nowMs,
    });

    const readBack = vi.fn().mockResolvedValueOnce([createCandle(starts[3])]);
    const result = await new CandleCache({ backend, backendReadMode: 'read-through' }).fetch({
      cacheKey,
      interval,
      fromMs: starts[0],
      toMs: nowMs,
      limit: 4,
      fetcher: readBack,
      nowMs,
    });

    expect(readBack).toHaveBeenCalledWith({ interval, from: starts[3], to: starts[3], limit: 1 });
    expect(result.map((candle) => candle.timestamp)).toEqual(starts);
  });

  it.each([
    // Saturday: the epoch-floor week began Thursday, so the forming Monday bar
    // was stored as closed.
    ['Saturday', utc(2026, 10, 10, 12)],
    // Wednesday: the epoch-floor week began the previous Thursday, so the
    // request stopped short of the forming Monday bar.
    ['Wednesday', utc(2026, 10, 7, 12)],
  ])('keeps the forming Monday week out of the cache and in the request on %s', async (_day, nowMs) => {
    const interval: Timeframe = '1w';
    const cacheKey = getCandleCacheKey('bybit', 'BTCUSDT', interval);
    const cache = new CandleCache();
    const mondays = [utc(2026, 9, 14), utc(2026, 9, 21), utc(2026, 9, 28), utc(2026, 10, 5)];
    const fetcher = vi.fn().mockResolvedValueOnce(mondays.map(createCandle));

    await cache.fetch({ cacheKey, interval, fromMs: mondays[0], toMs: nowMs, limit: 4, fetcher, nowMs });
    expect(fetcher).toHaveBeenCalledWith({ interval, from: mondays[0], to: mondays[3], limit: 4 });

    const refetch = vi.fn().mockResolvedValueOnce([createCandle(mondays[3])]);
    const result = await cache.fetch({
      cacheKey,
      interval,
      fromMs: mondays[0],
      toMs: nowMs,
      limit: 4,
      fetcher: refetch,
      nowMs,
    });

    expect(refetch).toHaveBeenCalledWith({ interval, from: mondays[3], to: mondays[3], limit: 1 });
    expect(result.map((candle) => candle.timestamp)).toEqual(mondays);
  });

  it('does not store an off-grid daily candle that is still forming', async () => {
    // OKX `1D` opens at 16:00 UTC; at 10:00 UTC yesterday's 16:00 candle is
    // still open even though it began before today's UTC midnight.
    const interval: Timeframe = '1d';
    const cacheKey = getCandleCacheKey('okx', 'BTCUSDT', interval);
    const cache = new CandleCache();
    const nowMs = utc(2026, 10, 10, 10);
    const closed = utc(2026, 10, 8, 16);
    const forming = utc(2026, 10, 9, 16);

    await cache.fetch({
      cacheKey,
      interval,
      fromMs: utc(2026, 10, 8),
      toMs: nowMs,
      limit: 10,
      fetcher: vi.fn().mockResolvedValueOnce([createCandle(closed), createCandle(forming)]),
      nowMs,
    });

    const cached = cache.getCachedCandles(cacheKey, interval, utc(2026, 10, 8), nowMs, 10, nowMs);
    expect(cached.contiguousBehindCandles.map((candle) => candle.timestamp)).toEqual([closed]);
  });
});

describe('CandleCache forming bar', () => {
  const interval: Timeframe = '1m';
  const minute = 60_000;
  const cacheKey = getCandleCacheKey('binance', 'BTCUSDT', interval);
  const barStart = alignTimestamp(1700000000000, interval);
  /** A chart's getBars, a footprint and a module, each asking up to now. */
  type Fetcher = (opts: { from?: number; symbol: string }) => Promise<Candle[]>;
  const askUpToNow = (cache: CandleCache, nowMs: number, fetcher: Fetcher) =>
    cache.fetch({
      cacheKey,
      interval,
      fromMs: barStart - 2 * minute,
      toMs: nowMs,
      limit: 10,
      nowMs,
      fetcher: (opts) => fetcher({ ...opts, symbol: 'BTCUSDT' }),
    });

  it('repeat calls inside one minute share one forming-bar read, and the next bar is read again', async () => {
    const cache = new CandleCache();
    const fetcher = vi.fn(async (opts: { from?: number }) =>
      [barStart - 2 * minute, barStart - minute, barStart].filter((t) => t >= (opts.from ?? 0)).map(createCandle),
    );
    await askUpToNow(cache, barStart + 1_000, fetcher);
    expect(fetcher).toHaveBeenCalledTimes(1);

    // The closed bars are cached; only the forming bar remains, and it is read once.
    const repeats = await Promise.all([1_500, 2_000, 3_000].map((at) => askUpToNow(cache, barStart + at, fetcher)));
    expect(fetcher).toHaveBeenCalledTimes(2);
    expect(fetcher.mock.calls[1][0]).toMatchObject({ from: barStart });
    for (const candles of repeats) expect(candles.map((c) => c.timestamp).at(-1)).toBe(barStart);
    await askUpToNow(cache, barStart + 5_500, fetcher);
    expect(fetcher).toHaveBeenCalledTimes(2);

    // Past the memo window it is read afresh; once the bar closes, the next one is new.
    await askUpToNow(cache, barStart + 7_000, fetcher);
    expect(fetcher).toHaveBeenCalledTimes(3);
    await askUpToNow(cache, barStart + minute + 500, fetcher);
    expect(fetcher).toHaveBeenCalledTimes(4);
  });

  it('a failed forming-bar read is not shared', async () => {
    const cache = new CandleCache();
    const fetcher = vi
      .fn()
      .mockResolvedValueOnce([createCandle(barStart - 2 * minute), createCandle(barStart - minute)])
      .mockRejectedValueOnce(new Error('timeout'))
      .mockResolvedValueOnce([createCandle(barStart)]);
    await askUpToNow(cache, barStart + 1_000, fetcher);
    await expect(askUpToNow(cache, barStart + 1_500, fetcher)).rejects.toThrow('timeout');
    const after = await askUpToNow(cache, barStart + 2_000, fetcher);
    expect(fetcher).toHaveBeenCalledTimes(3);
    expect(after.map((c) => c.timestamp).at(-1)).toBe(barStart);
  });
});
