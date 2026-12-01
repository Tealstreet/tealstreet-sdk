import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { ENTER_ALT_SCREEN, viewportFrame, WatchMode } from './watch-mode';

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
    expect(frame.split('\n')).toHaveLength(8);
    expect(frame).toContain('lines 1-7 of 21');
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
  });

  afterEach(() => {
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

  it('never switches redirected output to the alternate screen', () => {
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: false });
    const watch = new WatchMode({ mode: 'cli' });
    watch.enter();
    watch.render(lines(30));
    watch.exit();
    expect(written).not.toContain(ENTER_ALT_SCREEN);
    expect(written).toContain('row 1\nrow 2');
  });
});
