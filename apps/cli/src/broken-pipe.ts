/**
 * A write to a stdout or stderr whose reader has closed, as in `tealstreet ... | head`.
 * That is how a pipeline ends, not a crash: exit quietly and report nothing (TEALSTREET-CLI-9).
 */
export function isBrokenPipe(error: unknown): boolean {
  return error instanceof Error && (error as NodeJS.ErrnoException).code === 'EPIPE';
}
