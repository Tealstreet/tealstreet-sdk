import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// TEAL-53: output must stay in the terminal's scrollback. Only a few modules may
// emit the escapes that take it away, and none may do so on redirected output.
const SRC = join(__dirname);
const CLI_CORE = join(__dirname, '../../../packages/cli-core/src');
const ALT_SCREEN = /\\(x1b|u001b|033)\[\?(1049|1047|47)h|\x1b\[\?(1049|1047|47)h/i;
// A DECSTBM with margins, written either literally or as a template.
const SCROLL_REGION = /\[\$\{[^}]+\};\$\{[^}]+\}r|\\(x1b|u001b|033)\[\d+;\d+r/i;
// Erase the whole screen or the scrollback, or reset the terminal.
const SCREEN_CLEAR = /\\(x1b|u001b|033)(\[[23]J|c)|console\.clear\(/i;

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

  it('switches screens and sets regions nowhere in the shared commands', () => {
    const offenders = sources(CLI_CORE).filter((f) => {
      const text = readFileSync(f, 'utf8');
      return ALT_SCREEN.test(text) || SCROLL_REGION.test(text);
    });
    expect(offenders).toEqual([]);
  });

  // The `clear` command clears on request. The watch formatters' clears are
  // removed by WatchMode.render, the only place their output is printed.
  it('clears the screen only in the clear command and watch views', () => {
    const offenders = [...sources(SRC), ...sources(CLI_CORE)].filter((f) => SCREEN_CLEAR.test(readFileSync(f, 'utf8')));
    expect(offenders.map((f) => relative(join(SRC, '../../..'), f)).sort()).toEqual([
      'apps/cli/src/utils/watch-mode.ts',
      'packages/cli-core/src/commands/trading/ChaseCommand.ts',
      'packages/cli-core/src/commands/trading/colors.ts',
      'packages/cli-core/src/commands/utility/ClearCommand.ts',
    ]);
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

// TEAL-53: what an interactive Linux terminal receives while the REPL prints
// ordinary output with both pinned surfaces up. Every escape must be one that
// leaves scrolled-off lines in the terminal's scrollback.
describe('interactive output', () => {
  const saved = ['isTTY', 'rows', 'columns'].map(
    (key) => [key, Object.getOwnPropertyDescriptor(process.stdout, key)] as const,
  );
  let written = '';

  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers();
    written = '';
    Object.defineProperty(process.stdout, 'isTTY', { configurable: true, value: true });
    Object.defineProperty(process.stdout, 'rows', { configurable: true, value: 12 });
    Object.defineProperty(process.stdout, 'columns', { configurable: true, value: 80 });
    vi.spyOn(process.stdout, 'write').mockImplementation((chunk: string | Uint8Array, ...rest: unknown[]) => {
      written += String(chunk);
      const done = rest.find((arg) => typeof arg === 'function') as (() => void) | undefined;
      done?.();
      return true;
    });
    vi.stubEnv('TMUX', '');
    vi.stubEnv('STY', '');
    vi.stubEnv('TERM', 'xterm-256color');
    vi.stubEnv('TEALSTREET_PINNED_SURFACES', '');
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
    for (const [key, desc] of saved) {
      if (desc) Object.defineProperty(process.stdout, key, desc);
      else Reflect.deleteProperty(process.stdout, key);
    }
  });

  // Colour, cursor save/restore, IND, cursor up/column/position, erase in line,
  // erase below the cursor, and a scroll region whose top is row 1 (or a reset).
  const ALLOWED = [
    /^\x1b\[[0-9;]*m$/,
    /^\x1b[78D]$/,
    /^\x1b\[\d*[AG]$/,
    /^\x1b\[\d+;\d+H$/,
    /^\x1b\[[0-2]?K$/,
    /^\x1b\[0?J$/,
    /^\x1b\[1;\d+r$/,
    /^\x1b\[r$/,
  ];
  // Any CSI (private markers and intermediates included), OSC, or other escape.
  const ESCAPE = /\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[ -/]*[0-~])/g;
  const escapes = (s: string) => [...s.matchAll(ESCAPE)].map((m) => m[0]);

  it('keeps every printed line and emits only scrollback-safe escapes', async () => {
    const readline = await import('readline');
    const { PassThrough } = await import('stream');
    const logger = await import('./logger');
    const status = await import('./status-line');
    const footer = await import('./footer');

    status.enableStatusLine();
    footer.enableFooter();
    const rl = readline.createInterface({
      input: new PassThrough(),
      output: process.stdout,
      terminal: true,
      prompt: '[BTCUSDT]> ',
    });
    logger.setPromptController({ getReadline: () => rl, isMonitorMode: () => false });
    rl.prompt();
    status.setStatus('venue refused the order', 'error');

    const lines = Array.from({ length: 200 }, (_, i) => `output line ${i + 1}`);
    for (const line of lines) {
      logger.writeAbovePrompt(() => process.stdout.write(`${line}\n`));
      footer.redrawFooter();
      status.redrawStatusLine();
    }
    vi.advanceTimersByTime(5_000);

    rl.close();
    logger.setPromptController(null);
    footer.disableFooter();
    status.disableStatusLine();

    const used = escapes(written);
    expect(used.filter((seq) => !ALLOWED.some((re) => re.test(seq)))).toEqual([]);
    expect(used).toContain('\x1b[1;9r');
    expect(used).toContain('\x1b[r');
    const plain = written.replace(ESCAPE, '');
    const printed = lines.map((line) => plain.indexOf(`${line}\n`));
    expect(printed.every((at) => at >= 0)).toBe(true);
    expect(printed).toEqual([...printed].sort((a, b) => a - b));
  });

  // The alternate screen is discarded on exit, so a line printed while a watch
  // shows it must become a watch message: shown in the view, then printed to scrollback.
  it('keeps output printed during a watch view as a watch message', async () => {
    const readline = await import('readline');
    const { PassThrough } = await import('stream');
    const printed: string[] = [];
    vi.spyOn(console, 'log').mockImplementation((...args: unknown[]) => void printed.push(args.join(' ')));
    const logger = await import('./logger');
    const { WatchMode } = await import('./utils/watch-mode');
    vi.spyOn(process.stdin, 'resume').mockReturnValue(process.stdin);
    const watch = new WatchMode({ mode: 'repl' });
    watch.enter();
    const kept: Array<[string, string]> = [];
    const rl = readline.createInterface({ input: new PassThrough(), output: process.stdout, terminal: true });
    logger.interceptConsole();
    logger.setPromptController({
      getReadline: () => rl,
      isMonitorMode: () => true,
      keepWatchMessage: (type, text) => void kept.push([type, text]),
    });
    written = '';

    logger.printOutput('Order placed: buy 0.01 BTCUSDT');
    console.warn('Order may still be open on the venue');
    console.error('venue refused the order');
    const duringWatch = written + printed.join('\n');

    watch.exit();
    logger.printOutput('Order cancelled after the watch');

    logger.setPromptController(null);
    logger.restoreConsole();
    rl.close();
    expect(duringWatch).not.toContain('Order');
    expect(printed).toEqual(['Order cancelled after the watch']);
    expect(kept).toEqual([
      ['info', 'Order placed: buy 0.01 BTCUSDT'],
      ['warning', 'Order may still be open on the venue'],
      ['error', 'venue refused the order'],
    ]);
  });

  // In monitor mode with no alternate screen (redirected output, or before the
  // view opens) a kept line would only repeat in every frame or be lost on exit.
  it('prints directly while no watch shows the alternate screen', async () => {
    const readline = await import('readline');
    const { PassThrough } = await import('stream');
    const printed: string[] = [];
    vi.spyOn(console, 'log').mockImplementation((...args: unknown[]) => void printed.push(args.join(' ')));
    const logger = await import('./logger');
    const kept: string[] = [];
    const rl = readline.createInterface({ input: new PassThrough(), output: process.stdout, terminal: true });
    logger.setPromptController({
      getReadline: () => rl,
      isMonitorMode: () => true,
      keepWatchMessage: (_type, text) => void kept.push(text),
    });

    logger.printOutput('Order placed: buy 0.01 BTCUSDT');

    logger.setPromptController(null);
    rl.close();
    expect(kept).toEqual([]);
    expect(printed).toEqual(['Order placed: buy 0.01 BTCUSDT']);
  });
});
