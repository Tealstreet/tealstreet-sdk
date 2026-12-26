import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex, utf8ToBytes } from '@noble/hashes/utils.js';

/**
 * Venue state a page engine keeps across its own restart (sleep-wake rebuild,
 * re-registration, reload) in this tab's sessionStorage, TEAL-501. Only BingX
 * keeps any: its bracket entry→TP/SL leg order IDs, so cancelling an entry
 * placed before the restart still cancels its legs by their exact IDs.
 *
 * Per tab, so another tab's engine never overwrites this tab's links. The
 * scope binds the record to one venue account (a hash of its API key, never
 * the key); the engine refuses a record sealed for any other scope.
 */
const RESTART_STATE_VENUES: ReadonlySet<string> = new Set(['bingx']);
const STORAGE_PREFIX = 'tealstreet.restartState\n';

type RestartStateHost = {
  exportRestartState(scope: string): Uint8Array | undefined;
  restoreRestartState(scope: string, record: Uint8Array): boolean;
};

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
 * stored (brackets placed in another tab, device or a build before TEAL-501 have none),
 * a record it `refused` (dropped), or `unavailable` storage.
 */
export type RestartRestore = 'restored' | 'none' | 'refused' | 'unavailable';

/** Give a new engine what this tab's earlier engine for the same account kept.
 * A record the engine refuses (another account, unreadable, older format) is dropped. */
export const restoreRestartState = (host: RestartStateHost, scope: string): RestartRestore => {
  const store = storage();
  if (!store) return 'unavailable';
  const key = STORAGE_PREFIX + scope;
  let stored: string | null | undefined;
  try {
    stored = store.getItem(key);
  } catch {
    return 'unavailable';
  }
  if (!stored) return 'none';
  let restored = false;
  try {
    restored = host.restoreRestartState(scope, fromBase64(stored));
  } catch {
    restored = false;
  }
  if (!restored) {
    try {
      store.removeItem(key);
    } catch {
      /* Storage refused; the engine already applied nothing. */
    }
  }
  return restored ? 'restored' : 'refused';
};

/** Keep the engine's current restart state; returns the stored text, so an
 * unchanged export is not rewritten. An engine that exports nothing (failed,
 * disposed) or a failed write leaves no older record behind. Throws when storage fails. */
export const saveRestartState = (host: RestartStateHost, scope: string, previous?: string): string | undefined => {
  const store = storage();
  if (!store) return previous;
  let record: Uint8Array | undefined;
  try {
    record = host.exportRestartState(scope);
  } finally {
    if (!record) store.removeItem(STORAGE_PREFIX + scope);
  }
  if (!record) return undefined;
  const text = toBase64(record);
  if (text === previous) return text;
  try {
    store.setItem(STORAGE_PREFIX + scope, text);
  } catch (error) {
    // A full store must not leave an older record that lacks a newer fence.
    store.removeItem(STORAGE_PREFIX + scope);
    throw error;
  }
  return text;
};
