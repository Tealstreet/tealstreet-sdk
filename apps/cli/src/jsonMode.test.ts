import { describe, expect, it, vi } from 'vitest';

import { isJsonMode } from './jsonMode';

describe('isJsonMode', () => {
  it('is on for a --json flag and off for one inside a quoted exec command', () => {
    expect(isJsonMode(['whoami', '--json'])).toBe(true);
    expect(isJsonMode(['exec', 'buy --json'])).toBe(false);
    expect(isJsonMode(['whoami'])).toBe(false);
  });
});

describe('jsonExitCode', () => {
  const fresh = async () => {
    vi.resetModules();
    return import('./jsonMode');
  };
  const writes = () =>
    vi.spyOn(process.stdout, 'write').mockImplementation(((_chunk: unknown, done?: () => void) => {
      done?.();
      return true;
    }) as typeof process.stdout.write);

  it('follows the document already out, and is 0 before one is', async () => {
    const write = writes();
    try {
      const failed = await fresh();
      expect(failed.jsonExitCode()).toBe(0);
      await failed.emitJson({ ok: false, code: 'INTERNAL_ERROR' });
      expect(failed.jsonExitCode()).toBe(1);

      const passed = await fresh();
      await passed.emitJson({ ok: true });
      expect(passed.jsonExitCode()).toBe(0);
    } finally {
      write.mockRestore();
    }
  });

  it('is 129 when the terminal ended the run before its document, as a SIGHUP did', async () => {
    const write = writes();
    try {
      const unfinished = await fresh();
      expect(unfinished.jsonTerminalGoneExitCode()).toBe(129);
      const failed = await fresh();
      await failed.emitJson({ ok: false, code: 'INTERNAL_ERROR' });
      expect(failed.jsonTerminalGoneExitCode()).toBe(1);
      const passed = await fresh();
      await passed.emitJson({ ok: true });
      expect(passed.jsonTerminalGoneExitCode()).toBe(0);
    } finally {
      write.mockRestore();
    }
  });
});
