import { spawn } from 'node:child_process';
import { EventEmitter } from 'node:events';
import { join } from 'node:path';
import { expect, it } from 'vitest';
import { endQuietlyOnClosedOutput } from './broken-pipe';

const errno = (code: string) => Object.assign(new Error(`${code}: broken pipe, write`), { code, syscall: 'write' });

it("exits with the run's own code on an EPIPE and rethrows every other output error", () => {
  const stdout = new EventEmitter();
  const stderr = new EventEmitter();
  const exits: number[] = [];
  endQuietlyOnClosedOutput(
    () => 1,
    [stdout, stderr],
    (code) => void exits.push(code),
  );

  stdout.emit('error', errno('EPIPE'));
  stderr.emit('error', errno('EPIPE'));
  expect(exits).toEqual([1, 1]);

  const reset = errno('ECONNRESET');
  expect(() => stdout.emit('error', reset)).toThrow(reset);
  expect(exits).toEqual([1, 1]);
});

// TEALSTREET-CLI-9 end to end: the reader closes mid-output, as `| head` does.
it('ends a run quietly with status 0 when its stdout reader closes', async () => {
  const child = spawn('bun', [join(import.meta.dirname, 'broken-pipe.fixture.ts')], {
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', (chunk) => (stderr += chunk));
  child.stdout.once('data', () => child.stdout.destroy());
  const status = await new Promise<number | null>((resolve) => child.on('exit', resolve));
  expect(stderr).toBe('');
  expect(status).toBe(0);
}, 20_000);
