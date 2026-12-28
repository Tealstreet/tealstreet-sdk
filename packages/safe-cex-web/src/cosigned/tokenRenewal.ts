/** When to ask for the next access token, so a new connection can take over before the current token ends. */
import { virtualClock } from '@tealstreet/safe-cex/src/utils/virtualClock';

import { expiryOf, REFUSED_PAUSE_MS, TokenRefusedError } from './accessTokens';

const LEAD_MS = 120_000;
/** Tokens that each end only a little later must not change the connection again and again. */
const SHORTEST_USE_MS = 10_000;
const FIRST_PAUSE_MS = 5_000;
const LONGEST_PAUSE_MS = 20_000;
const ANSWER_MS = 10_000;

export function createTokenRenewal(getToken: () => string | Promise<string>) {
  let expiresAt: number | undefined;
  let renewAt = 0;
  let nextTryAt = 0;
  let pause = FIRST_PAUSE_MS;
  let asking = false;

  /** Call when a try did not lead to a new connection: the next waits longer. */
  function failed(longestPause = LONGEST_PAUSE_MS): void {
    nextTryAt = performance.now() + pause;
    pause = Math.min(pause * 2, longestPause);
  }

  return {
    /** The token of the connection now in use. One whose expiry can't be read is never renewed early. */
    use(token: string): void {
      const now = virtualClock.getCurrentTimeMs();
      expiresAt = expiryOf(token);
      // Half-way for a token too short for the usual lead.
      renewAt =
        expiresAt === undefined
          ? 0
          : Math.max(expiresAt - Math.min(LEAD_MS, (expiresAt - now) / 2), now + SHORTEST_USE_MS);
      nextTryAt = 0;
      pause = FIRST_PAUSE_MS;
    },
    due(): boolean {
      const now = virtualClock.getCurrentTimeMs();
      return !asking && expiresAt !== undefined && now >= renewAt && now < expiresAt && performance.now() >= nextTryAt;
    },
    /** A token that ends later than the one in use, or undefined after counting a failed try. */
    async ask(refused: string | undefined): Promise<string | undefined> {
      asking = true;
      const current = expiresAt;
      let timer: ReturnType<typeof setTimeout> | undefined;
      let noneWillCome = false;
      try {
        const token = await Promise.race([
          Promise.resolve().then(getToken),
          new Promise<undefined>((resolve) => {
            timer = setTimeout(() => resolve(undefined), ANSWER_MS);
          }),
        ]);
        // The connection was replaced meanwhile, with a token of its own.
        if (current === undefined || expiresAt !== current) return undefined;
        if (token && token !== refused && (expiryOf(token) ?? 0) > current) return token;
      } catch (error) {
        // The current token still works; one that runs out is reported by the reconnect that follows.
        noneWillCome = error instanceof TokenRefusedError;
      } finally {
        clearTimeout(timer);
        asking = false;
      }
      if (expiresAt !== current) return undefined;
      if (noneWillCome) nextTryAt = performance.now() + REFUSED_PAUSE_MS;
      else failed();
      return undefined;
    },
    failed,
  };
}
