import { getStorageDir, onStorageOwnerChange, assertStorageSession, isRecord } from '../storage-context';
import { chmodSync, existsSync, mkdirSync, readFileSync, statSync, writeFileSync, renameSync, unlinkSync } from 'fs';
import { join } from 'path';
import crypto from 'crypto';

const DIR = () => getStorageDir();
const LISTENER_FILE = () => join(DIR(), 'listener.json');
const TRUSTED_FILE = () => join(DIR(), 'trusted-clients.json');
const PAIRING_FILE = () => join(DIR(), 'pairing.json');

const CLIENT_ID_MAX = 64;

export interface TrustedClient {
  clientId: string;
  label: string;
  origin: string;
  approvedAt: number;
  /**
   * Approved by a CLI that answers the pairing challenge. An entry without it
   * predates pairing (and may sit in a copy another user could read), so the
   * client is prompted once more before it is trusted again.
   */
  paired?: true;
}

interface TrustedFile {
  clients: TrustedClient[];
}

let cachedListenerId: string | null = null;
let cachedPairingSecret: string | null = null;

function ensureDir(): void {
  if (!existsSync(DIR())) mkdirSync(DIR(), { recursive: true });
}

function atomicWrite(path: string, contents: string): void {
  ensureDir();
  // A fresh name created exclusively, so its owner-only mode always applies: an
  // existing file (a leftover with a reused pid) would keep its own mode.
  const tmp = `${path}.tmp.${process.pid}.${crypto.randomBytes(6).toString('hex')}`;
  try {
    // Owner-only: these files hold the pairing secret and the trusted clients.
    writeFileSync(tmp, contents, { mode: 0o600, flag: 'wx' });
    renameSync(tmp, path);
  } catch (err) {
    try {
      unlinkSync(tmp);
    } catch {
      /* ignore */
    }
    throw err;
  }
}

/**
 * A file written before these were owner-only keeps its old mode until tightened
 * here. True when it is owner-only afterwards.
 */
function restrictToOwner(path: string): boolean {
  if (process.platform === 'win32' || !existsSync(path)) return true;
  try {
    if ((statSync(path).mode & 0o077) !== 0) chmodSync(path, 0o600);
    return true;
  } catch (err) {
    // A file this user cannot chmod (written by sudo) must not stop the listener.
    console.warn(`Could not restrict ${path} to its owner: ${err instanceof Error ? err.message : String(err)}`);
    return false;
  }
}

export function getListenerId(): string {
  assertStorageSession();
  if (cachedListenerId) return cachedListenerId;
  restrictToOwner(TRUSTED_FILE());
  if (existsSync(LISTENER_FILE())) {
    restrictToOwner(LISTENER_FILE());
    try {
      const parsed: unknown = JSON.parse(readFileSync(LISTENER_FILE(), 'utf-8'));
      if (isRecord(parsed) && typeof parsed.listenerId === 'string' && parsed.listenerId.length > 0) {
        cachedListenerId = parsed.listenerId;
        return cachedListenerId;
      }
    } catch {
      /* fall through, regenerate */
    }
  }
  const id = crypto.randomUUID();
  atomicWrite(LISTENER_FILE(), JSON.stringify({ listenerId: id, createdAt: Date.now() }, null, 2));
  cachedListenerId = id;
  return id;
}

/**
 * The secret a browser's FIRST pairing is checked against: the startup check-in
 * registers it under the user's login, and the listener answers each browser's
 * challenge with `computePairingProof` (`./pairing`). It never goes over the
 * socket, so nothing an older CLI left readable (its 0644 listener.json and
 * trusted-clients.json, and the legacy copies profile migration keeps) can answer
 * a fresh challenge. `pairing.json` is only ever written 0600; one found readable by
 * others that cannot be tightened is replaced, never used.
 */
export function getPairingSecret(): string {
  assertStorageSession();
  if (cachedPairingSecret) return cachedPairingSecret;
  // A secret another user could have read is never registered: it is replaced.
  if (existsSync(PAIRING_FILE()) && restrictToOwner(PAIRING_FILE())) {
    try {
      const parsed: unknown = JSON.parse(readFileSync(PAIRING_FILE(), 'utf-8'));
      if (isRecord(parsed) && typeof parsed.pairingSecret === 'string' && /^[0-9a-f]{64}$/.test(parsed.pairingSecret)) {
        cachedPairingSecret = parsed.pairingSecret;
        return cachedPairingSecret;
      }
    } catch {
      /* fall through, regenerate */
    }
  }
  const secret = crypto.randomBytes(32).toString('hex');
  atomicWrite(PAIRING_FILE(), JSON.stringify({ pairingSecret: secret, createdAt: Date.now() }, null, 2));
  cachedPairingSecret = secret;
  return secret;
}

export function loadTrustedClients(): TrustedFile {
  if (!existsSync(TRUSTED_FILE())) return { clients: [] };
  try {
    const parsed: unknown = JSON.parse(readFileSync(TRUSTED_FILE(), 'utf-8'));
    if (!isRecord(parsed) || !Array.isArray(parsed.clients)) return { clients: [] };
    const clients = parsed.clients.filter(
      (client): client is TrustedClient =>
        isRecord(client) &&
        isValidClientId(client.clientId) &&
        typeof client.label === 'string' &&
        typeof client.origin === 'string' &&
        typeof client.approvedAt === 'number' &&
        (client.paired === undefined || client.paired === true),
    );
    return { clients };
  } catch {
    return { clients: [] };
  }
}

function saveTrustedClients(state: TrustedFile): void {
  atomicWrite(TRUSTED_FILE(), JSON.stringify(state, null, 2));
}

function isValidClientId(id: unknown): id is string {
  return typeof id === 'string' && id.length > 0 && id.length <= CLIENT_ID_MAX;
}

/** A paired entry for this client; a pre-pairing one is approved again first. */
export function isTrusted(clientId: string): TrustedClient | undefined {
  return loadTrustedClients().clients.find((c) => c.clientId === clientId && c.paired === true);
}

export function addTrustedClient(entry: { clientId: string; label: string; origin: string }): void {
  if (!isValidClientId(entry.clientId)) {
    throw new Error(`invalid clientId (must be non-empty string ≤${CLIENT_ID_MAX} chars)`);
  }
  const state = loadTrustedClients();
  const existing = state.clients.findIndex((c) => c.clientId === entry.clientId);
  const record: TrustedClient = {
    clientId: entry.clientId,
    label: entry.label.slice(0, 200),
    origin: entry.origin,
    approvedAt: Date.now(),
    paired: true,
  };
  if (existing >= 0) {
    state.clients[existing] = record;
  } else {
    state.clients.push(record);
  }
  saveTrustedClients(state);
}

export function removeTrustedClient(target: string): { removed: TrustedClient[]; matches?: TrustedClient[] } {
  const state = loadTrustedClients();
  let matches = state.clients.filter((c) => c.clientId === target);
  if (matches.length === 0 && target.length >= 8) {
    matches = state.clients.filter((c) => c.clientId.startsWith(target));
  }
  if (matches.length !== 1) {
    return { removed: [], matches };
  }
  state.clients = state.clients.filter((c) => c.clientId !== matches[0].clientId);
  saveTrustedClients(state);
  return { removed: matches };
}

export function removeAllTrustedClients(): number {
  const state = loadTrustedClients();
  const n = state.clients.length;
  state.clients = [];
  saveTrustedClients(state);
  return n;
}

onStorageOwnerChange(() => {
  cachedListenerId = null;
  cachedPairingSecret = null;
});
