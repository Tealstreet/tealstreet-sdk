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
