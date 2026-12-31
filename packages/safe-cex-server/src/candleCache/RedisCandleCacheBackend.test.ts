import { describe, expect, it } from 'vitest';

import { CANDLE_CHUNK_TTL_SECONDS, RedisCandleCacheBackend } from './RedisCandleCacheBackend';

const options = { chunkSize: 100, intervalSeconds: 60 };
const candle = { timestamp: 6_000_000, open: 1, high: 3, low: 0.5, close: 2, volume: 4 };

function fakeRedis({ getex = true } = {}) {
  const store = new Map<string, string>();
  const calls: Array<Array<string | number>> = [];
  return {
    calls,
    client: {
      get: async (key: string) => {
        calls.push(['get', key]);
        return store.get(key) ?? null;
      },
      ...(getex && {
        getex: async (key: string, ...args: Array<string | number>) => {
          calls.push(['getex', key, ...args]);
          return store.get(key) ?? null;
        },
      }),
      set: async (key: string, value: string, ...args: Array<string | number>) => {
        store.set(key, value);
        calls.push(['set', key, ...args]);
        return 'OK';
      },
      del: async (...keys: string[]) => keys.length,
      keys: async (pattern: string) => [...store.keys()].filter((key) => key.startsWith(pattern.slice(0, -1))),
    },
  };
}

// A Redis running noeviction refuses writes once full; unbounded chunk keys made that a matter of time.
describe('RedisCandleCacheBackend expiry', () => {
  it('writes every chunk key with a 30-day expiry and refreshes it on read', async () => {
    const redis = fakeRedis();
    const backend = new RedisCandleCacheBackend(redis.client);

    await backend.persistChunks('k', new Map([[1, [candle]]]));
    const loaded = await backend.loadChunks('k', [1], options);

    expect(CANDLE_CHUNK_TTL_SECONDS).toBe(2_592_000);
    expect(loaded.get(1)?.[0]?.close).toBe(2);
    expect(redis.calls).toEqual([
      ['set', 'tealstreet-candles::k::1', 'EX', 2_592_000],
      ['getex', 'tealstreet-candles::k::1', 'EX', 2_592_000],
    ]);
  });

  it('falls back to a plain read when the client has no getex', async () => {
    const redis = fakeRedis({ getex: false });
    const backend = new RedisCandleCacheBackend(redis.client);

    await backend.persistChunks('k', new Map([[1, [candle]]]));
    await backend.loadChunks('k', [1], options);

    expect(redis.calls.at(-1)).toEqual(['get', 'tealstreet-candles::k::1']);
  });
});
