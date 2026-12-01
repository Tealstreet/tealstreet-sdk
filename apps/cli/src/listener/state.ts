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
  /** Approved by a CLI that writes this file 0600. Absent on entries from older, world-readable files. */
  ownerOnly?: true;
}

interface TrustedFile {
  clients: TrustedClient[];
}

let cachedListenerId: string | null = null;
let cachedPairingId: string | null = null;

function ensureDir(): void {
  if (!existsSync(DIR())) mkdirSync(DIR(), { recursive: true });
}

function atomicWrite(path: string, contents: string): void {
  ensureDir();
  const tmp = `${path}.tmp.${process.pid}`;
  // Owner-only: the listener id is what a browser's first pairing trusts.
  writeFileSync(tmp, contents, { mode: 0o600 });
  try {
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

/** A file written before these were owner-only keeps its old mode until tightened here. */
function restrictToOwner(path: string): void {
  if (process.platform === 'win32' || !existsSync(path)) return;
  try {
    if ((statSync(path).mode & 0o077) !== 0) chmodSync(path, 0o600);
  } catch (err) {
    // A file this user cannot chmod (written by sudo) must not stop the listener.
    console.warn(`Could not restrict ${path} to its owner: ${err instanceof Error ? err.message : String(err)}`);
  }
}

export function getListenerId(): string {
  assertStorageSession();
  if (cachedListenerId) return cachedListenerId;
  if (existsSync(LISTENER_FILE())) {
    restrictToOwner(LISTENER_FILE());
    restrictToOwner(TRUSTED_FILE());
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
 * What a browser's FIRST pairing checks: the check-in registers it under the
 * user's login and `welcome` carries it. It is not the listener id, which sat in
 * a world-readable file before these were owner-only (and a legacy copy survives
 * profile migration) and which webhook claims route by, so it can be neither
 * trusted nor rotated. `pairing.json` is new, so it was only ever written 0600.
 */
export function getPairingId(): string {
  assertStorageSession();
  if (cachedPairingId) return cachedPairingId;
  if (existsSync(PAIRING_FILE())) {
    restrictToOwner(PAIRING_FILE());
    try {
      const parsed: unknown = JSON.parse(readFileSync(PAIRING_FILE(), 'utf-8'));
      if (isRecord(parsed) && typeof parsed.pairingId === 'string' && parsed.pairingId.length > 0) {
        cachedPairingId = parsed.pairingId;
        return cachedPairingId;
      }
    } catch {
      /* fall through, regenerate */
    }
  }
  const id = crypto.randomUUID();
  atomicWrite(PAIRING_FILE(), JSON.stringify({ pairingId: id, createdAt: Date.now() }, null, 2));
  cachedPairingId = id;
  return id;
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
        typeof client.approvedAt === 'number',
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

/**
 * A trusted client is welcomed without a prompt, and `welcome` carries the
 * pairing id. Entries from before this file was owner-only may have been read
 * (a legacy copy also survives profile migration), so they are not trusted.
 */
export function isTrusted(clientId: string): TrustedClient | undefined {
  return loadTrustedClients().clients.find((c) => c.clientId === clientId && c.ownerOnly === true);
}

/**
 * A client id from such an entry is refused outright rather than re-approved:
 * approving it again would leave the disclosed copy usable. Current web builds
 * present a fresh id instead (NX `tealstreet:cli:pairingClientId`).
 */
export function isRetiredClientId(clientId: string): boolean {
  return loadTrustedClients().clients.some((c) => c.clientId === clientId && c.ownerOnly !== true);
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
    ownerOnly: true,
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
  cachedPairingId = null;
});
