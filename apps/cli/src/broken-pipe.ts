type Output = Pick<NodeJS.EventEmitter, 'on'>;

/**
 * Ends the run quietly when the reader of stdout or stderr closes, as in
 * `tealstreet ... | head`: that is how a pipeline ends, not a crash (TEALSTREET-CLI-9).
 * Only these streams: an EPIPE on an exchange socket or the listener is a real fault,
 * so every other error is rethrown and reaches the crash handlers as before.
 */
export function endQuietlyOnClosedOutput(
  exitCode: () => number,
  outputs: readonly Output[] = [process.stdout, process.stderr],
  exit: (code: number) => void = (code) => process.exit(code),
): void {
  for (const output of outputs) {
    output.on('error', (error: NodeJS.ErrnoException) => {
      if (error?.code === 'EPIPE') return exit(exitCode());
      throw error;
    });
  }
}
