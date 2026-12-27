import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { CLEAR_SCREEN, CURSOR_HOME, ENTER_ALT_SCREEN, EXIT_ALT_SCREEN, viewportFrame, WatchMode } from './watch-mode';

vi.mock('../footer', () => ({ suspendFooter() {}, resumeFooter() {} }));
vi.mock('../status-line', () => ({ suspendStatusLine() {}, resumeStatusLine() {} }));

const lines = (n: number) => Array.from({ length: n }, (_, i) => `row ${i + 1}`).join('\n');

describe('viewportFrame', () => {
  it('returns content that fits unchanged', () => {
    expect(viewportFrame(lines(5), 10, 80, 3)).toEqual({ frame: lines(5), offset: 0, overflow: false });
  });

  it('keeps the top of a frame taller than the screen and names the visible range', () => {
    const { frame, offset, overflow } = viewportFrame(lines(30), 10, 80, 0);
    const shown = frame.split('\n');
    expect(overflow).toBe(true);
    expect(offset).toBe(0);
    expect(shown).toHaveLength(10);
    expect(shown[0]).toBe('row 1');
    expect(shown[8]).toBe('row 9');
    expect(shown[9]).toContain('lines 1-9 of 30');
  });

  it('clamps the offset so the last line is reachable but never scrolled past', () => {
    const { frame, offset } = viewportFrame(lines(30), 10, 80, 999);
    const shown = frame.split('\n');
    expect(offset).toBe(21);
    expect(shown[8]).toBe('row 30');
    expect(shown[9]).toContain('lines 22-30 of 30');
  });

  it('counts wrapped lines by the rows they occupy', () => {
    const long = 'x'.repeat(200);
    const { frame } = viewportFrame([long, ...lines(20).split('\n')].join('\n'), 10, 80, 0);
    // 200 chars at 80 cols take 3 rows, leaving 6 of the 9 body rows.
    expect(frame.split('\n')).toHaveLength(10);
    expect(frame).toContain('lines 1-9 of 23');
  });

  it('pages through a single line taller than the terminal without losing its beginning', () => {
    const content = 'START' + 'x'.repeat(2000) + 'END';
    const first = viewportFrame(content, 10, 80, 0);
    const last = viewportFrame(content, 10, 80, 999);
    expect(first.frame.split('\n')).toHaveLength(10);
    expect(first.frame).toContain('START');
    expect(first.frame).not.toContain('END');
    expect(last.offset).toBeGreaterThan(0);
    expect(last.frame).toContain('END');
  });

  it('keeps the scroll hint on one row in a narrow terminal', () => {
    const { frame } = viewportFrame(lines(30), 10, 20, 0);
    expect(frame.split('\n')).toHaveLength(10);
    expect(frame.split('\n').at(-1)!.replace(/\x1b\[[0-9;]*m/g, '').length).toBeLessThanOrEqual(20);
  });

  it('lets a one-row terminal scroll every content row without a hint', () => {
    expect(viewportFrame(lines(3), 1, 80, 1)).toMatchObject({frame: 'row 2', offset: 1, overflow: true});
    expect(viewportFrame(lines(3), 1, 80, 999)).toMatchObject({frame: 'row 3', offset: 2});
  });

  it('keeps wide characters and ANSI color when scrolling into a wrapped line', () => {
    const { frame, offset } = viewportFrame('\x1b[31m' + '界'.repeat(30) + '\x1b[0m', 3, 10, 2);
    expect(offset).toBe(2);
    expect(frame.split('\n')[0]).toBe('\x1b[31m' + '界'.repeat(5) + '\x1b[39m');
    expect(frame.split('\n')).toHaveLength(3);
  });

  it('does not count combining marks as extra terminal columns', () => {
    const content = 'e\u0301'.repeat(15);
    expect(viewportFrame(content, 3, 5, 0)).toEqual({frame: content, offset: 0, overflow: false});
  });

  it('removes formatter screen controls before counting and wrapping rows', () => {
    const content = '-'.repeat(79) + '\n' + lines(20);
    expect(viewportFrame(CLEAR_SCREEN + CURSOR_HOME + content, 10, 70, 0))
      .toEqual(viewportFrame(content, 10, 70, 0));
  });

  it('does not split a joined emoji across rows', () => {
    const family = '👨‍👩‍👧';
    const { frame } = viewportFrame('ab' + family + 'x'.repeat(20), 3, 6, 0);
    const first = frame.split('\n')[0];
    expect(first).toBe('ab' + family + 'xx');
    expect(frame).not.toMatch(/\u200d\n|\n\u200d/);
  });
});

describe('WatchMode keys and scrolling (TEAL-53)', () => {
  const tty = Object.getOwnPropertyDescriptor(process.stdout, 'isTTY');
  const rowsDesc = Object.getOwnPropertyDescriptor(process.stdout, 'rows');
  let written = '';

  beforeEach(() => {
    written = '';
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'rows', { configurable: true, value: 10 });
    vi.spyOn(process.stdout, 'write').mockImplementation((chunk: string | Uint8Array) => {
      written += String(chunk);
      return true;
    });
    vi.spyOn(process.stdin, 'resume').mockReturnValue(process.stdin);
    vi.stubEnv('TMUX', '');
    vi.stubEnv('STY', '');
    vi.stubEnv('TERM', 'xterm-256color');
  });

  afterEach(() => {
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
    if (tty) Object.defineProperty(process.stdout, 'isTTY', tty);
    else Reflect.deleteProperty(process.stdout, 'isTTY');
    if (rowsDesc) Object.defineProperty(process.stdout, 'rows', rowsDesc);
    else Reflect.deleteProperty(process.stdout, 'rows');
  });

  const press = (seq: string) => process.stdin.emit('data', Buffer.from(seq, 'latin1'));

  it('scrolls with arrows, PgUp/PgDn and Home/End instead of exiting on them', () => {
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    watch.render(lines(30));
    press('\x1b[B');
    expect(watch.isActive).toBe(true);
    expect(watch.offset).toBe(1);
    press('\x1b[6~');
    expect(watch.offset).toBe(9);
    press('\x1b[A');
    expect(watch.offset).toBe(8);
    press('\x1b[F');
    expect(watch.offset).toBe(21);
    press('\x1b[H');
    expect(watch.offset).toBe(0);
    expect(written).toContain('row 30');
    watch.exit();
  });

  // A wheel notch, or auto-repeat while a frame renders, sends several keys in one chunk.
  it('applies every scroll key in a batched chunk', () => {
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    watch.render(lines(30));
    press('\x1b[B\x1b[B\x1b[B');
    expect(watch.offset).toBe(3);
    press('\x1b[F\x1b[A');
    expect(watch.offset).toBe(20);
    expect(watch.isActive).toBe(true);
    watch.exit();
  });

  it('exits on Ctrl+X even inside a batched chunk', () => {
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    watch.render(lines(30));
    press('\x1b[B\x18');
    expect(watch.isActive).toBe(false);
  });

  it('keeps the scroll position across the live view re-rendering', () => {
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    watch.render(lines(30));
    press('\x1b[6~');
    watch.render(lines(31));
    expect(watch.offset).toBe(8);
    watch.exit();
  });

  it('still exits on a lone Escape', () => {
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    press('\x1b');
    expect(watch.isActive).toBe(false);
  });

  it('leaves the alternate screen when the process exits mid-watch, and only then', () => {
    const exitListeners = () => process.listeners('exit').length;
    const before = exitListeners();
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    expect(exitListeners()).toBe(before + 1);
    written = '';
    process.listeners('exit').at(-1)!.call(process, 1);
    expect(written).toBe(EXIT_ALT_SCREEN);
    watch.exit();
    expect(exitListeners()).toBe(before);
  });

  it('exits through the restore on SIGTERM while the alternate screen shows', () => {
    const exit = vi.spyOn(process, 'exit').mockImplementation((() => undefined) as never);
    const before = process.listeners('SIGTERM').length;
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    expect(process.listeners('SIGTERM')).toHaveLength(before + 1);
    process.listeners('SIGTERM').at(-1)!.call(process, 'SIGTERM');
    expect(exit).toHaveBeenCalledWith(143);
    watch.exit();
    expect(process.listeners('SIGTERM')).toHaveLength(before);
  });

  it('exits through the restore on SIGINT while the alternate screen shows', () => {
    const exit = vi.spyOn(process, 'exit').mockImplementation((() => undefined) as never);
    const before = process.listeners('SIGINT').length;
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    process.listeners('SIGINT').at(-1)!.call(process, 'SIGINT');
    expect(exit).toHaveBeenCalledWith(130);
    watch.exit();
    expect(process.listeners('SIGINT')).toHaveLength(before);
  });

  it('prints the kept watch messages after leaving the alternate screen on a mid-watch exit', () => {
    const watch = new WatchMode({ mode: 'repl', exitTranscript: () => '\n--- Watch messages ---\nboom\n' });
    watch.enter();
    written = '';
    process.listeners('exit').at(-1)!.call(process, 1);
    expect(written).toBe(EXIT_ALT_SCREEN + '\n--- Watch messages ---\nboom\n');
    watch.exit();
  });

  it('never switches redirected output to the alternate screen', () => {
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: false });
    const watch = new WatchMode({ mode: 'cli' });
    watch.enter();
    watch.render(lines(30));
    watch.exit();
    expect(written).not.toContain(ENTER_ALT_SCREEN);
    expect(written).toContain('row 1\nrow 2');
  });

  it('removes formatter clear/home sequences from redirected watch output', () => {
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: false });
    const watch = new WatchMode({ mode: 'cli' });
    watch.enter();
    watch.render(CLEAR_SCREEN + CURSOR_HOME + lines(30));
    watch.exit();
    expect(written).toBe(lines(30));
  });
});
