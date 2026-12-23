import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, expect, it } from 'vitest';

// TEALSTREET-CLI-A/B end to end, in a real pty: Python's `pty` drives it because Node has none.
const hasPython = spawnSync('python3', ['-c', 'import pty'], { encoding: 'utf8' }).status === 0;

// Starts the fixture on a pty; `hangup` closes the terminal and sends SIGHUP twice while the
// chase is stopping, `crash` keeps the terminal open. Prints the fixture's exit code.
const DRIVER = String.raw`
import os, pty, select, signal, sys, time
fixture, log, mode = sys.argv[1:4]
pid, fd = pty.fork()
if pid == 0:
    os.execvp('bun', ['bun', fixture, log, mode])
def drain(seconds):
    end = time.time() + seconds
    while time.time() < end:
        if select.select([fd], [], [], 0.02)[0]:
            try:
                os.read(fd, 65536)
            except OSError:
                return
def ready():
    return os.path.exists(log) and 'ready' in open(log).read()
deadline = time.time() + 15
while not ready() and time.time() < deadline:
    drain(0.05)
drain(0.2)
if mode == 'hangup':
    os.close(fd)
    os.kill(pid, signal.SIGHUP)
    time.sleep(0.1)
    try:
        os.kill(pid, signal.SIGHUP)
    except ProcessLookupError:
        pass
    _, status = os.waitpid(pid, 0)
else:
    while True:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            break
        drain(0.05)
print(os.waitstatus_to_exitcode(status))
`;

let dir: string | undefined;
afterEach(() => {
  if (dir) rmSync(dir, { recursive: true, force: true });
  dir = undefined;
});

const run = (mode: 'hangup' | 'crash') => {
  dir = mkdtempSync(join(tmpdir(), 'terminal-gone-'));
  const log = join(dir, 'log');
  const result = spawnSync(
    'python3',
    ['-c', DRIVER, join(import.meta.dirname, 'terminal-gone.fixture.ts'), log, mode],
    {
      encoding: 'utf8',
      timeout: 30_000,
    },
  );
  expect(result.error).toBeUndefined();
  return { status: Number(result.stdout.trim()), lines: readFileSync(log, 'utf8').trim().split('\n') };
};

it.skipIf(!hasPython)(
  'stops the running chase once, exits once and reports nothing when the terminal hangs up',
  () => {
    const { status, lines } = run('hangup');
    expect(status).toBe(0);
    expect(lines.filter((line) => line.startsWith('sentry-event'))).toEqual([]);
    expect(lines.filter((line) => line !== 'terminal-error')).toEqual([
      'ready',
      'chase-stopping',
      'chase-stopped',
      'exit 0',
    ]);
  },
  40_000,
);

it.skipIf(!hasPython)(
  'still reports any other uncaught error',
  () => {
    const { status, lines } = run('crash');
    expect(status).toBe(1);
    expect(lines.filter((line) => line.startsWith('sentry-event')).length).toBeGreaterThan(0);
    expect(lines).not.toContain('chase-stopping');
  },
  40_000,
);
