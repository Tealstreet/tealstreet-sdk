/** Whether an access token is refused for good or the server is only out of reach, for a page to show. */
import { virtualClock } from '@tealstreet/safe-cex/src/utils/virtualClock';

/**
 * The access token is refused, so sending it again is pointless. `ready` rejects with this; throw it
 * from `getToken` when there is no point asking again soon, e.g. the user signed out.
 */
export class TokenRefusedError extends Error {
  override readonly name = 'TokenRefusedError';
}

/** How long to leave `getToken` alone after it said that no token will come, while the current one still works. */
export const REFUSED_PAUSE_MS = 60_000;

/** Why the client is not connected. It keeps trying in both cases, but never sends a refused token again. */
export interface ConnectionProblem {
  /** `tokenRefused`: only another token helps. `unavailable`: a retry may work. */
  reason: 'tokenRefused' | 'unavailable';
  /** Why, in words for a page to show. */
  message: string;
}

/** A JWT's own claims, unverified; none for any other token. */
function claims(token: string): { exp?: unknown; iss?: unknown } {
  try {
    return JSON.parse(atob(token.split('.')[1].replace(/-/g, '+').replace(/_/g, '/'))) ?? {};
  } catch {
    return {};
  }
}

/** When `token` runs out by its own word, in epoch ms; undefined if it does not say. */
export function expiryOf(token: string): number | undefined {
  const { exp } = claims(token);
  return typeof exp === 'number' && Number.isFinite(exp) ? exp * 1000 : undefined;
}

/** Whether `token` is a JWT whose own expiry has passed. Any other token is for the server to judge. */
export const isPastExpiry = (token: string): boolean =>
  (expiryOf(token) ?? Infinity) <= virtualClock.getCurrentTimeMs();

/** Whether Flowstack issued `token`: its `iss`, as the exchange server and the trade tunnel require it. */
export const isFlowstackToken = (token: string): boolean => claims(token).iss === 'https://api.flowstack.build';
