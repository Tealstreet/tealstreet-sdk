import { describe, expect, it } from 'vitest';

import { RedisCandleCacheBackend, type RedisLikeCandleCacheClient } from './RedisCandleCacheBackend';

const base = {
  get: async (_key: string) => null,
  del: async (..._keys: string[]) => 0,
  keys: async (_pattern: string): Promise<string[]> => [],
};

// Enforced by the package typecheck: an adapter whose `set` cannot take `EX seconds` would write
// keys that never expire, so it must not construct a backend.
describe('RedisCandleCacheBackend client typing', () => {
  it('rejects a set adapter that drops the expiry args', () => {
    const ttlDropping = { ...base, set: async (_key: string, _value: string) => 'OK' };
    // @ts-expect-error set(key, value) cannot forward `EX seconds`
    expect(() => new RedisCandleCacheBackend(ttlDropping)).not.toThrow();

    class TtlDroppingClient {
      get = base.get;
      del = base.del;
      keys = base.keys;
      async set(_key: string, _value: string) {
        return 'OK';
      }
    }
    // @ts-expect-error set(key, value) cannot forward `EX seconds`
    expect(() => new RedisCandleCacheBackend(new TtlDroppingClient())).not.toThrow();
  });

  it('accepts set adapters that forward the expiry args', () => {
    const forwarding = {
      ...base,
      set: async (_key: string, _value: string, ..._expiry: Array<string | number>) => 'OK',
    } satisfies RedisLikeCandleCacheClient;
    const explicit = {
      ...base,
      set: async (_key: string, _value: string, _mode: 'EX', _seconds: number) => 'OK',
    } satisfies RedisLikeCandleCacheClient;

    expect(() => new RedisCandleCacheBackend(forwarding)).not.toThrow();
    expect(() => new RedisCandleCacheBackend(explicit)).not.toThrow();
  });
});
