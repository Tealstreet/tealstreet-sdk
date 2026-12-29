import { sha256 } from '@noble/hashes/sha2.js';
import { bytesToHex, utf8ToBytes } from '@noble/hashes/utils.js';

import { browserStorage } from './restartState';

/**
 * The coins an account's page engines have an unanswered order on, kept in this browser's
 * localStorage so the engine that replaces one still holds them (TEAL-1371). Each engine writes
 * its own entry, coin names only, before an order leaves; a new engine takes over every entry of
 * its account. The scope is a hash of what names the venue account, never the key itself.
 */
const STORAGE_PREFIX = 'tealstreet.heldOrders\n';
/** As the engine names it: every coin of the account. */
export const WHOLE_ACCOUNT = '';

type AccountOptions = {
  key?: string;
  testnet?: boolean;
  applicationId?: unknown;
  apiKeyIndex?: unknown;
  subaccount?: unknown;
  vault?: unknown;
  grvtTradingAccountId?: unknown;
  paradexAddress?: unknown;
  auth?: { userAddress?: unknown };
  extra?: { hyrotraderMode?: unknown };
};

/** The account scope, or undefined for an account without a key. */
export const heldOrdersScope = (venue: string, options: AccountOptions): string | undefined => {
  const key = options.key?.trim();
  if (!key) return undefined;
  const account = [
    venue,
    options.testnet === true,
    key,
    options.applicationId,
    options.apiKeyIndex,
    options.subaccount,
    options.vault,
    options.grvtTradingAccountId,
    options.paradexAddress,
    options.auth?.userAddress,
    options.extra?.hyrotraderMode,
  ].map((part) => (part === undefined || part === null ? '' : String(part)));
  return bytesToHex(sha256(utf8ToBytes(`tealstreet held orders\0${JSON.stringify(account)}`)));
};

const entryKey = (scope: string, engine: string) => `${STORAGE_PREFIX}${scope}\n${engine}`;

/** Joins held names as the engine does; the whole account swallows every coin. */
export const joinHeld = (names: string[]): string | undefined => {
  if (!names.length) return undefined;
  return names.includes(WHOLE_ACCOUNT) ? WHOLE_ACCOUNT : [...new Set(names)].sort().join(',');
};

/** Store what `engine` holds; nothing held removes its entry. Throws when storage fails. */
export const storeHeldOrders = (scope: string, engine: string, held: string | undefined): void => {
  const store = browserStorage('localStorage');
  if (held === undefined) store?.removeItem(entryKey(scope, engine));
  else store?.setItem(entryKey(scope, engine), JSON.stringify(held.split(',')));
};

const readEntry = (value: string | null): string[] => {
  try {
    const names: unknown = JSON.parse(value ?? '');
    if (Array.isArray(names) && names.length && names.every((name) => typeof name === 'string')) return names;
  } catch {
    /* Unreadable: the coin is unknown. */
  }
  return [WHOLE_ACCOUNT];
};

/** What the account's other engines left, and a way to remove it once this engine has stored it. An
 * entry that cannot be read names the whole account. */
export const heldOrdersOfOthers = (
  scope: string,
  engine: string,
): { held: string | undefined; forget: () => void } => {
  const store = browserStorage('localStorage');
  if (!store) return { held: undefined, forget: () => {} };
  try {
    const keys = Array.from({ length: store.length }, (_, index) => store.key(index)).filter(
      (key): key is string => key?.startsWith(entryKey(scope, '')) === true && key !== entryKey(scope, engine),
    );
    return {
      held: joinHeld(keys.flatMap((key) => readEntry(store.getItem(key)))),
      forget: () => keys.forEach((key) => store.removeItem(key)),
    };
  } catch {
    return { held: WHOLE_ACCOUNT, forget: () => {} };
  }
};

/** This page's live engines by account: one that closes late leaves its hold to the others. */
const pageEngines = new Map<string, Set<() => void>>();

/** Join the account's live engines; the result leaves them, calling the others when `left` is true. */
export const joinPageEngines = (scope: string, takeOver: () => void): ((left: boolean) => void) => {
  const engines = pageEngines.get(scope) ?? new Set();
  pageEngines.set(scope, engines.add(takeOver));
  return (left) => {
    engines.delete(takeOver);
    if (!engines.size) pageEngines.delete(scope);
    if (left) for (const other of [...engines]) other();
  };
};
