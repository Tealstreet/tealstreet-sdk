// A `sync-time` push carries a clock reading from the page. A busy or throttled
// tab can deliver it seconds late, and applied as-is the worker then signs that
// far behind (TEALSTREET-NEXT-F7T: -12 s). Page and worker share one wall clock,
// so the sender stamps `sentAtMs` and the receiver adds the time it spent queued.

/** Past this, neither the reading nor the age is trusted; the next sync replaces it. */
export const MAX_SYNC_TIME_PUSH_AGE_MS = 60_000;

export type SyncTimePush = { timeMs: number; sentAtMs: number };

export const syncTimePush = (timeMs: number, sentAtMs = Date.now()): SyncTimePush => ({ timeMs, sentAtMs });

/** The pushed reading aged to now, or undefined when it should not be applied. */
export const syncTimePushTimeMs = (data: unknown, now = Date.now()): number | undefined => {
  const { timeMs, sentAtMs } = (data ?? {}) as { timeMs?: unknown; sentAtMs?: unknown };
  if (typeof timeMs !== 'number' || !Number.isFinite(timeMs)) return undefined;
  // Older senders stamp no post time; their reading applies unaged, as before.
  if (typeof sentAtMs !== 'number' || !Number.isFinite(sentAtMs)) return timeMs;
  const age = Math.max(0, now - sentAtMs);
  return age > MAX_SYNC_TIME_PUSH_AGE_MS ? undefined : timeMs + age;
};
