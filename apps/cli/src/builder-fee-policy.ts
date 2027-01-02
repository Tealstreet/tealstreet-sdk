// The signed-in user's Builder Fee Opt Out (TEAL-571), resolved by the server for the CLI's own login and passed into
// the engines this CLI builds as `builderFeeExempt`. Anything but a confirmed answer keeps the fee, as on web.

import { getAuthState, getProxyTokenFromConfig } from './auth';
import { siteFetch } from './site-fetch';
import { logger } from './logger';
import { getStorageEpoch, onStorageOwnerChange } from './storage-context';

const ROUTE = '/api/cli/builder-fee-policy';
const TIMEOUT_MS = 3_000;
/** Engines built within this of a confirmed answer reuse it; a removal reaches the next engine after it. */
const MAX_AGE_MS = 30_000;

let cached: { epoch: number; exempt: boolean; readAt: number } | null = null;
let inFlight: { epoch: number; read: Promise<boolean> } | null = null;

onStorageOwnerChange(() => {
  cached = null;
  inFlight = null;
});

export const __resetBuilderFeePolicyForTest = (): void => {
  cached = null;
  inFlight = null;
};

const read = async (token: string, epoch: number): Promise<boolean> => {
  try {
    const response = await siteFetch(ROUTE, {
      headers: { authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(TIMEOUT_MS),
    });
    if (!response.ok) {
      logger.warn(`builder fee policy: the server answered ${response.status}; keeping the builder fee`);
      return false;
    }
    const body = (await response.json().catch(() => null)) as { exempt?: unknown } | null;
    if (typeof body?.exempt !== 'boolean') {
      logger.warn('builder fee policy: the server answer was unreadable; keeping the builder fee');
      return false;
    }
    // a login change while the read was out belongs to the previous user
    if (getStorageEpoch() !== epoch) return false;
    cached = { epoch, exempt: body.exempt, readAt: Date.now() };
    return body.exempt;
  } catch (error) {
    logger.warn(
      `builder fee policy: ${error instanceof Error ? error.message : String(error)}; keeping the builder fee`,
    );
    return false;
  }
};

/** Whether engines built now omit the builder fee. Signed out, expired or unknown: false. */
export function readBuilderFeeExempt(): Promise<boolean> {
  let token: string | null;
  try {
    token = getAuthState().state === 'signed_in' ? getProxyTokenFromConfig() : null;
  } catch (error) {
    logger.warn(
      `builder fee policy: ${error instanceof Error ? error.message : String(error)}; keeping the builder fee`,
    );
    return Promise.resolve(false);
  }
  if (!token) return Promise.resolve(false);
  const epoch = getStorageEpoch();
  if (cached?.epoch === epoch && Date.now() - cached.readAt <= MAX_AGE_MS) return Promise.resolve(cached.exempt);
  if (inFlight?.epoch === epoch) return inFlight.read;
  const pending = read(token, epoch).finally(() => {
    if (inFlight?.read === pending) inFlight = null;
  });
  inFlight = { epoch, read: pending };
  return pending;
}
