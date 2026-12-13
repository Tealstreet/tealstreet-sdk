import { describe, expect, it } from 'vitest';

import { MAX_SYNC_TIME_PUSH_AGE_MS, syncTimePush, syncTimePushTimeMs } from './syncTimePush';

const SENT = 1_765_600_000_000;
const SERVER = SENT - 3_000;

describe('sync-time push age (TEALSTREET-NEXT-F7T, ENE, DYX)', () => {
  it('stamps the post time beside the clock reading', () => {
    expect(syncTimePush(SERVER, SENT)).toEqual({ timeMs: SERVER, sentAtMs: SENT });
  });

  it('ages a reading by the time the push spent queued', () => {
    // A throttled tab delivered the push 12 s late: unaged, the worker signs 12 s behind.
    expect(syncTimePushTimeMs({ timeMs: SERVER, sentAtMs: SENT }, SENT + 12_162)).toBe(SERVER + 12_162);
  });

  it('applies a push without a post time as before', () => {
    expect(syncTimePushTimeMs({ timeMs: SERVER }, SENT + 12_162)).toBe(SERVER);
  });

  it('does not age backwards when the receiver clock reads earlier', () => {
    expect(syncTimePushTimeMs({ timeMs: SERVER, sentAtMs: SENT }, SENT - 5_000)).toBe(SERVER);
  });

  it('drops a push older than the cap instead of trusting either reading', () => {
    const late = SENT + MAX_SYNC_TIME_PUSH_AGE_MS + 1;
    expect(syncTimePushTimeMs({ timeMs: SERVER, sentAtMs: SENT }, late)).toBeUndefined();
    expect(syncTimePushTimeMs({ timeMs: SERVER, sentAtMs: SENT }, late - 1)).toBe(SERVER + MAX_SYNC_TIME_PUSH_AGE_MS);
  });

  it('refuses a non-finite reading and ignores a malformed post time', () => {
    expect(syncTimePushTimeMs({ timeMs: Number.NaN, sentAtMs: SENT }, SENT)).toBeUndefined();
    expect(syncTimePushTimeMs(undefined, SENT)).toBeUndefined();
    expect(syncTimePushTimeMs({ timeMs: SERVER, sentAtMs: 'soon' }, SENT + 9_000)).toBe(SERVER);
    expect(syncTimePushTimeMs({ timeMs: SERVER, sentAtMs: Number.POSITIVE_INFINITY }, SENT)).toBe(SERVER);
  });
});
