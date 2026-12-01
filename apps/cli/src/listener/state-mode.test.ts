import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { mkdtempSync, rmSync, statSync, writeFileSync } from 'node:fs';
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

it.skipIf(process.platform === 'win32')(
  'tightens a listener id and trusted clients written world-readable before the upgrade',
  async () => {
    const id = '0f8b3c4e-6a1d-4b2f-9e7a-5c3d2b1a0f9e';
    writeFileSync(join(dir, 'listener.json'), JSON.stringify({ listenerId: id }), { mode: 0o644 });
    writeFileSync(join(dir, 'trusted-clients.json'), JSON.stringify({ clients: [] }), { mode: 0o644 });
    const state = await import('./state');
    expect(state.getListenerId()).toBe(id);
    expect(mode('listener.json')).toBe(0o600);
    expect(mode('trusted-clients.json')).toBe(0o600);
  },
);
