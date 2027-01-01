import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  __resetScrollRegionForTest,
  alertRow,
  computeRegion,
  pinnedSurfacesEnabled,
  reserveAlert,
  reserveBottom,
  resetRegion,
  suspendRegion,
} from './scroll-region';

describe('computeRegion', () => {
  it('returns null when nothing is reserved (full-screen)', () => {
    expect(computeRegion(24, 0)).toBeNull();
  });

  // TEAL-53: a region whose top margin is not row 1 discards scrolled-off lines
  // instead of saving them to scrollback (xterm, VTE, Konsole, xterm.js).
  it('always starts the region at row 1', () => {
    expect(computeRegion(24, 2)).toEqual([1, 22]);
    expect(computeRegion(24, 3)).toEqual([1, 21]);
  });

  it('still yields a region with exactly one scrollable row', () => {
    expect(computeRegion(4, 3)).toEqual([1, 1]);
  });

  it('returns null when the terminal is too short to leave any scrollable row', () => {
    expect(computeRegion(3, 3)).toBeNull();
    expect(computeRegion(2, 5)).toBeNull();
  });

  it('treats a negative reservation as zero', () => {
    expect(computeRegion(24, -5)).toBeNull();
  });
});

describe('pinnedSurfacesEnabled', () => {
  it('is on in an ordinary terminal', () => {
    expect(pinnedSurfacesEnabled({ TERM: 'xterm-256color' })).toBe(true);
  });

  // tmux and screen keep history only for a full-screen region.
  it('is off inside tmux and GNU screen', () => {
    expect(pinnedSurfacesEnabled({ TMUX: '/tmp/tmux-1000/default,1,0', TERM: 'tmux-256color' })).toBe(false);
    expect(pinnedSurfacesEnabled({ STY: '1234.pts-0.host', TERM: 'screen' })).toBe(false);
    expect(pinnedSurfacesEnabled({ TERM: 'screen-256color' })).toBe(false);
  });

  it('honours TEALSTREET_PINNED_SURFACES in either direction', () => {
    expect(pinnedSurfacesEnabled({ TERM: 'xterm', TEALSTREET_PINNED_SURFACES: 'off' })).toBe(false);
    expect(pinnedSurfacesEnabled({ TMUX: 'x', TEALSTREET_PINNED_SURFACES: 'on' })).toBe(true);
  });
});

describe('applied region', () => {
  const tty = Object.getOwnPropertyDescriptor(process.stdout, 'isTTY');
  const rowsDesc = Object.getOwnPropertyDescriptor(process.stdout, 'rows');
  let written = '';

  beforeEach(() => {
    __resetScrollRegionForTest();
    written = '';
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'rows', { configurable: true, value: 24 });
    vi.spyOn(process.stdout, 'write').mockImplementation((chunk: string | Uint8Array) => {
      written += String(chunk);
      return true;
    });
    vi.stubEnv('TMUX', '');
    vi.stubEnv('STY', '');
    vi.stubEnv('TERM', 'xterm-256color');
    vi.stubEnv('TEALSTREET_PINNED_SURFACES', '');
  });

  afterEach(() => {
    __resetScrollRegionForTest();
    vi.restoreAllMocks();
    vi.unstubAllEnvs();
    if (tty) Object.defineProperty(process.stdout, 'isTTY', tty);
    else Reflect.deleteProperty(process.stdout, 'isTTY');
    if (rowsDesc) Object.defineProperty(process.stdout, 'rows', rowsDesc);
    else Reflect.deleteProperty(process.stdout, 'rows');
  });

  const regions = () => [...written.matchAll(/\x1b\[(\d+);(\d+)r/g)].map((m) => [Number(m[1]), Number(m[2])]);

  it('stacks the alert bar above the footer and never moves the region top off row 1', () => {
    reserveAlert(1);
    expect(alertRow()).toBe(24);
    reserveBottom(2);
    expect(alertRow()).toBe(22);
    expect(regions()).toEqual([
      [1, 23],
      [1, 21],
    ]);
  });

  // A REPL launched from a full screen starts on the last row, below the region
  // about to be set. Without room made first, the cursor is restored there and
  // line feeds overwrite that row instead of scrolling into scrollback.
  it('moves the cursor up into the region before setting or shrinking it', () => {
    reserveAlert(1);
    reserveBottom(2);
    expect(written).toBe('\x1bD\x1b[1A' + '\x1b7\x1b[1;23r\x1b8' + '\x1bD\x1bD\x1b[2A' + '\x1b7\x1b[1;21r\x1b8');
  });

  it('makes no room when a reservation is released', () => {
    reserveAlert(1);
    reserveBottom(2);
    written = '';
    reserveBottom(0);
    expect(written).toBe('\x1b7\x1b[1;23r\x1b8');
  });

  // DECSTBM homes the cursor even on a reset (TEAL-1241): every drop must put it back.
  it.each([
    ['a watch view opens', () => suspendRegion()],
    ['everything is reset', () => resetRegion()],
    ['the process exits', () => (process.listeners('exit').at(-1) as () => void)()],
  ])('erases the pinned rows and keeps the cursor when %s', (_when, drop) => {
    reserveBottom(2);
    written = '';
    drop();
    expect(written).toBe('\x1b7\x1b[r\x1b[23;1H\x1b[J\x1b8');
  });

  it('keeps the cursor when the last reservation is released', () => {
    reserveBottom(2);
    written = '';
    reserveBottom(0);
    expect(written).toBe('\x1b7\x1b[r\x1b8');
  });

  it('applies no region at all inside tmux', () => {
    vi.stubEnv('TMUX', '/tmp/tmux-1000/default,1,0');
    reserveAlert(1);
    reserveBottom(2);
    expect(regions()).toEqual([]);
    expect(alertRow()).toBeNull();
  });
});
