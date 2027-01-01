import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';

export function workspaceScripts(root) {
  const json = (path) => JSON.parse(readFileSync(resolve(root, path), 'utf8'));
  return json('package.json').workspaces
    .flatMap((pattern) => pattern.endsWith('/*')
      ? readdirSync(resolve(root, pattern.slice(0, -2))).map((name) => `${pattern.slice(0, -1)}${name}`)
      : [pattern])
    .filter((directory) => existsSync(resolve(root, directory, 'package.json')))
    .map((directory) => json(`${directory}/package.json`))
    .map(({ name, scripts = {} }) => ({ name, scripts }));
}

// A workspace with both tasks runs the same Vitest suite in each (test-duration.test.cjs holds that), so its
// `test-unit` would only repeat `test-ci` on the same cores. `name#task` ignores Turbo's filters, so a filtered run
// keeps both tasks.
export function runEachSuiteOnce(turboArgs, workspaces) {
  const filtered = turboArgs.some((arg) => /^(--filter|-F|--affected)/.test(arg));
  if (filtered || !turboArgs.includes('test-ci') || !turboArgs.includes('test-unit')) return turboArgs;
  const unitOnly = workspaces
    .filter(({ scripts }) => scripts['test-unit'] && !scripts['test-ci'])
    .map(({ name }) => `${name}#test-unit`);
  return turboArgs.flatMap((arg) => (arg === 'test-unit' ? unitOnly : [arg]));
}
