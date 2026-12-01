import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

let dir = '';
vi.mock('../storage-context', () => ({
  getStorageDir: () => dir,
  assertStorageSession: () => {},
  onStorageOwnerChange: () => {},
  isRecord: (value: unknown) => typeof value === 'object' && value !== null && !Array.isArray(value),
}));

beforeEach(() => {
  vi.resetModules();
  dir = mkdtempSync(join(tmpdir(), 'cli-listener-mode-'));
});
afterEach(() => rmSync(dir, { recursive: true, force: true }));

const mode = (file: string) => statSync(join(dir, file)).mode & 0o777;

// Review on #3941: every listener state file is owner-only, the listener id included.
it.skipIf(process.platform === 'win32')('writes a new listener id owner-only', async () => {
  const state = await import('./state');
  state.getListenerId();
  expect(mode('listener.json')).toBe(0o600);
});

const legacyId = '0f8b3c4e-6a1d-4b2f-9e7a-5c3d2b1a0f9e';

// NX #10710: the listener id stays put (webhook claims route by it); a first pairing is
// checked against a separate secret that never crosses the socket and is only ever 0600.
it('keeps a pre-upgrade listener id, and keeps the pairing secret apart from it', async () => {
  writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: legacyId }), { mode: 0o600 });
  const state = await import('./state');
  expect(state.getListenerId()).toBe(legacyId);
  const secret = state.getPairingSecret();
  expect(secret).toMatch(/^[0-9a-f]{64}$/);
  expect(JSON.parse(readFileSync(join(dir, 'pairing.json'), 'utf-8'))).toMatchObject({ pairingSecret: secret });
});

it('keeps the pairing secret across restarts', async () => {
  const first = (await import('./state')).getPairingSecret();
  vi.resetModules();
  expect((await import('./state')).getPairingSecret()).toBe(first);
});

it.skipIf(process.platform === 'win32')('writes the pairing secret owner-only', async () => {
  (await import('./state')).getPairingSecret();
  expect(mode('pairing.json')).toBe(0o600);
});

it.skipIf(process.platform === 'win32')(
  'tightens a listener id and trusted clients written world-readable before the upgrade',
  async () => {
    writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: legacyId }), { mode: 0o644 });
    writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [] }), { mode: 0o644 });
    const state = await import('./state');
    expect(state.getListenerId()).toBe(legacyId);
    expect(mode('listener.json')).toBe(0o600);
    expect(mode('trusted-clients.json')).toBe(0o600);
  },
);

// Review on #3941 at 0ebf311d: trusted clients are tightened even when the listener file is gone.
it.skipIf(process.platform === 'win32')('tightens trusted clients when no listener id is on disk', async () => {
  writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [] }), { mode: 0o644 });
  (await import('./state')).getListenerId();
  expect(mode('trusted-clients.json')).toBe(0o600);
});

// Review on #3941 at 0ebf311d: a leftover temp file under this pid keeps its own mode if
// reopened, so the secret must go to a fresh, exclusively created one.
it.skipIf(process.platform === 'win32')('never writes the pairing secret through a loose leftover temp file', async () => {
  writeFileSync(join(dir, `pairing.json.tmp.${process.pid}`), '', { mode: 0o644 });
  (await import('./state')).getPairingSecret();
  expect(mode('pairing.json')).toBe(0o600);
});

// NX #10710 review: an entry from before pairing may sit in a copy another user could read,
// so that client is prompted once more; approving it again records it as paired.
it('asks a pre-pairing trusted client to approve once more', async () => {
  const legacy = { clientId: 'browser', label: 'Old tab', origin: 'https://v3.tealstreet.io', approvedAt: 1 };
  writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [legacy] }), { mode: 0o600 });
  const state = await import('./state');
  expect(state.isTrusted('browser')).toBeUndefined();
  expect(state.loadTrustedClients().clients).toHaveLength(1);
  state.addTrustedClient({ clientId: 'browser', label: 'Old tab', origin: 'https://v3.tealstreet.io' });
  expect(state.isTrusted('browser')).toMatchObject({ clientId: 'browser', paired: true });
  expect(state.loadTrustedClients().clients).toHaveLength(1);
});

// Review on #3948 at bdf1eb7e: only a literal `paired: true` skips the prompt.
it.each([['"true"', 'true'], ['false', false], ['1', 1]])('never trusts a client whose paired is %s', async (_, paired) => {
  const entry = { clientId: 'browser', label: 'Tab', origin: 'https://v3.tealstreet.io', approvedAt: 1, paired };
  writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [entry] }), { mode: 0o600 });
  expect((await import('./state')).isTrusted('browser')).toBeUndefined();
});
