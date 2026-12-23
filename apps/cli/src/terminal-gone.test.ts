import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, expect, it } from 'vitest';

// TEALSTREET-CLI-A/B end to end, in a real pty: Python's `pty` drives it because Node has none.
const hasPython = spawnSync('python3', ['-c', 'import pty'], { encoding: 'utf8' }).status === 0;

// Starts the fixture on a pty; `crash` keeps the terminal open, every other mode closes it and
// sends SIGHUP twice. `gnu-nohup` runs it under the system nohup, which also moves stdin off the
// terminal; `bsd-nohup` does what macOS nohup does instead: ignore SIGHUP and redirect only
// stdout and stderr, leaving stdin on the terminal. Prints the fixture's exit code.
const DRIVER = String.raw`
import os, pty, select, signal, sys, time
fixture, log, mode = sys.argv[1:4]
pid, fd = pty.fork()
if pid == 0:
    os.chdir(os.path.dirname(log))
    if mode == 'gnu-nohup':
        os.execvp('nohup', ['nohup', 'bun', fixture, log, 'detached'])
    if mode == 'bsd-nohup':
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        out = os.open('nohup.out', os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        os.dup2(out, 1)
        os.dup2(out, 2)
        os.execvp('bun', ['bun', fixture, log, 'detached'])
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
if mode != 'crash':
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

const run = (mode: 'hangup' | 'crash' | 'gnu-nohup' | 'bsd-nohup') => {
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
    // The raw-mode failure reached the crash handlers, so Sentry's filter was exercised.
    expect(lines).toContain('terminal-error');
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

// nohup ignores SIGHUP so a recorder or `cross-trade run` outlives the SSH session; a
// listener would replace that ignore (review on #4560).
it.skipIf(!hasPython).each(['gnu-nohup', 'bsd-nohup'] as const)(
  'keeps running under %s when the terminal hangs up',
  (mode) => {
    const { status, lines } = run(mode);
    expect(status).toBe(0);
    expect(lines).toEqual(['ready', 'finished', 'exit 0']);
  },
  40_000,
);
