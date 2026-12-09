import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// TEAL-53: output must stay in the terminal's scrollback. Only two modules may
// emit the escapes that take it away, and neither may do so on redirected output.
const SRC = join(__dirname);
const ALT_SCREEN = /\\x1b\[\?(1049|1047|47)h|\x1b\[\?(1049|1047|47)h/;
// A DECSTBM with margins, written either literally or as a template.
const SCROLL_REGION = /\[\$\{[^}]+\};\$\{[^}]+\}r|\\x1b\[\d+;\d+r/;

const sources = (dir: string): string[] =>
  readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return sources(path);
    return /\.ts$/.test(name) && !/\.test\.ts$/.test(name) ? [path] : [];
  });

describe('scrollback guard', () => {
  it('switches to the alternate screen only in watch-mode.ts', () => {
    const offenders = sources(SRC).filter((f) => ALT_SCREEN.test(readFileSync(f, 'utf8')));
    expect(offenders.map((f) => relative(SRC, f))).toEqual(['utils/watch-mode.ts']);
  });

  it('sets a scroll region only in scroll-region.ts', () => {
    const offenders = sources(SRC).filter((f) => SCROLL_REGION.test(readFileSync(f, 'utf8')));
    expect(offenders.map((f) => relative(SRC, f))).toEqual(['scroll-region.ts']);
  });
});

describe('non-interactive output', () => {
  const tty = Object.getOwnPropertyDescriptor(process.stdout, 'isTTY');
  let written = '';

  beforeEach(() => {
    vi.resetModules();
    written = '';
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: undefined });
    vi.spyOn(process.stdout, 'write').mockImplementation((chunk: string | Uint8Array) => {
      written += String(chunk);
      return true;
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    if (tty) Object.defineProperty(process.stdout, 'isTTY', tty);
    else Reflect.deleteProperty(process.stdout, 'isTTY');
  });

  it('emits no alternate-screen or scroll-region escape when stdout is not a terminal', async () => {
    const status = await import('./status-line');
    const footer = await import('./footer');
    const { WatchMode } = await import('./utils/watch-mode');
    status.enableStatusLine();
    status.setStatus('venue refused the order', 'error');
    footer.enableFooter();
    const watch = new WatchMode({ mode: 'cli' });
    watch.enter();
    watch.render('line\n'.repeat(200));
    watch.exit();
    footer.disableFooter();
    status.disableStatusLine();
    expect(written).not.toContain('\x1b[?1049h');
    expect(written).not.toMatch(/\x1b\[\d*;?\d*r/);
    expect(written).not.toMatch(/\x1b\[[023]?J/);
    expect(written).toBe('line\n'.repeat(200));
  });
});
