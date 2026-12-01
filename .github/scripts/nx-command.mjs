import { spawnSync } from 'node:child_process';
import { closeSync, fchmodSync, openSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

// Failing test IDs only (file and title); messages and stacks can quote private source.
export function failingTests(output, limit = 20) {
  const ids = new Set();
  for (const line of output.replace(/\x1b\[[0-9;]*m/g, '').split('\n')) {
    const id = /^\s*(?:\S+:test-ci:\s+)?(?:FAIL\s+(\S.*\S)|not ok \d+ - (\S.*\S))\s*$/.exec(line);
    if (id) ids.add((id[1] ?? id[2]).replace(/\s+(?:\d+m?s|\[ \S+ \])$/, ''));
  }
  const list = [...ids];
  return list.length > limit ? [...list.slice(0, limit), `... and ${list.length - limit} more`] : list;
}

// NX is private even though this workflow runs on a public mirror.
export function runNxCommand(root, label, command, args, directory = process.env.RUNNER_TEMP) {
  if (!directory || !/^[a-z][a-z0-9-]*$/.test(label)) throw new Error('Missing private log directory or invalid gate label');
  const log = openSync(join(directory, `nx-${label}.log`), 'w', 0o600);
  fchmodSync(log, 0o600);
  let child;
  try {
    child = spawnSync(command, args, { cwd: root, stdio: ['ignore', log, log] });
  } finally {
    closeSync(log);
  }
  if (child.error || child.status !== 0) {
    for (const id of failingTests(readFileSync(join(directory, `nx-${label}.log`), 'utf8'))) console.error(`NX ${label} failing: ${id}`);
    throw new Error(`NX ${label} failed (${child.error?.code ?? child.status ?? child.signal}); private output is retained only in the runner temporary directory`);
  }
  console.log(`NX ${label}: success`);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) {
  try {
    const [root, label, command, ...args] = process.argv.slice(2);
    runNxCommand(root, label, command, args);
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
