import type { SpikeClaimAnswer } from '@tealstreet/script-api-core/src/order/spikeTriggers/claimAnswers';
import type { SpikeRecordStep } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import type { SpikeFirings } from '@tealstreet/script-api-core/src/order/spikeTriggers/types';

import { SPIKE_CLAIM_ANSWERS } from '@tealstreet/script-api-core/src/order/spikeTriggers/claimAnswers';
import { getAuthState, getProxyTokenFromConfig, getTealstreetApiBaseUrl } from '../auth';
import { captureStorageSession } from '../storage-context';

const ROUTE = '/api/cli/spike-triggers';
/** Under the engine's own 5 s wait, so an answer is never applied after it gave up. */
const CLAIM_TIMEOUT_MS = 4_500;
const READ_TIMEOUT_MS = 5_000;

const signedInToken = () => (getAuthState().state === 'signed_in' ? getProxyTokenFromConfig() : undefined);

/**
 * Claims one firing on the server, which gives it to one host only, the web app included. Undefined when the answer is
 * lost or unclear: the claim may have landed, so nothing is answered and the engine ends the firing without an order.
 */
export const claimSpikeFiring = async (firing: SpikeRecordStep): Promise<SpikeClaimAnswer | undefined> => {
  const session = captureStorageSession();
  const token = signedInToken();
  if (!token) return 'failed';
  const { id, ruleId, armedAt, ruleUpdatedAt, host, criticalRevision } = firing;
  try {
    const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}/claim`, {
      method: 'POST',
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ id, ruleId, armedAt, ruleUpdatedAt, host, criticalRevision }),
      signal: AbortSignal.timeout(CLAIM_TIMEOUT_MS),
    });
    // a 4xx was refused before the database was asked
    if (response.status >= 400 && response.status < 500) return 'failed';
    if (!response.ok) return undefined;
    const { result } = (await response.json()) as { result?: unknown };
    return session.isCurrent() ? SPIKE_CLAIM_ANSWERS.find((known) => known === result) : undefined;
  } catch {
    return undefined;
  }
};

/** Undefined when nothing was learned; the caller keeps what it has. */
export const readSpikeFirings = async (): Promise<SpikeFirings | undefined> => {
  const session = captureStorageSession();
  const token = signedInToken();
  if (!token) return undefined;
  try {
    const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}/firings`, {
      headers: { authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(READ_TIMEOUT_MS),
    });
    if (!response.ok) return undefined;
    const { firings } = (await response.json()) as { firings?: unknown };
    return session.isCurrent() && firings && typeof firings === 'object' ? (firings as SpikeFirings) : undefined;
  } catch {
    return undefined;
  }
};
