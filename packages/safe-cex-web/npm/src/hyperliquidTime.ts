import { virtualClock } from '@tealstreet/safe-cex/src/utils/virtualClock';

/**
 * Hyperliquid's own time, in place of the engine's default, Bybit's. The engine needs an exact clock:
 * it only edits a limit order in place against a quote at most 5 s old, and nonces are timestamps.
 */
export async function hyperliquidTime(): Promise<number> {
  try {
    const response = await fetch('https://api.hyperliquid.xyz/info', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ type: 'exchangeStatus' }),
      signal: AbortSignal.timeout(5000),
    });
    const { time } = (await response.json()) as { time?: unknown };
    if (Number.isFinite(time)) return time as number;
  } catch {
    // Keep the clock as it is until the next sync.
  }
  return virtualClock.getCurrentTimeMs();
}
