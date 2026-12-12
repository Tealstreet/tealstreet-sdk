import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const turbo = fileURLToPath(new URL('../../node_modules/turbo/bin/turbo', import.meta.url));
const reporter = fileURLToPath(new URL('./test-duration-reporter.mjs', import.meta.url));
const args = process.argv.slice(2);
if (args[0] !== 'turbo' || args[1] !== 'run') throw new Error('Expected turbo run followed by test tasks.');
const separator = args.indexOf('--');
const turboArgs = separator < 0 ? args : args.slice(0, separator);
const testArgs = separator < 0 ? [] : args.slice(separator + 1);
const result = spawnSync(process.execPath, [
  turbo, ...turboArgs.slice(1), '--',
  '--reporter=default', `--reporter=${reporter}`, ...testArgs,
], { stdio: 'inherit' });

if (result.error) throw result.error;
if (result.signal) process.kill(process.pid, result.signal);
process.exit(result.status ?? 1);
