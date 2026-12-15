import { expect, it } from 'vitest';
import { isBrokenPipe } from './broken-pipe';

const errno = (code: string) => Object.assign(new Error(`${code}: broken pipe, write`), { code, syscall: 'write' });

// TEALSTREET-CLI-9: `tealstreet ... | head` closes stdout; that is a normal end, not a crash.
it('reads only an EPIPE as a closed output pipe', () => {
  expect(isBrokenPipe(errno('EPIPE'))).toBe(true);
  expect(isBrokenPipe(errno('ECONNRESET'))).toBe(false);
  expect(isBrokenPipe(new Error('EPIPE: broken pipe, write'))).toBe(false);
  expect(isBrokenPipe('EPIPE')).toBe(false);
  expect(isBrokenPipe(null)).toBe(false);
  expect(isBrokenPipe(undefined)).toBe(false);
});
