const PRICE_WAIT_MS = 10_000;
const PRICE_POLL_MS = 50;

/**
 * An account is ready before its first prices arrive, so a one-shot order that ran at
 * once was refused with no price to size it. On timeout the command runs and says so.
 */
export async function waitForFirstPrices(
  exchange: { store?: { loaded?: { tickers?: boolean } } },
  timeoutMs = PRICE_WAIT_MS,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!exchange.store?.loaded?.tickers && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, PRICE_POLL_MS));
  }
}
