import { spawn } from 'node:child_process';
import { EventEmitter } from 'node:events';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  endOnDeadTerminal,
  endQuietlyOnClosedOutput,
  isDeadTerminalError,
  onTerminalGone,
  resetTerminalGoneForTest,
  stopOnce,
} from './broken-pipe';

const errno = (code: string) => Object.assign(new Error(`${code}: broken pipe, write`), { code, syscall: 'write' });

it("exits with the run's own code on an EPIPE and rethrows every other output error", () => {
  const stdout = new EventEmitter();
  const stderr = new EventEmitter();
  const exits: number[] = [];
  endQuietlyOnClosedOutput(
    () => 1,
    [stdout, stderr],
    (code) => void exits.push(code),
    new EventEmitter(),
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

// TEALSTREET-CLI-A/B: the terminal went away under a running TUI (a closed SSH session or pty).
// terminal-gone.test.ts drives the same path in a real pty.
describe('a terminal that went away', () => {
  afterEach(() => {
    resetTerminalGoneForTest();
    vi.useRealTimers();
  });

  const eio = () => Object.assign(new Error('EIO: i/o error, write'), { code: 'EIO', errno: -5, syscall: 'write' });

  it('is told apart from other errors', () => {
    expect(isDeadTerminalError(new Error('setRawMode failed with errno: 5'))).toBe(true);
    // A write's EIO arrives on stdout's own 'error' event; one reaching the crash handlers is a file's.
    expect(isDeadTerminalError(eio())).toBe(false);
    expect(isDeadTerminalError(new Error('setRawMode failed with errno: 13'))).toBe(false);
    expect(isDeadTerminalError(errno('ECONNRESET'))).toBe(false);
    expect(isDeadTerminalError(new TypeError("Cannot read properties of undefined (reading 'isTTY')"))).toBe(false);
    expect(isDeadTerminalError('setRawMode failed with errno: 5')).toBe(false);
    expect(isDeadTerminalError(null)).toBe(false);
  });

  it('stops every running mode before exiting with the run’s code, once', async () => {
    const stdout = new EventEmitter();
    const exits: number[] = [];
    endQuietlyOnClosedOutput(
      () => 0,
      [stdout],
      (code) => void exits.push(code),
      new EventEmitter(),
    );
    const stopped: string[] = [];
    onTerminalGone(async () => {
      await new Promise((resolve) => setTimeout(resolve, 5));
      stopped.push('exchanges');
    });
    onTerminalGone(() => void stopped.push('recorder'));

    expect(() => stdout.emit('error', eio())).not.toThrow();
    // A second write, and the raw-mode failure behind it, while those stops run.
    expect(() => stdout.emit('error', eio())).not.toThrow();
    endOnDeadTerminal();
    expect(exits).toEqual([]);
    await vi.waitFor(() => expect(exits).toEqual([0]));
    expect(stopped.sort()).toEqual(['exchanges', 'recorder']);
  });

  it('takes a hangup, and every later one, through the same stop instead of the default kill', async () => {
    const signals = new EventEmitter();
    const exits: number[] = [];
    const hangups: boolean[] = [];
    endQuietlyOnClosedOutput(
      (terminalGone) => (hangups.push(terminalGone), 0),
      [],
      (code) => void exits.push(code),
      signals,
      true,
    );
    const stop = vi.fn(() => new Promise((resolve) => setTimeout(resolve, 5)));
    onTerminalGone(stop);
    signals.emit('SIGHUP');
    signals.emit('SIGHUP');
    expect(signals.listenerCount('SIGHUP')).toBe(1);
    await vi.waitFor(() => expect(exits).toEqual([0]));
    // The run's code is told the terminal ended it, so an unfinished --json run can exit 129.
    expect(hangups).toEqual([true]);
    expect(stop).toHaveBeenCalledTimes(1);
  });

  it('tells the run’s code a write EIO ended it, and a closed pipe did not', async () => {
    const stdout = new EventEmitter();
    const seen: boolean[] = [];
    endQuietlyOnClosedOutput(
      (terminalGone) => (seen.push(terminalGone), 0),
      [stdout],
      () => {},
      new EventEmitter(),
    );
    stdout.emit('error', errno('EPIPE'));
    stdout.emit('error', eio());
    await vi.waitFor(() => expect(seen).toEqual([false, true]));
  });

  it('leaves a run without a terminal to the inherited SIGHUP action, as nohup sets it', () => {
    const signals = new EventEmitter();
    endQuietlyOnClosedOutput(
      () => 0,
      [],
      () => {},
      signals,
      false,
    );
    expect(signals.listenerCount('SIGHUP')).toBe(0);
  });

  it('exits even when a stop throws or never settles', async () => {
    vi.useFakeTimers();
    const exits: number[] = [];
    endQuietlyOnClosedOutput(
      () => 3,
      [],
      (code) => void exits.push(code),
      new EventEmitter(),
    );
    onTerminalGone(() => {
      throw new Error('stop failed');
    });
    onTerminalGone(() => new Promise(() => {}));
    endOnDeadTerminal();
    await vi.advanceTimersByTimeAsync(9_999);
    expect(exits).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(exits).toEqual([3]);
  });

  it('no longer stops a mode that unregistered', async () => {
    const exits: number[] = [];
    endQuietlyOnClosedOutput(
      () => 0,
      [],
      (code) => void exits.push(code),
      new EventEmitter(),
    );
    const stop = vi.fn();
    onTerminalGone(stop)();
    endOnDeadTerminal();
    await vi.waitFor(() => expect(exits).toEqual([0]));
    expect(stop).not.toHaveBeenCalled();
  });
});

describe('a stop shared by readline close and the terminal going away', () => {
  it('runs once, and the second caller waits for the first run to finish', async () => {
    const steps: string[] = [];
    const stop = stopOnce(async () => {
      steps.push('stopping');
      await new Promise((resolve) => setTimeout(resolve, 20));
      steps.push('stopped');
    });
    const close = stop().then(() => steps.push('close exits'));
    const hangup = stop().then(() => steps.push('hangup exits'));
    await Promise.all([close, hangup]);
    expect(steps).toEqual(['stopping', 'stopped', 'close exits', 'hangup exits']);
  });

  it('lets every caller see a failed stop', async () => {
    const stop = stopOnce(() => {
      throw new Error('stop failed');
    });
    await expect(stop()).rejects.toThrow('stop failed');
    await expect(stop()).rejects.toThrow('stop failed');
  });
});
