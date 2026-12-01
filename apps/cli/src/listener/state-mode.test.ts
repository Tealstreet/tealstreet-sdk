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

// Re-check on NX #10710: a pre-upgrade id may already have been read (and its legacy
// copy outlives profile migration), so it is replaced, not merely tightened.
it('replaces a listener id written before ids were owner-only', async () => {
  writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: legacyId }), { mode: 0o600 });
  const state = await import('./state');
  const id = state.getListenerId();
  expect(id).not.toBe(legacyId);
  expect(JSON.parse(readFileSync(join(dir, 'listener.json'), 'utf-8'))).toMatchObject({ listenerId: id, ownerOnly: true });
});

it('keeps an owner-only listener id across restarts', async () => {
  const first = (await import('./state')).getListenerId();
  vi.resetModules();
  expect((await import('./state')).getListenerId()).toBe(first);
});

it.skipIf(process.platform === 'win32')('tightens trusted clients written world-readable before the upgrade', async () => {
  writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: legacyId }), { mode: 0o644 });
  writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [] }), { mode: 0o644 });
  const state = await import('./state');
  state.getListenerId();
  expect(mode('listener.json')).toBe(0o600);
  expect(mode('trusted-clients.json')).toBe(0o600);
});
