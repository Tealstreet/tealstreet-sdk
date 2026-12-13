// The signed-in user's synced enforced-risk setting (`trade.enforcedRiskMode`, TEAL-471), read through the CLI's
// own login so cli-core's gate can enforce it on CLI orders. The last good read is kept on disk per user: an
// outage or an expired login must never switch an enabled mode off, and a one-shot command runs against it.

import { existsSync, readFileSync, writeFileSync } from 'fs';

import type { CliEnforcedRiskSettingsRead } from '@tealstreet/cli-core';
import type {
  EnforcedRiskModeSettings,
  EnforcedRiskPlannedStops,
} from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { withEnforcedRiskDefaults } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { getAuthState, getProxyTokenFromConfig, getTealstreetApiBaseUrl } from './auth';
import { logger } from './logger';
import { getStorageEpoch, getStoragePath, onStorageOwnerChange } from './storage-context';

const ROUTE = '/api/cli/enforced-risk';
const FILE = 'enforced-risk.json';
/** A command older than this re-reads first; the REPL refreshes in the background well inside it. */
export const ENFORCED_RISK_MAX_AGE_MS = 30_000;
const REFRESH_MS = 20_000;
const TIMEOUT_MS = 3_000;

interface Stored {
  readonly settings: EnforcedRiskModeSettings;
  readonly plannedStops: EnforcedRiskPlannedStops;
  readonly readAt: number;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

let cached: { epoch: number; stored: Stored | null } | null = null;
let lastAttemptAt = 0;
let inFlight: Promise<void> | null = null;
let timer: ReturnType<typeof setTimeout> | undefined;

onStorageOwnerChange(() => {
  cached = null;
  lastAttemptAt = 0;
});

/** Settings and planned stops from a response body or the stored file; defaults applied field by field. */
export const parseEnforcedRiskPayload = (raw: unknown): Omit<Stored, 'readAt'> | null => {
  if (!isRecord(raw)) return null;
  return {
    settings: withEnforcedRiskDefaults(raw.enforcedRiskMode),
    plannedStops: (isRecord(raw.enforcedRiskPlannedStops)
      ? raw.enforcedRiskPlannedStops
      : {}) as EnforcedRiskPlannedStops,
  };
};

const load = (): Stored | null => {
  const epoch = getStorageEpoch();
  if (cached?.epoch === epoch) return cached.stored;
  let stored: Stored | null = null;
  try {
    const path = getStoragePath(FILE);
    if (existsSync(path)) {
      const raw = JSON.parse(readFileSync(path, 'utf-8')) as unknown;
      const parsed = parseEnforcedRiskPayload(raw);
      if (parsed && isRecord(raw) && typeof raw.readAt === 'number') stored = { ...parsed, readAt: raw.readAt };
    }
  } catch (error) {
    logger.warn(`enforced risk: stored setting unreadable: ${error instanceof Error ? error.message : String(error)}`);
  }
  cached = { epoch, stored };
  return stored;
};

const save = (stored: Stored): void => {
  cached = { epoch: getStorageEpoch(), stored };
  writeFileSync(
    getStoragePath(FILE),
    JSON.stringify(
      { enforcedRiskMode: stored.settings, enforcedRiskPlannedStops: stored.plannedStops, readAt: stored.readAt },
      null,
      2,
    ),
  );
};

/** What cli-core's gate reads. Never signed in, or never read for this user: off. */
export const readEnforcedRiskSettings = (): CliEnforcedRiskSettingsRead => {
  if (getAuthState().state === 'not_logged_in') return { status: 'off' };
  const stored = load();
  return stored ? { status: 'known', settings: stored.settings, plannedStops: stored.plannedStops } : { status: 'off' };
};

/** One read from the server. A failure keeps the last good read; it never clears it. */
export function refreshEnforcedRiskSettings(): Promise<void> {
  if (inFlight) return inFlight;
  const token = getProxyTokenFromConfig();
  if (!token || getAuthState().state !== 'signed_in') return Promise.resolve();
  const epoch = getStorageEpoch();
  lastAttemptAt = Date.now();
  const pending = (async () => {
    try {
      const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
        headers: { authorization: `Bearer ${token}` },
        signal: AbortSignal.timeout(TIMEOUT_MS),
      });
      if (!response.ok) {
        logger.warn(`enforced risk: server answered ${response.status}; keeping the last read setting`);
        return;
      }
      const parsed = parseEnforcedRiskPayload(await response.json());
      if (!parsed) {
        logger.warn('enforced risk: unreadable answer; keeping the last read setting');
        return;
      }
      // a login change while the read was out belongs to the previous user
      if (getStorageEpoch() !== epoch) return;
      save({ ...parsed, readAt: Date.now() });
    } catch (error) {
      logger.warn(
        `enforced risk: ${error instanceof Error ? error.message : String(error)}; keeping the last read setting`,
      );
    }
  })().finally(() => {
    if (inFlight === pending) inFlight = null;
  });
  inFlight = pending;
  return pending;
}

/** Before a command runs: read again when the last attempt is older than `ENFORCED_RISK_MAX_AGE_MS`. */
export async function refreshEnforcedRiskSettingsIfStale(): Promise<void> {
  if (Date.now() - lastAttemptAt > ENFORCED_RISK_MAX_AGE_MS) await refreshEnforcedRiskSettings();
}

/** REPL only: keep the setting fresh in the background. Unref'd, so it never holds the process open. */
export function startEnforcedRiskRefresh(): void {
  stopEnforcedRiskRefresh();
  const tick = () => {
    void refreshEnforcedRiskSettings().finally(() => {
      timer = setTimeout(tick, REFRESH_MS);
      timer.unref?.();
    });
  };
  tick();
}

export function stopEnforcedRiskRefresh(): void {
  if (timer !== undefined) clearTimeout(timer);
  timer = undefined;
}
