import { KeyValueCandleCacheBackend } from '../../../safe-cex/src/candleCache/backends/KeyValueCandleCacheBackend';

/**
 * Chunks hold only closed candles, so a long expiry is safe; reads refresh it, keeping
 * active symbols resident while abandoned ones age out. Mirrors the Rust `RedisStore`.
 */
export const CANDLE_CHUNK_TTL_SECONDS = 30 * 24 * 60 * 60;

type RedisScanResult = [string, string[]] | { cursor: string; keys: string[] };

export interface RedisLikeCandleCacheClient {
  get(key: string): Promise<string | null>;
  /**
   * ioredis-style `GETEX key EX seconds`. Optional: without it reads fall back to `get`, so a key
   * keeps the expiry from its last write rather than having it refreshed on every read.
   */
  getex?(key: string, mode: 'EX', seconds: number): Promise<string | null>;
  /** Called as `SET key value EX seconds`; an adapter that drops the trailing args loses the expiry. */
  set(key: string, value: string, mode: 'EX', seconds: number): Promise<unknown>;
  del(...keys: string[]): Promise<unknown>;
  keys?(pattern: string): Promise<string[]>;
  scan?(cursor: string, ...args: string[]): Promise<RedisScanResult>;
}

/**
 * A function with fewer parameters always satisfies a longer signature, so the interface alone
 * accepts a TTL-dropping `set(key, value)`. Annotating an adapter as `RedisLikeCandleCacheClient`
 * erases its arity and bypasses this check; declare it with `satisfies` instead.
 */
type TtlForwardingClient<C extends RedisLikeCandleCacheClient> =
  Parameters<C['set']>['length'] extends 0 | 1 | 2 | 3 ? never : C;

export class RedisCandleCacheBackend<
  C extends RedisLikeCandleCacheClient = RedisLikeCandleCacheClient,
> extends KeyValueCandleCacheBackend {
  constructor(client: C & TtlForwardingClient<C>, namespace?: string) {
    super(
      {
        get: (key) =>
          client.getex ? client.getex(key, 'EX', CANDLE_CHUNK_TTL_SECONDS) : client.get(key),
        set: async (key, value) => {
          await client.set(key, value, 'EX', CANDLE_CHUNK_TTL_SECONDS);
        },
        delete: async (key) => {
          await client.del(key);
        },
        listKeys: async (prefix) => {
          if (client.scan) {
            const keys: string[] = [];
            let cursor = '0';
            do {
              const result = await client.scan(cursor, 'MATCH', `${prefix}*`, 'COUNT', '500');
              if (Array.isArray(result)) {
                cursor = result[0];
                keys.push(...result[1]);
              } else {
                cursor = result.cursor;
                keys.push(...result.keys);
              }
            } while (cursor !== '0');

            return keys;
          }

          if (client.keys) {
            return client.keys(`${prefix}*`);
          }

          throw new Error('Redis client must implement scan() or keys() for candle cache key discovery');
        },
      },
      namespace,
    );
  }
}
