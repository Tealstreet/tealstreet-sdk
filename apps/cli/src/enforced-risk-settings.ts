// The signed-in user's synced enforced-risk setting (`trade.enforcedRiskMode`, TEAL-471), read through the CLI's
// own login so cli-core's gate can enforce it on CLI orders and the REPL can run Auto SL (TEAL-751). The last good
// read is kept on disk per user: an outage or an expired login must never switch an enabled mode off, and a
// one-shot command runs against it. Defaults are the crate's (`withEnforcedRiskDefaults`), applied when read.

import { existsSync, readFileSync, writeFileSync } from 'fs';

import type { CliEnforcedRiskSettingsRead } from '@tealstreet/cli-core';
import {
  withEnforcedRiskDefaults,
  type EnforcedRiskModeSettings,
  type EnforcedRiskPlannedStops,
} from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { getAuthState, getProxyTokenFromConfig, getTealstreetApiBaseUrl } from './auth';
import { logger } from './logger';
import {
  captureStorageSession,
  getStorageEpoch,
  getStoragePath,
  isStorageSessionCurrent,
  onStorageOwnerChange,
} from './storage-context';

const ROUTE = '/api/cli/enforced-risk';
const FILE = 'enforced-risk.json';
/** A command older than this re-reads first; the REPL refreshes in the background well inside it. */
export const ENFORCED_RISK_MAX_AGE_MS = 30_000;
/** Auto SL writes nothing on a read older than this (TEAL-647's freshness rule, as the CLI applies it). */
export const ENFORCED_RISK_CURRENT_MS = 60_000;
const REFRESH_MS = 20_000;
const TIMEOUT_MS = 3_000;
/** The companion server route's optimistic-concurrency header (TEAL-647 critical revisions). */
export const CRITICAL_BASE_HEADER = 'X-Tealstreet-Critical-Base';

/** One read as the server sent it: the stored values are kept raw, so the crate applies the defaults. */
export interface EnforcedRiskPayload {
  /** The raw stored `trade.enforcedRiskMode`, null for a user who never saved it. */
  readonly rawMode: unknown;
  readonly plannedStops: EnforcedRiskPlannedStops;
  /** The raw stored Auto SL exclusions; absent from servers that predate them. */
  readonly excluded: unknown;
  /** Ownership evidence from the same read as the mode. Undefined means the server did not send it. */
  readonly owned: Record<string, unknown> | null | undefined;
  /**
   * The stored frozen max loss record (`trade.enforcedRiskAutoStopFrozen`), null when none was ever saved. Undefined
   * means the server predates it: Auto SL then writes nothing, since it would price stops off the live balance.
   */
  readonly frozen: Record<string, unknown> | null | undefined;
  /** The settings' critical revision, when the server publishes it. */
  readonly revision?: number;
}

interface Stored extends EnforcedRiskPayload {
  readonly readAt: number;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

let cached: { epoch: number; stored: Stored | null } | null = null;
let parsed: { stored: Stored; settings: EnforcedRiskModeSettings } | null = null;
/** When the last read finished, either way: a command never waits on a read while one finished this recently. */
let lastSettledAt = 0;
let inFlight: Promise<void> | null = null;
let inFlightStartedAt = 0;
/** When the newest landed read was sent: Auto SL's lease holder prices only from a read sent after its grant. */
let landedStartedAt = 0;
let timer: ReturnType<typeof setTimeout> | undefined;
/** A revision the gateway pushed (or a resync, `Infinity`) that no landed read has caught up with yet. */
let pushed: { revision: number; at: number } | null = null;
const changeListeners = new Set<() => void>();

onStorageOwnerChange(() => {
  cached = null;
  parsed = null;
  lastSettledAt = 0;
  landedStartedAt = 0;
  pushed = null;
  // the previous user's read is discarded when it lands; the next command must start its own
  inFlight = null;
});

/**
 * One reading from a response body or the stored file. The body must carry `enforcedRiskMode` (an object, or null
 * for a user who never saved it): anything else, an error body included, is not a reading and must not overwrite an
 * enabled one.
 */
export const parseEnforcedRiskPayload = (raw: unknown): EnforcedRiskPayload | null => {
  if (!isRecord(raw) || !('enforcedRiskMode' in raw)) return null;
  if (raw.enforcedRiskMode !== null && !isRecord(raw.enforcedRiskMode)) return null;
  return {
    rawMode: raw.enforcedRiskMode,
    plannedStops: (isRecord(raw.enforcedRiskPlannedStops)
      ? raw.enforcedRiskPlannedStops
      : {}) as EnforcedRiskPlannedStops,
    excluded: raw.enforcedRiskAutoStopExcluded ?? null,
    owned:
      raw.enforcedRiskAutoStopOwned === null || isRecord(raw.enforcedRiskAutoStopOwned)
        ? raw.enforcedRiskAutoStopOwned
        : undefined,
    frozen:
      raw.enforcedRiskAutoStopFrozen === null || isRecord(raw.enforcedRiskAutoStopFrozen)
        ? raw.enforcedRiskAutoStopFrozen
        : undefined,
    ...(typeof raw.revision === 'number' && Number.isFinite(raw.revision) ? { revision: raw.revision } : {}),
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
      const payload = parseEnforcedRiskPayload(raw);
      if (payload && isRecord(raw) && typeof raw.readAt === 'number') stored = { ...payload, readAt: raw.readAt };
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
      {
        enforcedRiskMode: stored.rawMode,
        enforcedRiskPlannedStops: stored.plannedStops,
        enforcedRiskAutoStopExcluded: stored.excluded,
        enforcedRiskAutoStopOwned: stored.owned,
        ...(stored.frozen !== undefined ? { enforcedRiskAutoStopFrozen: stored.frozen } : {}),
        ...(stored.revision !== undefined ? { revision: stored.revision } : {}),
        readAt: stored.readAt,
      },
      null,
      2,
    ),
  );
  for (const listener of [...changeListeners]) {
    try {
      listener();
    } catch (error) {
      logger.warn(`enforced risk: change listener threw: ${error instanceof Error ? error.message : String(error)}`);
    }
  }
};

/** The crate's settings for a stored read, parsed once per read. Throws while the engine is not loaded. */
const settingsOf = (stored: Stored): EnforcedRiskModeSettings => {
  if (parsed?.stored !== stored) parsed = { stored, settings: withEnforcedRiskDefaults(stored.rawMode) };
  return parsed.settings;
};

/** What cli-core's gate reads. Never signed in, or never read for this user: off. */
export const readEnforcedRiskSettings = (): CliEnforcedRiskSettingsRead => {
  if (getAuthState().state === 'not_logged_in') return { status: 'off' };
  const stored = load();
  return stored
    ? { status: 'known', settings: settingsOf(stored), plannedStops: stored.plannedStops }
    : { status: 'off' };
};

/** What the Auto SL maintainer and `risk status` read: the raw stored records beside the crate's settings. */
export interface EnforcedRiskSnapshot extends EnforcedRiskPayload {
  readonly settings: EnforcedRiskModeSettings;
  readonly readAt: number;
}

export const readEnforcedRiskSnapshot = (): EnforcedRiskSnapshot | null => {
  if (getAuthState().state === 'not_logged_in') return null;
  const stored = load();
  return stored ? { ...stored, settings: settingsOf(stored) } : null;
};

/** Called after every read that landed, for the current user. */
export const onEnforcedRiskSettingsChanged = (listener: () => void): (() => void) => {
  changeListeners.add(listener);
  return () => changeListeners.delete(listener);
};

/** `settings.changed {revision}` from news-gateway: Auto SL holds its writes until a read at least this new lands. */
export const noteEnforcedRiskRevisionPushed = (revision: number): void => {
  const stored = load();
  if (stored?.revision !== undefined && stored.revision >= revision) return;
  if (pushed && pushed.revision >= revision) return;
  pushed = { revision, at: Date.now() };
  void refreshEnforcedRiskSettings();
};

/** `settings.resync`: a revision may have been missed, so the next landed read is the first current one. */
export const noteEnforcedRiskSettingsResync = (): void => {
  pushed = { revision: Number.POSITIVE_INFINITY, at: Date.now() };
  void refreshEnforcedRiskSettings();
};

/**
 * Whether Auto SL may write on the stored read (TEAL-647): one exists, landed within `ENFORCED_RISK_CURRENT_MS`,
 * and no pushed revision is newer than it.
 */
export const enforcedRiskSettingsCurrent = (now = Date.now()): boolean => {
  const stored = load();
  if (
    !stored ||
    stored.owned === undefined ||
    stored.frozen === undefined ||
    !isRecord(stored.excluded) ||
    now - stored.readAt > ENFORCED_RISK_CURRENT_MS
  )
    return false;
  return pushed === null;
};

/** A pushed revision (or a resync) no landed read has caught up with yet. */
export const enforcedRiskSettingsBehindPush = (): boolean => pushed !== null;

let warnedEpoch: number | null = null;

export const __resetEnforcedRiskSettingsForTest = (): void => {
  cached = null;
  parsed = null;
  lastSettledAt = 0;
  landedStartedAt = 0;
  inFlight = null;
  warnedEpoch = null;
  pushed = null;
};

/**
 * A failed read keeps the last good one. With none to keep, the mode is not enforced, which the trader is told once
 * per login rather than only in `cli.log`.
 */
const readFailed = (reason: string, epoch: number): void => {
  logger.warn(`enforced risk: ${reason}; keeping the last read setting`);
  if (!isStorageSessionCurrent(epoch) || load() || warnedEpoch === epoch) return;
  warnedEpoch = epoch;
  console.warn(`Enforced risk mode setting could not be read (${reason}); it is not enforced until a read succeeds.`);
};

/** A read that landed: it clears a pushed revision it caught up with, or any push older than the read itself. */
const landed = (payload: EnforcedRiskPayload, startedAt: number): void => {
  const currentRevision = load()?.revision;
  if (currentRevision !== undefined && payload.revision !== undefined && payload.revision < currentRevision) return;
  if (pushed) {
    const caughtUp =
      payload.revision !== undefined && Number.isFinite(pushed.revision)
        ? payload.revision >= pushed.revision
        : startedAt >= pushed.at;
    if (caughtUp) pushed = null;
  }
  save({ ...payload, readAt: Date.now() });
  landedStartedAt = Math.max(landedStartedAt, startedAt);
};

export const enforcedRiskSettingsReadSentAt = (): number => landedStartedAt;

/** A read sent at or after `at`: one already out that was sent earlier is waited for, then another is sent. */
export async function refreshEnforcedRiskSettingsSince(at: number): Promise<void> {
  if (inFlight && inFlightStartedAt < at) await inFlight;
  await refreshEnforcedRiskSettings();
}

/** One read from the server. A failure keeps the last good read; it never clears it. */
export function refreshEnforcedRiskSettings(): Promise<void> {
  if (inFlight) return inFlight;
  const token = getProxyTokenFromConfig();
  const auth = getAuthState().state;
  if (auth === 'not_logged_in') return Promise.resolve();
  const epoch = getStorageEpoch();
  if (!token || auth !== 'signed_in') {
    readFailed('your login has expired; run login', epoch);
    return Promise.resolve();
  }
  const startedAt = Date.now();
  inFlightStartedAt = startedAt;
  const pending = (async () => {
    try {
      const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
        headers: { authorization: `Bearer ${token}` },
        signal: AbortSignal.timeout(TIMEOUT_MS),
      });
      // a server that predates the route answers 404: nothing is enforced, which the trader is told like any failure
      if (response.status === 404) return readFailed('the server does not publish it yet', epoch);
      if (!response.ok) return readFailed(`the server answered ${response.status}`, epoch);
      const payload = parseEnforcedRiskPayload(await response.json().catch(() => null));
      if (!payload) return readFailed('the server answer was unreadable', epoch);
      // a login change while the read was out belongs to the previous user
      if (!isStorageSessionCurrent(epoch)) return;
      landed(payload, startedAt);
    } catch (error) {
      readFailed(error instanceof Error ? error.message : String(error), epoch);
    }
  })().finally(() => {
    if (inFlight === pending) inFlight = null;
    if (!isStorageSessionCurrent(epoch)) return;
    lastSettledAt = Date.now();
    // a push that arrived while this read was out is answered by the next read, not the 20 s refresh
    if (pushed && startedAt < pushed.at) void refreshEnforcedRiskSettings();
  });
  inFlight = pending;
  return pending;
}

/**
 * Before a command runs. A read that finished within `ENFORCED_RISK_MAX_AGE_MS` is used as it is: a command never
 * waits on the background refresh. Otherwise wait for the read already out (the first one included, so an early
 * command is not gated on nothing), or start one.
 */
export async function refreshEnforcedRiskSettingsIfStale(): Promise<void> {
  if (Date.now() - lastSettledAt <= ENFORCED_RISK_MAX_AGE_MS) return;
  await (inFlight ?? refreshEnforcedRiskSettings());
}

type DisableAutoStopLossResult = { readonly ok: true } | { readonly ok: false; readonly message: string };

const loginChanged = { ok: false, message: 'Your login changed while Auto SL was being turned off.' } as const;

/** Stops Auto SL for the login that selected the command and the revision it read. */
export async function disableAutoStopLoss(): Promise<DisableAutoStopLossResult> {
  const session = captureStorageSession();
  const auth = getAuthState().state;
  const token = getProxyTokenFromConfig();
  if (auth === 'not_logged_in' || !token) return { ok: false, message: 'Not logged in. Run "login" first.' };
  if (auth !== 'signed_in') return { ok: false, message: 'Your login has expired. Run "login" first.' };
  await refreshEnforcedRiskSettingsIfStale();
  if (!session.isCurrent()) return loginChanged;
  const base = load()?.revision;
  if (base === undefined)
    return {
      ok: false,
      message: 'Could not read the synced settings revision. Turn Auto SL off in the web or mobile app.',
    };
  const startedAt = Date.now();
  let response: Response;
  try {
    response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
      method: 'PATCH',
      headers: {
        authorization: `Bearer ${token}`,
        'content-type': 'application/json',
        [CRITICAL_BASE_HEADER]: String(base),
      },
      body: JSON.stringify({ autoStopLoss: false }),
      signal: AbortSignal.timeout(TIMEOUT_MS * 2),
    });
  } catch (error) {
    if (!session.isCurrent()) return loginChanged;
    return {
      ok: false,
      message: `Auto SL could not be changed (${error instanceof Error ? error.message : String(error)}). Check "autosl status" before trying again.`,
    };
  }
  if (!session.isCurrent()) return loginChanged;
  if (response.status === 404)
    return {
      ok: false,
      message: 'This server cannot turn Auto SL off from the CLI yet. Turn it off in the web or mobile app.',
    };
  if (response.status === 409 || response.status === 412) {
    await refreshEnforcedRiskSettings();
    if (!session.isCurrent()) return loginChanged;
    return {
      ok: false,
      message: 'Your enforced risk settings changed on another device. Check "risk status" and try again.',
    };
  }
  if (response.status === 401 || response.status === 403)
    return { ok: false, message: 'The server refused your login. Run "login" and try again.' };
  if (!response.ok)
    return { ok: false, message: `Auto SL could not be changed (the server answered ${response.status}).` };
  const payload = parseEnforcedRiskPayload(await response.json().catch(() => null));
  if (!session.isCurrent()) return loginChanged;
  if (
    payload?.revision === undefined ||
    payload.owned === undefined ||
    !isRecord(payload.excluded) ||
    Object.keys(payload.excluded).length !== 0 ||
    (isRecord(payload.rawMode) && payload.rawMode.autoStopLoss === true)
  ) {
    await refreshEnforcedRiskSettings();
    if (!session.isCurrent()) return loginChanged;
    return {
      ok: false,
      message: 'The server did not confirm Auto SL is off. Check "autosl status" or the app settings.',
    };
  }
  landed(payload, startedAt);
  return { ok: true };
}

/**
 * Sends the frozen max loss sides this process's Auto SL rounds changed (TEAL-726, as web's `frozenWriter`), so a
 * device taking the lease next adopts them instead of freezing again at its own balance. `change` is
 * `{account: {symbol: {long?|short?: record | null}}}`; null removes a side. Throws when it was not stored.
 */
export async function writeAutoStopFrozen(change: Record<string, unknown>): Promise<void> {
  const session = captureStorageSession();
  const token = getProxyTokenFromConfig();
  if (getAuthState().state !== 'signed_in' || !token) throw new Error('not signed in');
  const startedAt = Date.now();
  const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
    method: 'PATCH',
    headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
    body: JSON.stringify({ enforcedRiskAutoStopFrozen: change }),
    signal: AbortSignal.timeout(TIMEOUT_MS * 2),
  });
  if (!session.isCurrent()) throw new Error('your login changed');
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const payload = parseEnforcedRiskPayload(await response.json().catch(() => null));
  if (!session.isCurrent()) throw new Error('your login changed');
  if (payload) landed(payload, startedAt);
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
