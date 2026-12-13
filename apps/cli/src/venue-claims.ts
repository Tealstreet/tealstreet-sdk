import type { ExchangeLike } from '@tealstreet/cli-core';
import type { ExchangeName } from '../../../packages/safe-cex/src/types';
import {
  createVenueAccountClaimer,
  VENUE_ACCOUNT_CLAIM_PATH,
  type VenueClaimEngine,
} from '../../../packages/safe-cex/src/venueAccounts/claimVenueAccounts';
import { getProxyTokenFromConfig, getTealstreetApiBaseUrl } from './auth';
import { captureCliWarning } from './sentry';
import { captureStorageSession } from './storage-context';

const CLAIM_TIMEOUT_MS = 10_000;

/**
 * Claims each connected account's venue-side id for the logged-in user, with the
 * CLI's own login token, through the claim web and mobile share (TEAL-573).
 * Affiliate attribution joins a fill to its trader through that claim, so a
 * CLI-only trader's Lighter fills paid no affiliate.
 */
const claimer = createVenueAccountClaimer({
  post: async (body, expectedUser) => {
    const token = getProxyTokenFromConfig();
    // Not logged in: forgotten like a 401, so the next connect after `login` claims.
    if (!token) return { status: 401 };
    const response = await fetch(`${getTealstreetApiBaseUrl()}${VENUE_ACCOUNT_CLAIM_PATH}`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: `Bearer ${token}`,
        'X-Historical-User': expectedUser,
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(CLAIM_TIMEOUT_MS),
    });
    if (response.status < 500) return { status: response.status };
    const failure = (await response.json().catch(() => null)) as { code?: unknown } | null;
    return { status: response.status, ...(typeof failure?.code === 'string' ? { code: failure.code } : {}) };
  },
  // Quiet: never printed in the REPL. The account name is the user's label and is scrubbed like any extra.
  report: (report) =>
    captureCliWarning(`venue account claim ${report.kind}`, {
      exchange: report.exchange,
      ...(report.kind === 'failed' ? { status: report.status, code: report.code } : {}),
    }),
});

const engineOf = (exchange: ExchangeLike): VenueClaimEngine | undefined => {
  const engine = exchange as Partial<VenueClaimEngine>;
  return engine.options ? (engine as VenueClaimEngine) : undefined;
};

/**
 * Fire and forget, after an account connects. Never throws and never blocks:
 * the claim is not part of trading, and a failure is retried on the next connect.
 */
export function claimVenueAccountInBackground(
  accountName: string,
  exchangeName: string,
  exchange: ExchangeLike,
  isRunning: () => boolean,
): void {
  try {
    const session = captureStorageSession();
    const userSub = session.owner;
    if (!userSub) return;
    const isCurrent = () => session.isCurrent() && isRunning();
    const engine = () => (isCurrent() ? engineOf(exchange) : undefined);
    void claimer
      .claim([{ exchange: exchangeName as ExchangeName, name: accountName, engine }], { userSub, isCurrent })
      .catch(() => {});
  } catch {
    // A login change already under way: the next connect claims for the new login.
  }
}

/** Test hook. Do not call from product code. */
export function __resetVenueClaimsForTest(): void {
  claimer.reset();
}
