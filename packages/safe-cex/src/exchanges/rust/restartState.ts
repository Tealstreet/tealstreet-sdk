import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex, utf8ToBytes } from '@noble/hashes/utils.js';

/**
 * Venue state a page engine keeps across its own restart (sleep-wake rebuild,
 * re-registration, reload) in this tab's sessionStorage, TEAL-501. Only BingX
 * keeps any: its bracket entry→TP/SL leg order IDs, so cancelling an entry
 * placed before the restart still cancels its legs by their exact IDs.
 *
 * Per tab, so another tab's engine never overwrites this tab's links. Within a
 * tab one engine keeps each scope's record and others give it theirs. The
 * scope binds the record to one venue account (a hash of its API key, never
 * the key); the engine refuses a record sealed for any other scope.
 */
const RESTART_STATE_VENUES: ReadonlySet<string> = new Set(['bingx']);
const STORAGE_PREFIX = 'tealstreet.restartState\n';

type RestartStateHost = {
  exportRestartState(scope: string): Uint8Array | undefined;
  restoreRestartState(scope: string, record: Uint8Array): boolean;
  /** Absent on an engine build that reports neither. */
  restartLinks?(): { held: number; refusal?: string } | undefined;
};

/** The engine that keeps each scope's record: the newest one still live. Two can overlap, as
 * when a reload's old engine lives on to sign its stops. */
const keepers = new Map<string, RestartStateHost>();

const storage = (): Storage | undefined => {
  try {
    return typeof sessionStorage === 'undefined' ? undefined : sessionStorage;
  } catch {
    return undefined;
  }
};

const toBase64 = (bytes: Uint8Array): string => {
  let text = '';
  for (let start = 0; start < bytes.length; start += 0x8000)
    text += String.fromCharCode(...bytes.subarray(start, start + 0x8000));
  return btoa(text);
};

const fromBase64 = (text: string): Uint8Array => Uint8Array.from(atob(text), (char) => char.charCodeAt(0));

/** The account scope for `venue` in its live or test environment, or undefined when it keeps
 * no restart state or has no key. */
export const restartStateScope = (venue: string, key: unknown, testnet = false): string | undefined => {
  if (!RESTART_STATE_VENUES.has(venue) || typeof key !== 'string' || !key.trim()) return undefined;
  const environment = testnet ? 'testnet' : 'live';
  return `${venue}:${bytesToHex(sha256(utf8ToBytes(`tealstreet restart state\0${venue}\0${environment}\0${key.trim()}`)))}`;
};

/**
 * What a new engine got from this tab (TEALSTREET-NEXT-F5X): `restored` a record, `none`
 * stored (as for brackets placed in another tab), one it `refused` (dropped), or `unavailable`
 * storage. `restored` counts legs with a known order ID; `refusal` is the engine's reason, if any.
 */
export type RestartRestore = {
  outcome: 'restored' | 'none' | 'refused' | 'unavailable';
  restored: number;
  refusal?: string;
};

/** The restore, and what the engine holds now, for a failed cancel's report. No IDs. */
export type BracketLinkFacts = RestartRestore & { held?: number; engineAgeSeconds?: number };

/** Give a new engine what this tab's earlier engine for the same account kept.
 * A record the engine refuses (another account, unreadable, older format) is dropped. */
export const restoreRestartState = (host: RestartStateHost, scope: string): RestartRestore => {
  keepers.set(scope, host);
  const store = storage();
  if (!store) return { outcome: 'unavailable', restored: 0 };
  const key = STORAGE_PREFIX + scope;
  let stored: string | null | undefined;
  try {
    stored = store.getItem(key);
  } catch {
    return { outcome: 'unavailable', restored: 0 };
  }
  if (!stored) return { outcome: 'none', restored: 0 };
  let restored = false;
  let refusal: string | undefined = 'malformed';
  try {
    const record = fromBase64(stored);
    restored = host.restoreRestartState(scope, record);
    refusal = host.restartLinks?.()?.refusal;
  } catch {
    restored = false;
  }
  if (restored) return { outcome: 'restored', restored: host.restartLinks?.()?.held ?? 0 };
  try {
    store.removeItem(key);
  } catch {
    /* Storage refused; the engine already applied nothing. */
  }
  return { outcome: 'refused', restored: 0, ...(refusal ? { refusal } : {}) };
};

/**
 * Keep the engine's restart state; returns the exported text, so an unchanged export is not
 * rewritten. A dead engine leaves the last record, as a reload does: its links still cancel only
 * by exact ID. A failed write leaves no older record behind. Throws when storage fails.
 */
export const saveRestartState = (host: RestartStateHost, scope: string, previous?: string): string | undefined => {
  const store = storage();
  if (!store) return previous;
  let record = host.exportRestartState(scope);
  if (!record) return previous;
  const text = toBase64(record);
  if (text === previous) return text;
  const keeper = keepers.get(scope);
  if (keeper !== host) {
    // Written over, the other engine's own links would be lost: the keeper takes these in and keeps both.
    if (keeper?.restoreRestartState(scope, record)) record = keeper.exportRestartState(scope) ?? record;
    else {
      const stored = store.getItem(STORAGE_PREFIX + scope);
      if (stored && host.restoreRestartState(scope, fromBase64(stored)))
        record = host.exportRestartState(scope) ?? record;
      keepers.set(scope, host);
    }
  }
  try {
    store.setItem(STORAGE_PREFIX + scope, toBase64(record));
  } catch (error) {
    // A full store must not leave an older record that lacks a newer fence.
    store.removeItem(STORAGE_PREFIX + scope);
    throw error;
  }
  return text;
};

/** The engine is going; a later save by another engine for the scope takes over. */
export const releaseRestartState = (host: RestartStateHost, scope: string): void => {
  if (keepers.get(scope) === host) keepers.delete(scope);
};
