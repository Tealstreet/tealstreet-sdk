import type { Candle, ExchangeName, Timeframe } from '../types';
import type {
  CandleCacheBackend,
  CandleCacheBackendReadMode,
  CandleCacheExchangeFetchRequest,
  CandleCacheFetchRequest,
  CandleCacheOptions,
  CandleCacheRangeLookup,
  CandleCacheSparseChunk,
} from './types';

import uniqBy from 'lodash/uniqBy';

import { getExchangeMetadata } from '../exchangeMetadata';
import { timeframeToSeconds } from '../types';
import {
  calendarPeriodForInterval,
  chartCandleCloseTime,
  chartCandleStartTime,
  getNumChartCandlesInRange,
  nextChartCandleStartTime,
} from '../utils/calendarCandles';
import { normalizeEpochToSeconds } from '../utils/normalizeEpochToSeconds';

export const cleanCandles = <TCandle extends { timestamp: number }>(candles: TCandle[]): TCandle[] =>
  uniqBy(candles, (candle) => candle.timestamp).sort((a, b) => a.timestamp - b.timestamp);

/**
 * Exchanges whose candle volume used to be in contracts or dollars. The same list is in `volume_now_in_coins`
 * (`sdk-rs/safe-cex-candle-cache`) and `cache_key` (`sdk-rs/hosts/candle-server`).
 */
const VOLUME_NOW_IN_COINS: ReadonlySet<ExchangeName> = new Set<ExchangeName>([
  'mexc',
  'kucoin',
  'bitunix',
  'binanceinverse',
]);

/**
 * Cache key for a candle series.
 *
 * `testnet` is part of the key because a testnet account and a live account
 * share an `ExchangeName` — the environment is a per-account flag, not a
 * separate exchange. Without it, testnet candles and live candles collide in
 * one entry and the chart can render the wrong market's history. This affects
 * every venue offering the testnet checkbox (binance, binancepm, hyperliquid,
 * grvt, paradex, asterdex, ...), not just one.
 *
 * Live keys keep their existing shape, so no cached entry is invalidated by
 * introducing this; only testnet accounts get a new namespace.
 *
 * `1w` / `1M` keys carry a `-cal` suffix: those series moved to calendar
 * boundaries and `1M` to a different slot width (see `slotSecondsFor`), so a
 * chunk persisted under the old key would be read at the wrong offsets — and
 * it can hold a still-forming week or month that the old epoch-floor
 * "closed" check stored as final.
 *
 * `-coins` keeps a chart from mixing saved candles in the old unit with new ones
 * in coins (see `VOLUME_NOW_IN_COINS`).
 */
export const getCandleCacheKey = (
  exchangeName: ExchangeName,
  symbol: string,
  interval: Timeframe,
  testnet?: boolean,
): string => {
  const environment = testnet ? '-testnet' : '';
  const calendar = calendarPeriodForInterval(interval) ? '-cal' : '';
  const unit = VOLUME_NOW_IN_COINS.has(exchangeName) ? '-coins' : '';
  return `${exchangeName}${environment}-${symbol}-${interval}${calendar}${unit}`;
};

/**
 * Width of one cache slot. A slot must be no wider than the shortest candle,
 * or two candles land in one and the later overwrites the earlier. Calendar
 * months run 28-31 days, so `1M` slots are 28 days; the gaps that leaves are
 * never read, because lookups step from candle start to candle start
 * (`nextChartCandleStartTime`), not slot to slot. Every other interval,
 * Monday weeks included, is exactly one slot per candle.
 */
const MONTH_SLOT_SECONDS = 28 * 86_400;
const slotSecondsFor = (interval: Timeframe): number =>
  calendarPeriodForInterval(interval) === '1M' ? MONTH_SLOT_SECONDS : timeframeToSeconds[interval];

export const fetchOHLCVWithExchange = async (
  request: Pick<CandleCacheExchangeFetchRequest, 'exchange' | 'symbol' | 'useWorker'> & {
    interval: Timeframe;
    fromMs: number;
    toMs: number;
    limit: number;
  },
) => {
  const { exchange, symbol, useWorker } = request;
  const ohlcvOptions = {
    symbol,
    interval: request.interval,
    from: request.fromMs,
    to: request.toMs,
    limit: request.limit,
  };
  const shouldUseWorker = useWorker ?? getExchangeMetadata(exchange.name).fetchOHLCVInWorker;

  if (shouldUseWorker) {
    return exchange.callMethodInWorker('fetchOHLCV', ohlcvOptions);
  }

  return exchange.fetchOHLCV(ohlcvOptions);
};

export const createExchangeCandleFetcher = (
  request: Pick<CandleCacheExchangeFetchRequest, 'exchange' | 'symbol' | 'useWorker'>,
) => {
  return (opts: { interval: Timeframe; from?: number; to?: number; limit?: number }) =>
    fetchOHLCVWithExchange({
      ...request,
      interval: opts.interval,
      fromMs: opts.from ?? 0,
      toMs: opts.to ?? 0,
      limit: opts.limit ?? 0,
    });
};

const FORMING_BAR_MEMO_MS = 5_000;

export class CandleCache {
  private readonly options: CandleCacheOptions;
  private readonly chunkSize: number;
  private readonly hydrationTimeoutMs: number;
  private readonly maxConcurrentHydrations: number;
  private readonly backend?: CandleCacheBackend;
  private readonly backendReadMode: CandleCacheBackendReadMode;
  private readonly chunkedCandleCache = new Map<string, Map<number, CandleCacheSparseChunk>>();
  private readonly hydrationQueue: Array<() => void> = [];
  private readonly hydratedCacheKeys = new Set<string>();
  /**
   * The forming bar is never cached, so every caller whose range ends now asked for it
   * again (9 identical requests in 15 s). One fetch per cacheKey and start is shared
   * until FORMING_BAR_MEMO_MS passes or the bar closes, whichever is first.
   */
  private readonly formingBarFetches = new Map<string, { expiresAtMs: number; candles: Promise<Candle[]> }>();
  private hydrationRunning = 0;
  private cacheVersion = 0;

  constructor(options: CandleCacheOptions = {}) {
    this.options = options;
    this.backend = options.backend;
    this.backendReadMode = options.backendReadMode ?? 'hydrate-once';
    this.chunkSize = options.chunkSize ?? 100;
    this.hydrationTimeoutMs = options.hydrationTimeoutMs ?? 2000;
    this.maxConcurrentHydrations = options.maxConcurrentHydrations ?? 2;
  }

  getVersion(): number {
    return this.cacheVersion;
  }

  reset(options: { clearPersisted?: boolean; cacheKey?: string } = {}): void {
    const { clearPersisted = false, cacheKey } = options;

    if (cacheKey) {
      this.chunkedCandleCache.delete(cacheKey);
      this.hydratedCacheKeys.delete(cacheKey);
      for (const key of this.formingBarFetches.keys()) {
        if (key.startsWith(`${cacheKey}|`)) this.formingBarFetches.delete(key);
      }
    } else {
      this.chunkedCandleCache.clear();
      this.hydratedCacheKeys.clear();
      this.formingBarFetches.clear();
    }

    this.cacheVersion++;

    if (clearPersisted && this.backend?.clear) {
      this.backend.clear(cacheKey).catch(() => {});
    }
  }

  getCachedCandles(
    cacheKey: string,
    interval: Timeframe,
    fromMs: number,
    toMs: number,
    limit: number,
    nowMs = Date.now(),
  ): CandleCacheRangeLookup {
    const range = this.normalizeRequestRange(interval, fromMs, toMs, limit, nowMs);
    if (!range) {
      return { contiguousForwardCandles: [], contiguousBehindCandles: [], from: 0, to: 0, limit: 0 };
    }
    ({ from: fromMs, to: toMs, limit } = range);

    const chunkMap = this.chunkedCandleCache.get(cacheKey);
    if (!chunkMap || chunkMap.size === 0) {
      return {
        contiguousForwardCandles: [],
        contiguousBehindCandles: [],
        limit,
        from: fromMs,
        to: toMs,
      };
    }

    const slotSeconds = slotSecondsFor(interval);
    const contiguousBehindCandles: CandleCacheRangeLookup['contiguousBehindCandles'] = [];

    // Step candle start to candle start (in seconds, so the ms heuristic in the
    // helpers never sees a small timestamp): a calendar month is not a fixed width.
    let currentMs = fromMs;
    while (currentMs <= toMs && limit > 0) {
      const { chunkKey, offset } = this.getChunkInfo(currentMs / 1000, slotSeconds);
      const chunk = chunkMap.get(chunkKey);
      const cachedCandle = chunk?.[offset];

      if (!cachedCandle) {
        break;
      }

      contiguousBehindCandles.push(cachedCandle);
      currentMs = nextChartCandleStartTime(interval, currentMs / 1000) * 1000;
      limit -= 1;
    }

    const fromRemaining = currentMs;
    const contiguousForwardCandles: CandleCacheRangeLookup['contiguousForwardCandles'] = [];

    if (currentMs <= toMs && limit > 0) {
      const forwardCandles: CandleCacheRangeLookup['contiguousForwardCandles'] = [];
      let endMs = toMs;

      while (endMs >= currentMs && limit > 0) {
        const { chunkKey, offset } = this.getChunkInfo(endMs / 1000, slotSeconds);
        const chunk = chunkMap.get(chunkKey);
        const cachedCandle = chunk?.[offset];

        if (!cachedCandle) {
          break;
        }

        forwardCandles.push(cachedCandle);
        // The start of the candle holding the second before this one.
        endMs = chartCandleStartTime(interval, endMs / 1000 - 1) * 1000;
        limit -= 1;
      }

      contiguousForwardCandles.push(...forwardCandles.reverse());
      toMs = endMs;
    }

    return {
      contiguousForwardCandles,
      contiguousBehindCandles,
      limit,
      from: fromRemaining,
      to: toMs,
    };
  }

  async fetch(request: CandleCacheFetchRequest) {
    const { cacheKey, interval, fetcher, nowMs = Date.now(), usePersistentBackend = true } = request;
    const slotSeconds = slotSecondsFor(interval);
    const normalizedRange = this.normalizeRequestRange(interval, request.fromMs, request.toMs, request.limit, nowMs);
    if (!normalizedRange) return [];

    if (usePersistentBackend && this.backend) {
      await this.ensureBackendStateForRequest(cacheKey, interval, normalizedRange.from, normalizedRange.to);
    }

    const { contiguousForwardCandles, contiguousBehindCandles, limit, from, to } = this.getCachedCandles(
      cacheKey,
      interval,
      request.fromMs,
      request.toMs,
      request.limit,
      nowMs,
    );

    const formingBarStartMs = chartCandleStartTime(interval, nowMs / 1000) * 1000;
    const newCandles =
      limit <= 0 || from > to
        ? []
        : from >= formingBarStartMs
          ? await this.fetchFormingBar(cacheKey, interval, from, nowMs, () => fetcher({ interval, from, to, limit }))
          : await fetcher({
              interval,
              from,
              to,
              limit,
            });

    if (newCandles.length > 0) {
      const nowSeconds = nowMs / 1000;
      let chunkMap = this.chunkedCandleCache.get(cacheKey);
      const touchedChunks = new Map<number, CandleCacheSparseChunk>();

      if (!chunkMap) {
        chunkMap = new Map<number, CandleCacheSparseChunk>();
        this.chunkedCandleCache.set(cacheKey, chunkMap);
      }

      for (const candle of newCandles) {
        const timeInSeconds = normalizeEpochToSeconds(candle.timestamp);
        // Never cache a candle that is still forming. Judged by when THIS
        // candle closes rather than by the chart's current boundary, so a venue
        // that stamps off the chart grid (OKX `1D`/`1W` at 16:00 UTC) is not
        // stored as final for part of every period; for an on-grid candle the
        // two tests agree exactly.
        if (chartCandleCloseTime(interval, timeInSeconds) > nowSeconds) {
          continue;
        }

        const { chunkKey, offset } = this.getChunkInfo(timeInSeconds, slotSeconds);
        let chunk = chunkMap.get(chunkKey);
        if (!chunk) {
          chunk = new Array(this.chunkSize);
          chunkMap.set(chunkKey, chunk);
        }

        chunk[offset] = {
          ...candle,
          timestamp: timeInSeconds * 1000,
        };
        touchedChunks.set(chunkKey, chunk);
      }

      if (usePersistentBackend && this.backend && touchedChunks.size > 0) {
        this.backend
          .persistChunks(cacheKey, touchedChunks, {
            chunkSize: this.chunkSize,
            intervalSeconds: slotSeconds,
          })
          .catch(() => {});
      }
    }

    return cleanCandles([...contiguousBehindCandles, ...newCandles, ...contiguousForwardCandles]);
  }

  private fetchFormingBar(
    cacheKey: string,
    interval: Timeframe,
    fromMs: number,
    nowMs: number,
    fetch: () => Promise<Candle[]>,
  ): Promise<Candle[]> {
    for (const [key, memo] of this.formingBarFetches) {
      if (memo.expiresAtMs <= nowMs) this.formingBarFetches.delete(key);
    }
    const key = `${cacheKey}|${fromMs}`;
    const memo = this.formingBarFetches.get(key);
    if (memo) return memo.candles;
    const closesAtMs = chartCandleCloseTime(interval, nowMs / 1000) * 1000;
    const candles = fetch();
    this.formingBarFetches.set(key, { expiresAtMs: Math.min(nowMs + FORMING_BAR_MEMO_MS, closesAtMs), candles });
    // A failed read is not shared: the next caller asks again.
    candles.catch(() => {
      if (this.formingBarFetches.get(key)?.candles === candles) this.formingBarFetches.delete(key);
    });
    return candles;
  }

  async fetchWithExchange(request: CandleCacheExchangeFetchRequest) {
    const { exchange, symbol, useWorker, ...cacheRequest } = request;
    // A non-finite window has no cache range; the venue's record decides between refusal (Coinbase) and [].
    if (![request.fromMs, request.toMs, request.limit].every(Number.isFinite)) {
      return fetchOHLCVWithExchange(request);
    }

    return this.fetch({
      ...cacheRequest,
      fetcher: (opts) =>
        fetchOHLCVWithExchange({
          exchange,
          symbol,
          useWorker,
          interval: opts.interval,
          fromMs: opts.from ?? 0,
          toMs: opts.to ?? 0,
          limit: opts.limit ?? 0,
        }),
    });
  }

  private getChunkInfo(timestampInSeconds: number, intervalSeconds: number): { chunkKey: number; offset: number } {
    const candleIndex = Math.floor(timestampInSeconds / intervalSeconds);
    const chunkKey = Math.floor(candleIndex / this.chunkSize);
    const offset = candleIndex % this.chunkSize;
    return { chunkKey, offset };
  }

  private normalizeRequestRange(interval: Timeframe, fromMs: number, toMs: number, limit: number, nowMs = Date.now()) {
    if (
      ![fromMs, toMs, limit, nowMs].every(Number.isFinite) ||
      fromMs < 0 ||
      toMs < 0 ||
      nowMs < 0 ||
      nowMs > 8_640_000_000_000_000 ||
      !Number.isFinite(slotSecondsFor(interval))
    )
      return;
    const fromSeconds = fromMs > 1_000_000_000_000 ? fromMs / 1000 : fromMs;
    const toSeconds = toMs > 1_000_000_000_000 ? toMs / 1000 : toMs;
    if (fromSeconds > toSeconds) return;
    limit = Math.floor(limit);
    fromMs = chartCandleStartTime(interval, normalizeEpochToSeconds(fromMs)) * 1000;

    const to = chartCandleStartTime(interval, normalizeEpochToSeconds(toMs));
    const maxTo = chartCandleStartTime(interval, nowMs / 1000);
    if (to > maxTo) {
      limit = limit - (getNumChartCandlesInRange(interval, maxTo, to) - 1);
      toMs = maxTo * 1000;
    } else {
      toMs = to * 1000;
    }

    if (!Number.isSafeInteger(fromMs) || !Number.isSafeInteger(toMs) || fromMs < 0 || fromMs > toMs || limit <= 0)
      return;
    return { from: fromMs, to: toMs, limit };
  }

  private getChunkKeysForRange(fromMs: number, toMs: number, intervalSeconds: number) {
    if (fromMs > toMs) {
      return [];
    }

    const startChunk = this.getChunkInfo(fromMs / 1000, intervalSeconds).chunkKey;
    const endChunk = this.getChunkInfo(toMs / 1000, intervalSeconds).chunkKey;
    const chunkKeys: number[] = [];

    for (let chunkKey = startChunk; chunkKey <= endChunk; chunkKey += 1) {
      chunkKeys.push(chunkKey);
    }

    return chunkKeys;
  }

  private mergeChunks(
    cacheKey: string,
    chunks: Map<number, CandleCacheSparseChunk>,
    options: { existingCandlesWin?: boolean } = {},
  ) {
    if (chunks.size === 0) {
      return;
    }

    let existing = this.chunkedCandleCache.get(cacheKey);
    if (!existing) {
      existing = new Map<number, CandleCacheSparseChunk>();
      this.chunkedCandleCache.set(cacheKey, existing);
    }

    for (const [chunkKey, chunk] of chunks) {
      const existingChunk = existing.get(chunkKey);
      if (!options.existingCandlesWin || !existingChunk) {
        existing.set(chunkKey, chunk);
        continue;
      }

      for (let offset = 0; offset < chunk.length; offset += 1) {
        if (existingChunk[offset] === undefined && chunk[offset] !== undefined) {
          existingChunk[offset] = chunk[offset];
        }
      }
    }
  }

  private async ensureBackendStateForRequest(
    cacheKey: string,
    interval: Timeframe,
    fromMs: number,
    toMs: number,
  ): Promise<void> {
    if (!this.backend) {
      return;
    }

    if (this.backendReadMode === 'read-through') {
      const intervalSeconds = slotSecondsFor(interval);
      const chunkKeys = this.getChunkKeysForRange(fromMs, toMs, intervalSeconds);
      if (chunkKeys.length === 0) {
        return;
      }

      const chunks = await this.loadChunksFromBackend(cacheKey, chunkKeys, intervalSeconds);
      this.mergeChunks(cacheKey, chunks);
      return;
    }

    await this.queuedHydrate(cacheKey, interval);
  }

  private async loadChunksFromBackend(cacheKey: string, chunkKeys: number[], intervalSeconds: number) {
    if (!this.backend || chunkKeys.length === 0) {
      return new Map<number, CandleCacheSparseChunk>();
    }

    if (this.backend.loadChunks) {
      return this.backend.loadChunks(cacheKey, chunkKeys, {
        chunkSize: this.chunkSize,
        intervalSeconds,
      });
    }

    if (this.backend.loadAllChunks) {
      const allChunks = await this.backend.loadAllChunks(cacheKey, {
        chunkSize: this.chunkSize,
        intervalSeconds,
      });
      return new Map(
        chunkKeys.flatMap<[number, CandleCacheSparseChunk]>((chunkKey) => {
          const chunk = allChunks.get(chunkKey);
          return chunk ? [[chunkKey, chunk]] : [];
        }),
      );
    }

    return new Map<number, CandleCacheSparseChunk>();
  }

  private async hydrateFromBackend(cacheKey: string, interval: Timeframe): Promise<void> {
    if (!this.backend || this.hydratedCacheKeys.has(cacheKey) || !this.backend.loadAllChunks) {
      return;
    }

    const intervalSeconds = slotSecondsFor(interval);
    const chunks = await this.backend.loadAllChunks(cacheKey, {
      chunkSize: this.chunkSize,
      intervalSeconds,
    });

    if (chunks.size > 0) {
      // A timed-out hydration can finish after fetch() has populated this cache key.
      // Preserve those newer in-memory candles while filling any remaining gaps.
      this.mergeChunks(cacheKey, chunks, { existingCandlesWin: true });
    }

    this.hydratedCacheKeys.add(cacheKey);
  }

  private drainHydrationQueue() {
    while (this.hydrationRunning < this.maxConcurrentHydrations && this.hydrationQueue.length > 0) {
      const next = this.hydrationQueue.shift();
      next?.();
    }
  }

  private async queuedHydrate(cacheKey: string, interval: Timeframe): Promise<void> {
    if (!this.backend || this.chunkedCandleCache.has(cacheKey)) {
      return;
    }

    await new Promise<void>((resolve) => {
      const run = () => {
        this.hydrationRunning++;

        let resolved = false;
        let finished = false;

        const resolvePromise = () => {
          if (resolved) return;
          resolved = true;
          resolve();
        };

        const finish = () => {
          if (finished) return;
          finished = true;
          this.hydrationRunning--;
          this.drainHydrationQueue();
        };

        const timer = setTimeout(() => {
          this.options.onHydrationTimeout?.(cacheKey);
          resolvePromise();
          finish();
        }, this.hydrationTimeoutMs);

        this.hydrateFromBackend(cacheKey, interval)
          .then(() => {
            clearTimeout(timer);
            resolvePromise();
            finish();
          })
          .catch(() => {
            clearTimeout(timer);
            resolvePromise();
            finish();
          });
      };

      if (this.hydrationRunning < this.maxConcurrentHydrations) {
        run();
      } else {
        this.hydrationQueue.push(run);
      }
    });
  }
}
