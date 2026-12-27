import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { disableFooter, enableFooter } from '../footer';
import { __resetScrollRegionForTest } from '../scroll-region';
import { disableStatusLine, enableStatusLine } from '../status-line';
import { CLEAR_SCREEN, CURSOR_HOME, ENTER_ALT_SCREEN, EXIT_ALT_SCREEN, WatchMode } from './watch-mode';

// TEAL-1241: the exact bytes around a view. The cursor must be back where the output ended when
// the terminal saves it (`?1049h`), or the prompt returns to row 1 and overwrites the screen.
describe('bytes on open and close', () => {
  const FRAME = CURSOR_HOME + CLEAR_SCREEN + 'view';
  const RELEASE = '\x1b7\x1b[r\x1b[8;1H\x1b[J\x1b8';
  const REAPPLY = '\x1bD\x1bD\x1bD\x1b[3A\x1b7\x1b[1;7r\x1b8';

  const saved = ['isTTY', 'rows', 'columns'].map(
    (key) => [key, Object.getOwnPropertyDescriptor(process.stdout, key)] as const,
  );
  const setStdout = (key: string, value: unknown) =>
    Object.defineProperty(process.stdout, key, { configurable: true, value });
  let written = '';

  beforeEach(() => {
    __resetScrollRegionForTest();
    setStdout('isTTY', true);
    setStdout('rows', 10);
    setStdout('columns', 40);
    written = '';
    vi.spyOn(process.stdout, 'write').mockImplementation((chunk: string | Uint8Array) => {
      written += String(chunk);
      return true;
    });
    vi.spyOn(process.stdin, 'resume').mockReturnValue(process.stdin);
    for (const name of ['TMUX', 'STY', 'TEALSTREET_PINNED_SURFACES']) vi.stubEnv(name, '');
    vi.stubEnv('TERM', 'xterm-256color');
  });

  afterEach(() => {
    disableFooter();
    disableStatusLine();
    __resetScrollRegionForTest();
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
    for (const [key, desc] of saved) {
      if (desc) Object.defineProperty(process.stdout, key, desc);
      else Reflect.deleteProperty(process.stdout, key);
    }
  });

  const openWithPinnedRows = () => {
    enableStatusLine();
    enableFooter();
    written = '';
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter(() => watch.render('view'));
    return watch;
  };

  it('removes the pinned rows with the cursor kept, and re-pins them after the switch back', () => {
    const watch = openWithPinnedRows();
    expect(written).toBe(RELEASE + ENTER_ALT_SCREEN + FRAME);
    written = '';
    watch.exit();
    expect(written.startsWith(EXIT_ALT_SCREEN + REAPPLY)).toBe(true);
    // Nothing after the switch back may erase the screen or leave the cursor moved.
    expect(written).not.toMatch(/\x1b\[[0-3]?J/);
    expect(written.replace(/\x1b7[^]*?\x1b8/g, '')).toBe(EXIT_ALT_SCREEN + '\x1bD\x1bD\x1bD\x1b[3A');
  });

  it('re-pins for the new size when the window was resized while the view was open', () => {
    const watch = openWithPinnedRows();
    setStdout('rows', 16);
    written = '';
    process.stdout.emit('resize');
    expect(written).toBe('');
    watch.exit();
    expect(written.startsWith(EXIT_ALT_SCREEN + REAPPLY.replace('1;7r', '1;13r'))).toBe(true);
  });

  it.each([
    ['TERM', 'linux'],
    ['STY', '1.pts-0.host'],
    ['TMUX', '/tmp/tmux-1000/default,1,0'],
  ])('scrolls the screen up before drawing where the switch may be ignored (%s=%s)', (name, value) => {
    vi.stubEnv(name, value);
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter(() => watch.render('view'));
    expect(written).toBe(ENTER_ALT_SCREEN + '\x1b[10;1H' + '\n'.repeat(10) + FRAME);
    written = '';
    watch.exit();
    expect(written).toBe(CURSOR_HOME + '\x1b[J' + EXIT_ALT_SCREEN);
  });

  it('closes the view before an error in the first frame reaches the caller', () => {
    const onCleanup = vi.fn();
    const watch = new WatchMode({ mode: 'repl', onCleanup });
    expect(() =>
      watch.enter(() => {
        throw new Error('no data');
      }),
    ).toThrow('no data');
    expect(written).toBe(ENTER_ALT_SCREEN + EXIT_ALT_SCREEN);
    expect(onCleanup).toHaveBeenCalledOnce();
    expect(watch.isActive).toBe(false);
  });
});
