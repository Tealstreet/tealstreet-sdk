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
import type { SpikePositionLock } from '@tealstreet/script-api-core/src/order/spikeTriggers/accountView';
import type { SpikeTriggersSetting } from '@tealstreet/script-api-core/src/order/spikeTriggers/types';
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
const SPIKE_ROUTE = '/api/cli/spike-triggers';
const FILE = 'enforced-risk.json';
/** A command older than this re-reads first; the REPL refreshes in the background well inside it. */
export const ENFORCED_RISK_MAX_AGE_MS = 30_000;
/** Auto SL writes nothing on a read older than this (TEAL-647's freshness rule, as the CLI applies it). */
export const ENFORCED_RISK_CURRENT_MS = 60_000;
/** While no settings push can arrive (the gateway's link is down), a read is current this long, as on web. */
export const ENFORCED_RISK_LINK_DOWN_CURRENT_MS = 15_000;
/** Auto SL places or moves a stop on a read that landed this recently without asking again (TEAL-1054), as on web. */
export const ENFORCED_RISK_CONFIRMED_MS = 2_000;
/** The longest a stop waits for that read. */
export const ENFORCED_RISK_CONFIRM_TIMEOUT_MS = 1_000;
const REFRESH_MS = 20_000;
const LINK_DOWN_REFRESH_MS = 10_000;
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
  /** The frozen record's write counter (`enforcedRiskAutoStopFrozenRevision`, 0 when absent): every write moves it,
   * and a frozen write names the one it was made against. */
  readonly frozenRevision: number;
  /** The settings' critical revision, when the server publishes it. */
  readonly revision?: number;
  /** The spike rules as stored (TEAL-1316), unreadable ones included. Undefined: the server predates them. */
  readonly spikeTriggers: SpikeTriggersSetting | undefined;
  /** The trader's position locks, empty while they are off: a spike rule never closes a locked position. */
  readonly positionLocks: readonly SpikePositionLock[];
  /** The synced fat finger limit in USD, 0 when off. */
  readonly fatFingerCeiling: number;
}

interface Stored extends EnforcedRiskPayload {
  readonly readAt: number;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const isPositionLock = (value: unknown): value is SpikePositionLock =>
  isRecord(value) &&
  typeof value.account === 'string' &&
  typeof value.symbol === 'string' &&
  (value.side === 'long' || value.side === 'short');

let cached: { epoch: number; stored: Stored | null } | null = null;
let parsed: { stored: Stored; settings: EnforcedRiskModeSettings } | null = null;
/** When the last read finished, either way: a command never waits on a read while one finished this recently. */
let lastSettledAt = 0;
let inFlight: Promise<void> | null = null;
/** Every request this module sends is numbered when it is sent; answers are ordered by it, never by clock. */
let requestSeq = 0;
/** The number of the request whose answer is installed: Auto SL's new lease holder prices only from one sent after
 * its grant. */
let installedSeq = 0;
let timer: ReturnType<typeof setTimeout> | undefined;
/** The newest revision the gateway pushed that no landed read has caught up with yet, and the last request sent
 * before the push. */
let required: { revision: number; afterSeq: number } | null = null;
/** A `settings.resync` (a revision may have been missed): the last request sent before it, which cannot answer it.
 * Independent of `required`: a push arriving while a resync's read is out must still be caught up with. */
let resyncAfterSeq: number | null = null;
/** When the server last answered, or a live link last stood in for its answer (`confirmEnforcedRiskSettings`). */
let confirmedAt = -Infinity;
/** The installed read when the server did not answer a stop's last check: Auto SL's own stops wait for a newer one.
 * Nothing else does, or a failed check would refuse the trader's openings. */
let unansweredAfterSeq: number | null = null;
/** The check now waiting for its answer. */
let confirming: Promise<void> | null = null;
/** Why the last read failed; null once one lands. */
let lastFailure: string | null = null;
const changeListeners = new Set<() => void>();

onStorageOwnerChange(() => {
  cached = null;
  parsed = null;
  lastSettledAt = 0;
  installedSeq = 0;
  required = null;
  resyncAfterSeq = null;
  confirmedAt = -Infinity;
  unansweredAfterSeq = null;
  lastFailure = null;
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
    frozenRevision:
      Number.isSafeInteger(raw.enforcedRiskAutoStopFrozenRevision) &&
      (raw.enforcedRiskAutoStopFrozenRevision as number) >= 0
        ? (raw.enforcedRiskAutoStopFrozenRevision as number)
        : 0,
    ...(typeof raw.revision === 'number' && Number.isFinite(raw.revision) ? { revision: raw.revision } : {}),
    spikeTriggers:
      raw.spikeTriggers === null
        ? { rules: [] }
        : isRecord(raw.spikeTriggers) && Array.isArray(raw.spikeTriggers.rules)
          ? { rules: raw.spikeTriggers.rules }
          : undefined,
    positionLocks:
      raw.positionLocksEnabled === true && Array.isArray(raw.positionLocks)
        ? raw.positionLocks.filter(isPositionLock)
        : [],
    fatFingerCeiling:
      typeof raw.fatFingerProtectionCeiling === 'number' && raw.fatFingerProtectionCeiling > 0
        ? raw.fatFingerProtectionCeiling
        : 0,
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
        enforcedRiskAutoStopFrozenRevision: stored.frozenRevision,
        ...(stored.revision !== undefined ? { revision: stored.revision } : {}),
        ...(stored.spikeTriggers !== undefined ? { spikeTriggers: stored.spikeTriggers } : {}),
        positionLocksEnabled: stored.positionLocks.length > 0,
        positionLocks: stored.positionLocks,
        fatFingerProtectionCeiling: stored.fatFingerCeiling,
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

/**
 * What cli-core's gate reads. Behind a pushed revision or a resync, a stored read with the mode on is `updating`:
 * openings wait. One with the mode off stays `known`, so an outage never holds up a user who has it off. Never read:
 * off, or `updating` while behind (the setting may be on; closes go on under the crate's defaults).
 */
export const readEnforcedRiskSettings = (): CliEnforcedRiskSettingsRead => {
  if (getAuthState().state === 'not_logged_in') return { status: 'off' };
  const stored = load();
  const behind = required !== null || resyncAfterSeq !== null;
  if (!stored)
    return behind
      ? {
          status: 'updating',
          settings: withEnforcedRiskDefaults(null),
          plannedStops: {},
          cause: `your enforced risk settings have not been read yet${lastFailure ? ` (${lastFailure})` : ''}; try again in a moment`,
        }
      : { status: 'off' };
  const settings = settingsOf(stored);
  if (!behind || !settings.enabled) return { status: 'known', settings, plannedStops: stored.plannedStops };
  return {
    status: 'updating',
    settings,
    plannedStops: stored.plannedStops,
    ...(lastFailure
      ? {
          cause: `your enforced risk settings changed and could not be read again (${lastFailure}); try again in a moment`,
        }
      : {}),
  };
};

/** Why `enforcedRiskSettingsCurrent` is false, as a clause: what Auto SL's refusals say. */
export const enforcedRiskSettingsProblem = (): string => {
  const stored = load();
  if (lastFailure) return lastFailure;
  if (!stored) return 'your enforced risk settings have not been read yet';
  if (stored.owned === undefined || stored.frozen === undefined || !isRecord(stored.excluded))
    return "the server did not send Auto SL's records";
  return 'your enforced risk settings are still being read';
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

/** The stored read as the spike rules use it; unlike the snapshot it needs no engine. */
export const readSpikeSettings = (): EnforcedRiskPayload | null =>
  getAuthState().state === 'not_logged_in' ? null : load();

/** Called after every read that landed, for the current user. */
export const onEnforcedRiskSettingsChanged = (listener: () => void): (() => void) => {
  changeListeners.add(listener);
  return () => changeListeners.delete(listener);
};

/** `settings.changed {revision}` from news-gateway: Auto SL holds its writes until a read at least this new lands. */
export const noteEnforcedRiskRevisionPushed = (revision: number): void => {
  const stored = load();
  if (stored?.revision !== undefined && stored.revision >= revision) return;
  if (required && required.revision >= revision) return;
  required = { revision, afterSeq: requestSeq };
  void refreshEnforcedRiskSettings();
};

/** `settings.resync`: a revision may have been missed, so the next landed read is the first current one. */
export const noteEnforcedRiskSettingsResync = (): void => {
  resyncAfterSeq = requestSeq;
  void refreshEnforcedRiskSettings();
};

/**
 * Whether Auto SL may write on the stored read (TEAL-647): one exists, landed within `ENFORCED_RISK_CURRENT_MS`,
 * and no pushed revision is newer than it.
 */
/**
 * Whether the gateway can push a settings change to this process (`settings.subscribed` with a live listener, or a
 * resync). Down, a missed change would go unnoticed for a full read interval, so a read stays current for less.
 */
let linkUp = false;
export const noteEnforcedRiskSettingsLink = (up: boolean): void => {
  linkUp = up;
};

export const enforcedRiskSettingsCurrent = (now = Date.now()): boolean => {
  const stored = load();
  if (
    !stored ||
    stored.owned === undefined ||
    stored.frozen === undefined ||
    !isRecord(stored.excluded) ||
    now - stored.readAt > (linkUp ? ENFORCED_RISK_CURRENT_MS : ENFORCED_RISK_LINK_DOWN_CURRENT_MS)
  )
    return false;
  return required === null && resyncAfterSeq === null;
};

/** The last check before a stop is placed or moved (TEAL-1054): a push can be lost, and a stop then follows the off. */
export const enforcedRiskSettingsConfirmed = (now = Date.now()): boolean =>
  enforcedRiskSettingsCurrent(now) &&
  unansweredAfterSeq === null &&
  now >= confirmedAt &&
  now - confirmedAt <= ENFORCED_RISK_CONFIRMED_MS;

/**
 * Asks the server, `ENFORCED_RISK_CONFIRM_TIMEOUT_MS` at most. With no answer, a live link vouches for a read still
 * current, so an outage never leaves a position without its stop at once; otherwise no stop is placed or moved until a
 * read lands, and asking again meanwhile waits for nothing.
 */
export const confirmEnforcedRiskSettings = (): Promise<void> => {
  if (enforcedRiskSettingsConfirmed()) return Promise.resolve();
  if (unansweredAfterSeq !== null) {
    void refreshEnforcedRiskSettings();
    return Promise.resolve();
  }
  // one wait for everyone who asks meanwhile: an opening starts it, and the stop it needs moved joins it
  confirming ??= askOnce().finally(() => (confirming = null));
  return confirming;
};

const askOnce = async (): Promise<void> => {
  const epoch = getStorageEpoch();
  let deadline: ReturnType<typeof setTimeout> | undefined;
  await Promise.race([
    refreshEnforcedRiskSettings(),
    new Promise<void>((resolve) => {
      deadline = setTimeout(resolve, ENFORCED_RISK_CONFIRM_TIMEOUT_MS);
      deadline.unref?.();
    }),
  ]);
  clearTimeout(deadline);
  if (!isStorageSessionCurrent(epoch) || enforcedRiskSettingsConfirmed() || !enforcedRiskSettingsCurrent()) return;
  if (linkUp) confirmedAt = Date.now();
  else unansweredAfterSeq = installedSeq;
};

/** A pushed revision (or a resync) no landed read has caught up with yet. */
export const enforcedRiskSettingsBehindPush = (): boolean => required !== null || resyncAfterSeq !== null;

let warnedEpoch: number | null = null;

export const __resetEnforcedRiskSettingsForTest = (): void => {
  cached = null;
  parsed = null;
  lastSettledAt = 0;
  installedSeq = 0;
  inFlight = null;
  warnedEpoch = null;
  required = null;
  resyncAfterSeq = null;
  confirmedAt = -Infinity;
  unansweredAfterSeq = null;
  linkUp = false;
  lastFailure = null;
};

/**
 * A failed read keeps the last good one. With none to keep, the trader is told once per login what that means for
 * their openings, rather than only in `cli.log`.
 */
const readFailed = (reason: string, epoch: number): void => {
  logger.warn(`enforced risk: ${reason}; keeping the last read setting`);
  if (!isStorageSessionCurrent(epoch)) return;
  lastFailure = reason;
  if (load() || warnedEpoch === epoch) return;
  warnedEpoch = epoch;
  const meanwhile = enforcedRiskSettingsBehindPush()
    ? 'new positions are not opened until a read succeeds'
    : 'it is not enforced until a read succeeds';
  console.warn(`Enforced risk mode setting could not be read (${reason}); ${meanwhile}.`);
};

/**
 * A read that landed: it clears a pushed revision it caught up with, and a resync it was sent after. An answer sent
 * before the one already installed never replaces it unless its revision is newer: frozen max loss writes do not
 * move the revision, so a delayed older answer would otherwise undo a newer record under the same revision.
 */
const landed = (payload: EnforcedRiskPayload, seq: number): void => {
  lastFailure = null;
  const currentRevision = load()?.revision;
  if (currentRevision !== undefined && payload.revision !== undefined && payload.revision < currentRevision) return;
  const newerRevision =
    payload.revision !== undefined && (currentRevision === undefined || payload.revision > currentRevision);
  if (seq < installedSeq && !newerRevision) return;
  if (required && (payload.revision !== undefined ? payload.revision >= required.revision : seq > required.afterSeq))
    required = null;
  if (resyncAfterSeq !== null && seq > resyncAfterSeq) resyncAfterSeq = null;
  if (unansweredAfterSeq !== null && seq > unansweredAfterSeq) unansweredAfterSeq = null;
  // from its landing, or a server slower than the check's wait would hold every stop back for good
  confirmedAt = Date.now();
  // the installed answer's own number, so a takeover's freshness check reads the record actually in use
  installedSeq = seq;
  const kept = load()?.spikeTriggers;
  // the same rules stay the same objects, so a read that changed none restarts nothing
  const spikeTriggers = JSON.stringify(kept) === JSON.stringify(payload.spikeTriggers) ? kept : payload.spikeTriggers;
  save({ ...payload, spikeTriggers, readAt: Date.now() });
};

/** The number of the request whose answer is installed (0 before any). */
export const enforcedRiskSettingsReadSeq = (): number => installedSeq;

/**
 * Sends a read after every request already sent (after the one in flight, if any) and returns the lowest request
 * number that answers it: an installed answer at or above it was sent after this call.
 */
export function requestEnforcedRiskReadAfterNow(): number {
  const target = requestSeq + 1;
  if (inFlight) void inFlight.finally(() => void refreshEnforcedRiskSettings());
  else void refreshEnforcedRiskSettings();
  return target;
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
  const seq = ++requestSeq;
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
      landed(payload, seq);
    } catch (error) {
      readFailed(error instanceof Error ? error.message : String(error), epoch);
    }
  })().finally(() => {
    if (inFlight === pending) inFlight = null;
    if (!isStorageSessionCurrent(epoch)) return;
    lastSettledAt = Date.now();
    // a push that arrived while this read was out is answered by the next read, not the 20 s refresh
    if ((required && seq <= required.afterSeq) || (resyncAfterSeq !== null && seq <= resyncAfterSeq))
      void refreshEnforcedRiskSettings();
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

export type SettingsChangeResult = { readonly ok: true } | { readonly ok: false; readonly message: string };

interface SettingsChange {
  readonly route: string;
  /** What to send, from the stored read whose revision the write is made against, or why nothing is sent. */
  readonly body: (stored: EnforcedRiskPayload) => { readonly send: unknown } | { readonly refused: string };
  /** Whether the server's answer shows the change stored. */
  readonly confirmed: (payload: EnforcedRiskPayload) => boolean;
  readonly texts: {
    readonly loginChanged: string;
    readonly noRevision: string;
    readonly failed: (reason: string) => string;
    /** Where to look when the write may have landed. */
    readonly check: string;
    readonly unsupported: string;
    readonly moved: string;
    readonly unconfirmed: string;
  };
}

/** One change to the synced critical settings, for the login that asked and the revision it read. */
async function changeCriticalSettings({
  route,
  body,
  confirmed,
  texts,
}: SettingsChange): Promise<SettingsChangeResult> {
  const session = captureStorageSession();
  const no = (message: string) => ({ ok: false, message }) as const;
  const auth = getAuthState().state;
  const token = getProxyTokenFromConfig();
  if (auth === 'not_logged_in' || !token) return no('Not logged in. Run "login" first.');
  if (auth !== 'signed_in') return no('Your login has expired. Run "login" first.');
  await refreshEnforcedRiskSettingsIfStale();
  if (!session.isCurrent()) return no(texts.loginChanged);
  const stored = load();
  const base = stored?.revision;
  if (!stored || base === undefined) return no(texts.noRevision);
  const change = body(stored);
  if ('refused' in change) return no(change.refused);
  const seq = ++requestSeq;
  let response: Response;
  try {
    response = await fetch(`${getTealstreetApiBaseUrl()}${route}`, {
      method: 'PATCH',
      headers: {
        authorization: `Bearer ${token}`,
        'content-type': 'application/json',
        [CRITICAL_BASE_HEADER]: String(base),
      },
      body: JSON.stringify(change.send),
      signal: AbortSignal.timeout(TIMEOUT_MS * 2),
    });
  } catch (error) {
    if (!session.isCurrent()) return no(texts.loginChanged);
    return no(
      `${texts.failed(error instanceof Error ? error.message : String(error))} ${texts.check} before trying again.`,
    );
  }
  if (!session.isCurrent()) return no(texts.loginChanged);
  if (response.status === 404) return no(texts.unsupported);
  if (response.status === 409 || response.status === 412) {
    await refreshEnforcedRiskSettings();
    return no(session.isCurrent() ? texts.moved : texts.loginChanged);
  }
  if (response.status === 401 || response.status === 403)
    return no('The server refused your login. Run "login" and try again.');
  if (!response.ok) return no(texts.failed(`the server answered ${response.status}`));
  const payload = parseEnforcedRiskPayload(await response.json().catch(() => null));
  if (!session.isCurrent()) return no(texts.loginChanged);
  if (payload?.revision === undefined || !confirmed(payload)) {
    await refreshEnforcedRiskSettings();
    return no(session.isCurrent() ? texts.unconfirmed : texts.loginChanged);
  }
  landed(payload, seq);
  return { ok: true };
}

/** Stops Auto SL for the login that selected the command and the revision it read. */
export const disableAutoStopLoss = (): Promise<SettingsChangeResult> =>
  changeCriticalSettings({
    route: ROUTE,
    body: () => ({ send: { autoStopLoss: false } }),
    confirmed: (payload) =>
      payload.owned !== undefined &&
      isRecord(payload.excluded) &&
      Object.keys(payload.excluded).length === 0 &&
      !(isRecord(payload.rawMode) && payload.rawMode.autoStopLoss === true),
    texts: {
      loginChanged: 'Your login changed while Auto SL was being turned off.',
      noRevision: 'Could not read the synced settings revision. Turn Auto SL off in the web or mobile app.',
      failed: (reason) => `Auto SL could not be changed (${reason}).`,
      check: 'Check "autosl status"',
      unsupported: 'This server cannot turn Auto SL off from the CLI yet. Turn it off in the web or mobile app.',
      moved: 'Your enforced risk settings changed on another device. Check "risk status" and try again.',
      unconfirmed: 'The server did not confirm Auto SL is off. Check "autosl status" or the app settings.',
    },
  });

/** The database reorders a rule's keys, so rules are compared by what every change moves. */
const stampsOf = (setting: SpikeTriggersSetting | undefined): string =>
  JSON.stringify(setting?.rules.map((rule) => (isRecord(rule) ? [rule.id, rule.updatedAt, rule.armed] : null)));

/** Saves the spike rules `change` makes of the stored ones; a string is why it makes none. */
export const saveSpikeTriggers = (
  change: (stored: SpikeTriggersSetting) => SpikeTriggersSetting | string,
): Promise<SettingsChangeResult> => {
  const unsupported = 'This server does not serve spike rules to the CLI yet. Use them in the web app.';
  let sent: SpikeTriggersSetting | undefined;
  return changeCriticalSettings({
    route: SPIKE_ROUTE,
    body: ({ spikeTriggers }) => {
      if (!spikeTriggers) return { refused: unsupported };
      const next = change(spikeTriggers);
      if (typeof next === 'string') return { refused: next };
      sent = next;
      return { send: { spikeTriggers: next } };
    },
    confirmed: ({ spikeTriggers }) => stampsOf(spikeTriggers) === stampsOf(sent),
    texts: {
      loginChanged: 'Your login changed while the spike rule was being saved.',
      noRevision: 'Could not read your synced settings, so the spike rules were not changed. Try again in a moment.',
      failed: (reason) => `The spike rules could not be saved (${reason}).`,
      check: 'Check "spike list"',
      unsupported,
      moved: 'Your settings changed on another device. Check "spike list" and try again.',
      unconfirmed: 'The server did not confirm the spike rules. Check "spike list".',
    },
  });
};

/**
 * Sends the frozen max loss sides this process's Auto SL rounds changed (TEAL-726, as web's `frozenWriter`), so a
 * device taking the lease next adopts them instead of freezing again at its own balance. `change` is
 * `{account: {symbol: {long?|short?: record | null}}}` (null removes a side) and `base` the record's write counter it
 * was made against. If the record moved since (any device's write), nothing is written and `conflicts` names every
 * side; otherwise none. `frozenRevision` is the counter after it, `seq` this request's number. `refused` is a change
 * the server will never take (400, 413). Throws when it may be retried.
 */
export async function writeAutoStopFrozen(
  change: Record<string, unknown>,
  base: number,
): Promise<
  | { readonly conflicts: readonly (readonly string[])[]; readonly frozenRevision?: number; readonly seq: number }
  | 'refused'
> {
  const session = captureStorageSession();
  const token = getProxyTokenFromConfig();
  if (getAuthState().state !== 'signed_in' || !token) throw new Error('not signed in');
  const seq = ++requestSeq;
  const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
    method: 'PATCH',
    headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
    body: JSON.stringify({ enforcedRiskAutoStopFrozen: change, enforcedRiskAutoStopFrozenBase: base }),
    signal: AbortSignal.timeout(TIMEOUT_MS * 2),
  });
  if (!session.isCurrent()) throw new Error('your login changed');
  if (response.status === 400 || response.status === 413) return 'refused';
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const raw = (await response.json().catch(() => null)) as {
    frozenConflicts?: unknown;
    frozenRevision?: unknown;
  } | null;
  if (!session.isCurrent()) throw new Error('your login changed');
  const payload = parseEnforcedRiskPayload(raw);
  if (payload) landed(payload, seq);
  const conflicts = Array.isArray(raw?.frozenConflicts)
    ? raw.frozenConflicts.filter(
        (ref): ref is string[] =>
          Array.isArray(ref) && ref.length === 3 && ref.every((part) => typeof part === 'string'),
      )
    : [];
  const frozenRevision =
    Number.isSafeInteger(raw?.frozenRevision) && (raw?.frozenRevision as number) >= 0
      ? (raw?.frozenRevision as number)
      : undefined;
  return { conflicts, ...(frozenRevision !== undefined ? { frozenRevision } : {}), seq };
}

/**
 * Merges Auto SL's ownership record (`trade.enforcedRiskAutoStopOwned`, TEAL-645) into the server's, as web's
 * `writeAutoStopOwnedToServer` does: the server keeps the union, so a device taking over knows which untagged stops
 * this process placed. Throws when it was not stored.
 */
export async function writeAutoStopOwned(record: unknown): Promise<void> {
  const session = captureStorageSession();
  const token = getProxyTokenFromConfig();
  if (getAuthState().state !== 'signed_in' || !token) throw new Error('not signed in');
  const seq = ++requestSeq;
  const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
    method: 'PATCH',
    headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
    body: JSON.stringify({ enforcedRiskAutoStopOwned: record }),
    signal: AbortSignal.timeout(TIMEOUT_MS * 2),
  });
  if (!session.isCurrent()) throw new Error('your login changed');
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const payload = parseEnforcedRiskPayload(await response.json().catch(() => null));
  if (!session.isCurrent()) throw new Error('your login changed');
  if (payload) landed(payload, seq);
}

/**
 * Removes Auto SL exclusions this process saw flat (TEAL-600), only while the critical revision is still
 * `baseRevision`, so a newer exclusion (an off/on cycle since) is never removed. `sides` are `[account, symbol, side]`.
 * Resolves with the sides the server removed, `moved` when the revision moved (nothing removed), or `refused` for a
 * write it will never take (400, 413). Throws when it may be retried.
 */
export async function writeAutoStopExcludedForget(
  sides: readonly (readonly [string, string, string])[],
  baseRevision: number,
): Promise<{ readonly forgotten: readonly (readonly string[])[] } | 'moved' | 'refused'> {
  const session = captureStorageSession();
  const token = getProxyTokenFromConfig();
  if (getAuthState().state !== 'signed_in' || !token) throw new Error('not signed in');
  const seq = ++requestSeq;
  const response = await fetch(`${getTealstreetApiBaseUrl()}${ROUTE}`, {
    method: 'PATCH',
    headers: {
      authorization: `Bearer ${token}`,
      'content-type': 'application/json',
      [CRITICAL_BASE_HEADER]: String(baseRevision),
    },
    body: JSON.stringify({ enforcedRiskAutoStopExcludedForget: sides }),
    signal: AbortSignal.timeout(TIMEOUT_MS * 2),
  });
  if (!session.isCurrent()) throw new Error('your login changed');
  if (response.status === 400 || response.status === 413) return 'refused';
  const raw = (await response.json().catch(() => null)) as { error?: unknown; forgotten?: unknown } | null;
  if (!session.isCurrent()) throw new Error('your login changed');
  if (response.status === 409 && raw?.error === 'critical_settings_moved') return 'moved';
  if (!response.ok) throw new Error(`the server answered ${response.status}`);
  const payload = parseEnforcedRiskPayload(raw);
  if (payload) landed(payload, seq);
  const forgotten = Array.isArray(raw?.forgotten)
    ? raw.forgotten.filter(
        (ref): ref is string[] =>
          Array.isArray(ref) && ref.length === 3 && ref.every((part) => typeof part === 'string'),
      )
    : [];
  return { forgotten };
}

/** REPL only: keep the setting fresh in the background. Unref'd, so it never holds the process open. */
export function startEnforcedRiskRefresh(): void {
  stopEnforcedRiskRefresh();
  const tick = () => {
    void refreshEnforcedRiskSettings().finally(() => {
      timer = setTimeout(tick, linkUp ? REFRESH_MS : LINK_DOWN_REFRESH_MS);
      timer.unref?.();
    });
  };
  tick();
}

export function stopEnforcedRiskRefresh(): void {
  if (timer !== undefined) clearTimeout(timer);
  timer = undefined;
}
