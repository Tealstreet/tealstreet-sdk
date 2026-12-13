// `node --test` with the 120 s per-test budget reporter beside the spec reporter
// (TEAL-544). Arguments pass through unchanged: node flags, then test files.
import { spawnSync } from 'node:child_process';

const reporter = new URL('../.github/scripts/node-test-duration-reporter.mjs', import.meta.url).href;
const result = spawnSync(process.execPath, [
  '--test',
  '--test-reporter=spec', '--test-reporter-destination=stdout',
  `--test-reporter=${reporter}`, '--test-reporter-destination=stderr',
  ...process.argv.slice(2),
], { stdio: 'inherit' });

if (result.error) throw result.error;
if (result.signal) process.kill(process.pid, result.signal);
process.exit(result.status ?? 1);
