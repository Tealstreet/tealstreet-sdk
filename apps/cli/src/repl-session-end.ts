/**
 * How every readline the REPL builds ends the session: `startRepl`'s and each one
 * `recreateReadline` builds after a watch screen. They used to end it separately, and the
 * recreated one exited without the session's stop, cutting a chase's cleanup short on a hangup
 * (review on #4560). Keep every end of the REPL session here.
 */
let stopSession: () => Promise<void> = async () => {};
let exitRun = (code: number): void => process.exit(code);

/** The session's shared stop (`stopOnce`), set once the REPL has started what it must stop. */
export function setReplSessionStop(stop: () => Promise<void>, exit: (code: number) => void = process.exit): void {
  stopSession = stop;
  exitRun = exit;
}

export const isReplExitCommand = (command: string): boolean => command === 'exit' || command === 'quit';

/** Stops the session, then exits 0. Every caller awaits the same stop, so none exits mid-cleanup. */
export async function endReplSession(): Promise<void> {
  await stopSession();
  exitRun(0);
}

/**
 * Ends the session when `rl` closes for real (EOF or Ctrl+D), not when it is
 * replaced. `beforeEnd` runs first, synchronously.
 */
export function endReplSessionOnClose(
  rl: { on(event: 'close', listener: () => void): unknown },
  isReplacing: () => boolean,
  beforeEnd?: () => void,
): void {
  rl.on('close', () => {
    if (isReplacing()) return;
    beforeEnd?.();
    void endReplSession();
  });
}
