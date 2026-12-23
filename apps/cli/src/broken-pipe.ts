type Output = Pick<NodeJS.EventEmitter, 'on'>;

// Bun's `setRawMode` failure on a hung-up pty, errno 5 being EIO (TEALSTREET-CLI-A).
const RAW_MODE_EIO = /^setRawMode failed with errno: 5$/;
// A run's stops get this long once its terminal is gone; a stalled venue must not keep it alive unseen.
const TERMINAL_GONE_STOP_MS = 10_000;

let runExitCode = (): number => 0;
let exitRun = (code: number): void => process.exit(code);
const terminalGoneStops = new Set<() => unknown>();
let terminalGone = false;

/**
 * Whether an error says the run's terminal went away (a closed SSH session or pty): EIO from
 * `setRawMode`, or EIO on a read or write of a stream rather than a file (a file error names its `path`).
 */
export const isDeadTerminalError = (error: unknown): boolean => {
  if (error === null || typeof error !== 'object') return false;
  const { code, syscall, path, message } = error as Record<string, unknown>;
  if (typeof message === 'string' && RAW_MODE_EIO.test(message)) return true;
  return code === 'EIO' && (syscall === 'write' || syscall === 'read') && path === undefined;
};

/** Registers what a long-running mode stops when its terminal goes away; returns the unregister. */
export function onTerminalGone(stop: () => unknown): () => void {
  terminalGoneStops.add(stop);
  return () => void terminalGoneStops.delete(stop);
}

/**
 * Ends the run once its terminal is gone (TEALSTREET-CLI-A/B): nobody can read it, and it is not a
 * crash, so nothing is reported. Every registered mode stops first, as on Ctrl+C, so exchanges,
 * algos and recorders close cleanly. Later terminal errors during that stop are ignored.
 */
export function endOnDeadTerminal(): void {
  if (terminalGone) return;
  terminalGone = true;
  const stops = [...terminalGoneStops].map((stop) => Promise.resolve().then(stop));
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<void>((resolve) => (timer = setTimeout(resolve, TERMINAL_GONE_STOP_MS)));
  void Promise.race([Promise.allSettled(stops), deadline]).then(() => {
    clearTimeout(timer);
    exitRun(runExitCode());
  });
}

/**
 * Ends the run quietly when the reader of stdout or stderr closes, as in
 * `tealstreet ... | head`: that is how a pipeline ends, not a crash (TEALSTREET-CLI-9).
 * EIO on them is the terminal itself going away, which stops the run's modes first.
 * Only these streams: an EPIPE on an exchange socket or the listener is a real fault,
 * so every other error is rethrown and reaches the crash handlers as before.
 */
export function endQuietlyOnClosedOutput(
  exitCode: () => number,
  outputs: readonly Output[] = [process.stdout, process.stderr],
  exit: (code: number) => void = (code) => process.exit(code),
): void {
  runExitCode = exitCode;
  exitRun = exit;
  for (const output of outputs) {
    output.on('error', (error: NodeJS.ErrnoException) => {
      if (error?.code === 'EPIPE') return exit(exitCode());
      if (error?.code === 'EIO') return endOnDeadTerminal();
      throw error;
    });
  }
}

/** Test seam: the terminal-gone latch and stops are process state. */
export function resetTerminalGoneForTest(): void {
  terminalGone = false;
  terminalGoneStops.clear();
  runExitCode = () => 0;
  exitRun = (code) => process.exit(code);
}
