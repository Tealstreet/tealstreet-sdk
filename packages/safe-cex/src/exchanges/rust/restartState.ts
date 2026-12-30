import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex, utf8ToBytes } from '@noble/hashes/utils.js';

import { diagnosticConsole } from '../../utils/diagnosticRedaction';

/**
 * Venue state an account's page engines keep in this browser's localStorage
 * (TEAL-501), across restarts, tabs and a closed browser. Only BingX keeps any:
 * its bracket entry→TP/SL leg order IDs, so cancelling an entry another engine
 * placed still cancels its legs by their exact IDs.
 *
 * Tabs share one record per account. An engine merges what is stored before it
 * writes, bracket by bracket, and a removed bracket stays removed. The scope
 * binds the record to one venue account (a hash of its API key, never the key);
 * the engine refuses a record sealed for any other scope.
 */
const RESTART_STATE_VENUES: ReadonlySet<string> = new Set(['bingx']);
const STORAGE_PREFIX = 'tealstreet.restartState\n';
const DAY_MS = 24 * 60 * 60 * 1000;
/** The last resort: a record no engine of its account has used for this long goes. */
const UNUSED_MS = 30 * DAY_MS;

type RestartStateHost = {
  exportRestartState(scope: string): Uint8Array | undefined;
  restoreRestartState(scope: string, record: Uint8Array): boolean;
  /** `droppedOpen` is absent on an engine build that cannot share its record between tabs. */
  restartLinks?(): { held: number; droppedOpen?: number; refusal?: string } | undefined;
};

/** When each engine took its record in: an account removed since then is not written back. */
const startedAt = new WeakMap<RestartStateHost, number>();

/** This browser's storage, or undefined where there is none or it is refused. */
export const browserStorage = (name: 'localStorage' | 'sessionStorage'): Storage | undefined => {
  try {
    return typeof globalThis[name] === 'undefined' ? undefined : globalThis[name];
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

/** A stored value: when it was last used, and the record, empty once the account was removed. */
type Stored = { used: number; record: string };
const format = (record: string): string => `${Date.now()}\n${record}`;
const parse = (value: string | null): Stored | undefined => {
  const [, used, record] = /^(\d+)\n(.*)$/.exec(value ?? '') ?? [];
  return used === undefined ? undefined : { used: Number(used), record };
};

/** Remove a record no engine can read, so it is said once and the next save starts a fresh one. */
const dropUnreadable = (store: Storage, key: string, refusal: string): void => {
  store.removeItem(key);
  diagnosticConsole.warn(`Stored bracket links are unreadable (${refusal}); starting a fresh one`);
};

const sharesLinks = (host: RestartStateHost): boolean => host.restartLinks?.()?.droppedOpen !== undefined;

/** Merge `text` into the engine; its refusal otherwise. */
const take = (host: RestartStateHost, scope: string, text: string): { refusal?: string } | undefined => {
  let record: Uint8Array;
  try {
    record = fromBase64(text);
  } catch {
    return { refusal: 'malformed' };
  }
  if (host.restoreRestartState(scope, record)) return undefined;
  return { refusal: host.restartLinks?.()?.refusal };
};

const dropUnused = (store: Storage): void => {
  const keys = Array.from({ length: store.length }, (_, index) => store.key(index));
  for (const key of keys) {
    if (!key?.startsWith(STORAGE_PREFIX)) continue;
    const stored = parse(store.getItem(key));
    if (!stored || Date.now() - stored.used > UNUSED_MS) store.removeItem(key);
  }
};

/** The account scope for `venue` in its live or test environment, or undefined when it keeps
 * no restart state or has no key. */
export const restartStateScope = (venue: string, key: unknown, testnet = false): string | undefined => {
  if (!RESTART_STATE_VENUES.has(venue) || typeof key !== 'string' || !key.trim()) return undefined;
  const environment = testnet ? 'testnet' : 'live';
  return `${venue}:${bytesToHex(sha256(utf8ToBytes(`tealstreet restart state\0${venue}\0${environment}\0${key.trim()}`)))}`;
};

/**
 * What a new engine got from this browser (TEALSTREET-NEXT-F5X): `restored` a record, `none`
 * stored (as for brackets placed on another device), one it `refused`, or `unavailable` storage.
 * `restored` counts legs with a known order ID; `refusal` is the engine's reason, if any.
 */
export type RestartRestore = {
  outcome: 'restored' | 'none' | 'refused' | 'unavailable';
  restored: number;
  refusal?: string;
};

/** The restore, and what the engine holds and has dropped by now, for a failed cancel's
 * report. `droppedOpen` counts brackets dropped for room that may still be open. No IDs. */
export type BracketLinkFacts = RestartRestore & { held?: number; droppedOpen?: number; engineAgeSeconds?: number };

/** Give a new engine what this account's engines kept. A record it refuses is dropped,
 * unless a newer build wrote it. */
export const restoreRestartState = (host: RestartStateHost, scope: string): RestartRestore => {
  startedAt.set(host, Date.now());
  const store = browserStorage('localStorage');
  if (!store || !sharesLinks(host)) return { outcome: 'unavailable', restored: 0 };
  const key = STORAGE_PREFIX + scope;
  let stored: Stored | undefined;
  let earlier: string | null | undefined;
  let unreadable: string | undefined;
  const session = browserStorage('sessionStorage');
  try {
    const value = store.getItem(key);
    stored = parse(value);
    if (value !== null && !stored) unreadable = 'malformed';
    if (unreadable) dropUnreadable(store, key, unreadable);
    dropUnused(store);
    if (store.getItem(key) === null) stored = undefined;
    // The tab's own record, from before tabs shared one, moves over once.
    earlier = session?.getItem(key);
  } catch {
    return { outcome: 'unavailable', restored: 0 };
  }
  // An account removed and added again starts with nothing.
  const removed = stored?.record === '';
  const records = removed ? [] : [stored?.record, earlier].filter((text): text is string => Boolean(text));
  const results = records.map((text) => ({ text, refused: take(host, scope, text) }));
  const refused = results.flatMap((result) => result.refused ?? []);
  if (unreadable) refused.push({ refusal: unreadable });
  try {
    const refusal = stored?.record && results.find(({ text }) => text === stored?.record)?.refused?.refusal;
    if (refusal && refusal !== 'version') dropUnreadable(store, key, refusal);
    if (earlier) {
      if (!removed) saveRestartState(host, scope);
      session?.removeItem(key);
    }
  } catch {
    /* Storage is full or refused: the tab's record stays for the next engine. */
  }
  if (results.some((result) => !result.refused))
    return { outcome: 'restored', restored: host.restartLinks?.()?.held ?? 0 };
  if (!refused.length) return { outcome: 'none', restored: 0 };
  return { outcome: 'refused', restored: 0, ...refused[0] };
};

/**
 * Merge what other engines stored into this one, then store the union. `seen` is the value this
 * engine last stored or merged, and so is the result. A dead engine, one whose account was
 * removed, or one older than the stored record writes nothing. Throws when storage fails.
 */
export const saveRestartState = (host: RestartStateHost, scope: string, seen?: string): string | undefined => {
  const store = browserStorage('localStorage');
  if (!store || !sharesLinks(host)) return seen;
  const key = STORAGE_PREFIX + scope;
  const value = store.getItem(key);
  const stored = parse(value);
  if (stored?.record === '' && stored.used >= (startedAt.get(host) ?? 0)) return seen;
  if (value !== null && value !== seen && stored?.record !== '') {
    const refusal = stored ? take(host, scope, stored.record)?.refusal : 'malformed';
    if (refusal === 'version') return seen;
    if (refusal) dropUnreadable(store, key, refusal);
  }
  const record = host.exportRestartState(scope);
  if (!record) return seen;
  const text = toBase64(record);
  if (value !== null && text === stored?.record && Math.abs(Date.now() - stored.used) < DAY_MS) return value;
  const next = format(text);
  store.setItem(key, next);
  return next;
};

/**
 * Remove an account's record when its user removes the account from this browser. What stays is
 * an empty, dated marker, so an engine still running in any tab does not write the record back.
 */
export const forgetRestartState = (venue: string, apiKey: unknown, testnet = false): void => {
  const scope = restartStateScope(venue, apiKey, testnet);
  if (!scope) return;
  const key = STORAGE_PREFIX + scope;
  try {
    browserStorage('sessionStorage')?.removeItem(key);
    const store = browserStorage('localStorage');
    store?.removeItem(key);
    store?.setItem(key, format(''));
  } catch {
    /* Without storage there is no record to keep. */
  }
};
