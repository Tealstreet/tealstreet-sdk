import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, expect, it, vi } from 'vitest';

import { checkPack } from './check-pack.mjs';

const root = mkdtempSync(path.join(tmpdir(), 'check-pack-'));
afterEach(() => rmSync(root, { recursive: true, force: true }));

function pack(changed: Record<string, string>): string {
  const files: Record<string, string> = {
    'package.json': '{"private":true,"license":"MIT"}',
    'README.md': "import x from '@tealstreet/cosigned-client';",
    ...{ LICENSE: '', 'THIRD_PARTY_LICENSES.md': '', 'index.js': '', 'index.d.ts': '', 'a.js': '', 'a.d.ts': '' },
    ...{ 'wasm/a/safe_cex_wasm.js': '', 'wasm/a/safe_cex_wasm_bg.wasm': '' },
    ...changed,
  };
  for (const [name, text] of Object.entries(files)) {
    const file = path.join(root, 'package', name);
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, text);
  }
  const names = Object.keys(files).map((name) => `package/${name}`);
  execFileSync('tar', ['-czf', path.join(root, 'a.tgz'), '-C', root, ...names]);
  return path.join(root, 'a.tgz');
}

it('passes a private package with only the expected files', () => {
  vi.spyOn(console, 'log').mockImplementation(() => undefined);
  expect(() => checkPack(pack({}), ['a'])).not.toThrow();
});

it.each([
  ['a package npm would publish', { 'package.json': '{"license":"MIT"}' }, 'package.json is not private'],
  ['a dependency', { 'package.json': '{"private":true,"dependencies":{}}' }, 'has dependencies'],
  ['another licence', { 'package.json': '{"private":true}' }, 'package.json is not MIT'],
  ['an unexpected file', { 'notes.txt': '' }, 'unexpected file notes.txt'],
  ['an internal import', { 'index.js': 'import "@tealstreet/utils"' }, 'an internal package import'],
  ['a tailnet address', { 'index.js': '"100.64.0.1"' }, 'a private network address'],
  ['a private address', { 'index.js': '"http://172.20.1.2/"' }, 'a private network address'],
  ['a deployment host in the README', { 'README.md': 'https://x.workers.dev' }, 'a deployment host'],
])('refuses %s', (_, changed: Record<string, string>, problem) => {
  vi.spyOn(console, 'log').mockImplementation(() => undefined);
  expect(() => checkPack(pack(changed), ['a'])).toThrow(problem);
});

it('passes a release only at its own version and without the private guard', () => {
  vi.spyOn(console, 'log').mockImplementation(() => undefined);
  const release = pack({ 'package.json': '{"version":"1.2.3","license":"MIT"}' });
  expect(() => checkPack(release, ['a'], '1.2.3')).not.toThrow();
  expect(() => checkPack(release, ['a'], '1.2.4')).toThrow('package.json is 1.2.3, not 1.2.4');
  expect(() => checkPack(pack({}), ['a'], '1.2.3')).toThrow('package.json is private');
});
