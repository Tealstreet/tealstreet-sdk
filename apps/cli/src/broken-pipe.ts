type Output = Pick<NodeJS.EventEmitter, 'on'>;
type Signals = Pick<NodeJS.EventEmitter, 'on'>;

// Bun emits this on stdin, errno 5 being EIO, when a hung-up pty refuses raw mode (TEALSTREET-CLI-A).
// With no stdin listener it reaches the crash handlers; a write's EIO arrives on stdout instead.
const RAW_MODE_EIO = /^setRawMode failed with errno: 5$/;
// A run's stops get this long once its terminal is gone; a stalled venue must not keep it alive unseen.
const TERMINAL_GONE_STOP_MS = 10_000;

let runExitCode = (_terminalGone: boolean): number => 0;
let exitRun = (code: number): void => process.exit(code);
const terminalGoneStops = new Set<() => unknown>();
let terminalGone = false;

/** Whether an error says the run's terminal went away: Bun's raw-mode failure on a hung-up pty. */
export const isDeadTerminalError = (error: unknown): boolean =>
  error !== null &&
  typeof error === 'object' &&
  typeof (error as { message?: unknown }).message === 'string' &&
  RAW_MODE_EIO.test((error as { message: string }).message);

/**
 * One stop shared by every caller: the first call runs `stop`, later ones await the same run.
 * A hung-up pty ends readline and the terminal at once; a second, instant run must not let
 * its caller exit while the first is still stopping a chaser.
 */
export function stopOnce(stop: () => unknown): () => Promise<void> {
  let stopping: Promise<void> | undefined;
  return () =>
    (stopping ??= Promise.resolve()
      .then(stop)
      .then(() => undefined));
}

/** Registers what a long-running mode stops when its terminal goes away; returns the unregister. */
export function onTerminalGone(stop: () => unknown): () => void {
  terminalGoneStops.add(stop);
  return () => void terminalGoneStops.delete(stop);
}

/**
 * Ends the run once its terminal is gone (TEALSTREET-CLI-A/B): nobody can read it, and it is not a
 * crash, so nothing is reported. Every registered mode stops first, as on Ctrl+C, so exchanges,
 * algos and recorders close cleanly. Later terminal errors and hangups during that stop are ignored.
 */
export function endOnDeadTerminal(): void {
  if (terminalGone) return;
  terminalGone = true;
  const stops = [...terminalGoneStops].map((stop) => Promise.resolve().then(stop));
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<void>((resolve) => (timer = setTimeout(resolve, TERMINAL_GONE_STOP_MS)));
  void Promise.race([Promise.allSettled(stops), deadline]).then(() => {
    clearTimeout(timer);
    exitRun(runExitCode(true));
  });
}

/**
 * Ends the run quietly when the reader of stdout or stderr closes, as in
 * `tealstreet ... | head`: that is how a pipeline ends, not a crash (TEALSTREET-CLI-9).
 * EIO on them, or a SIGHUP, is the terminal itself going away, which stops the run's modes
 * first: without a SIGHUP listener Bun's default kills the run before any stop. `exitCode` is
 * told whether the terminal going away ended it, so an unfinished `--json` run can exit 129.
 * Only these streams: an EPIPE on an exchange socket or the listener is a real fault,
 * so every other error is rethrown and reaches the crash handlers as before.
 */
export function endQuietlyOnClosedOutput(
  exitCode: (terminalGone: boolean) => number,
  outputs: readonly Output[] = [process.stdout, process.stderr],
  exit: (code: number) => void = (code) => process.exit(code),
  signals: Signals = process,
  // `nohup` ignores SIGHUP and redirects stdout off the terminal; GNU's also moves stdin, BSD's
  // (macOS) leaves it. A listener would replace that ignore, so only a run on a terminal gets one.
  ownsTerminal: boolean = process.stdout.isTTY === true,
): void {
  runExitCode = exitCode;
  exitRun = exit;
  for (const output of outputs) {
    output.on('error', (error: NodeJS.ErrnoException) => {
      if (error?.code === 'EPIPE') return exit(exitCode(false));
      if (error?.code === 'EIO') return endOnDeadTerminal();
      throw error;
    });
  }
  // `on`, not `once`: a second hangup mid-stop would otherwise take the default and kill the run.
  if (ownsTerminal) signals.on('SIGHUP', () => endOnDeadTerminal());
}

/** Test seam: the terminal-gone latch and stops are process state. */
export function resetTerminalGoneForTest(): void {
  terminalGone = false;
  terminalGoneStops.clear();
  runExitCode = () => 0;
  exitRun = (code) => process.exit(code);
}
