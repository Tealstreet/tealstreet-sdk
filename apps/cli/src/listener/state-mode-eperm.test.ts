import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { mkdtempSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

let dir = '';
vi.mock('fs', async (original) => ({
  ...(await original<typeof import('fs')>()),
  chmodSync: () => {
    throw Object.assign(new Error('EPERM: operation not permitted'), { code: 'EPERM' });
  },
}));
vi.mock('../storage-context', () => ({
  getStorageDir: () => dir,
  assertStorageSession: () => {},
  onStorageOwnerChange: () => {},
  isRecord: (value: unknown) => typeof value === 'object' && value !== null && !Array.isArray(value),
}));

beforeEach(() => {
  vi.resetModules();
  dir = mkdtempSync(join(tmpdir(), 'cli-listener-eperm-'));
});
afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
  vi.restoreAllMocks();
});

// Review on #3941 at 1dc358d4: a listener file this user cannot chmod (written by sudo)
// must leave the listener working, with a visible warning, not throw.
it.skipIf(process.platform === 'win32')('keeps the listener id when the file cannot be tightened', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const id = '0f8b3c4e-6a1d-4b2f-9e7a-5c3d2b1a0f9e';
  writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: id }), { mode: 0o644 });
  const state = await import('./state');
  expect(state.getListenerId()).toBe(id);
  expect(warn).toHaveBeenCalledWith(expect.stringContaining('Could not restrict'));
});

// Review on #3941 at 0ebf311d: a pairing secret others could read is replaced, never registered.
it.skipIf(process.platform === 'win32')('replaces a pairing secret it cannot restrict to its owner', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const exposed = 'a'.repeat(64);
  writeFileSync(join(dir, 'pairing.json'), JSON.stringify({ pairingSecret: exposed }), { mode: 0o644 });
  const secret = (await import('./state')).getPairingSecret();
  expect(secret).toMatch(/^[0-9a-f]{64}$/);
  expect(secret).not.toBe(exposed);
  expect(statSync(join(dir, 'pairing.json')).mode & 0o777).toBe(0o600);
});
