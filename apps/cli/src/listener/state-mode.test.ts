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

// Review on #3941: a browser's first pairing trusts this id, so another OS user must not read it.
it.skipIf(process.platform === 'win32')('writes a new listener id owner-only', async () => {
  const state = await import('./state');
  state.getListenerId();
  expect(mode('listener.json')).toBe(0o600);
});

const legacyId = '0f8b3c4e-6a1d-4b2f-9e7a-5c3d2b1a0f9e';

// Re-checks on NX #10710: webhook claims route by the listener id, so it stays put;
// first pairing trusts a separate pairing id that was only ever written owner-only.
it('keeps a pre-upgrade listener id, and keeps the pairing id apart from it', async () => {
  writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: legacyId }), { mode: 0o600 });
  const state = await import('./state');
  expect(state.getListenerId()).toBe(legacyId);
  const pairingId = state.getPairingId();
  expect(pairingId).not.toBe(legacyId);
  expect(JSON.parse(readFileSync(join(dir, 'pairing.json'), 'utf-8'))).toMatchObject({ pairingId });
});

it('keeps the pairing id across restarts', async () => {
  const first = (await import('./state')).getPairingId();
  vi.resetModules();
  expect((await import('./state')).getPairingId()).toBe(first);
});

it.skipIf(process.platform === 'win32')('writes the pairing id owner-only', async () => {
  (await import('./state')).getPairingId();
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

// Re-check @753127e6 on NX #10710: a client id from an older, readable trusted-clients.json
// replayed in hello must not be welcomed (and handed the pairing id) without a prompt.
it('retires a client id trusted before trusted clients were owner-only', async () => {
  const legacy = { clientId: 'legacy-client', label: 'old', origin: 'https://preview.tealstreet.io', approvedAt: 1 };
  writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [legacy] }), { mode: 0o644 });
  const state = await import('./state');
  expect(state.isTrusted('legacy-client')).toBeUndefined();
  expect(state.isRetiredClientId('legacy-client')).toBe(true);
  // An unknown id is prompted as before, and an approval is trusted, not retired.
  expect(state.isRetiredClientId('fresh-client')).toBe(false);
  state.addTrustedClient({ clientId: 'fresh-client', label: 'new', origin: legacy.origin });
  expect(state.isTrusted('fresh-client')).toMatchObject({ ownerOnly: true });
  expect(state.isRetiredClientId('fresh-client')).toBe(false);
});
