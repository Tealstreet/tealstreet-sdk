/**
 * WatchMode - Centralized terminal state management for suspending commands
 *
 * Handles:
 * - Exit key detection (Escape/Ctrl+X for REPL, also Ctrl+C for CLI args)
 * - Exit key messages
 * - Raw mode stdin management
 * - Alternate screen buffer
 * - Scrolling a frame taller than the terminal (the alt screen has no scrollback)
 * - Cleanup and readline restoration
 */
import wrapAnsi from 'wrap-ansi';

import { terminalText } from '../console-glyphs';
import { resumeFooter, suspendFooter } from '../footer';
import { suspendStatusLine, resumeStatusLine } from '../status-line';

// Key codes
const KEY_ESCAPE = 27;
const KEY_CTRL_X = 24;
const KEY_CTRL_C = 3;

// Alternate screen buffer escape codes
export const ENTER_ALT_SCREEN = '\x1b[?1049h';
export const EXIT_ALT_SCREEN = '\x1b[?1049l';
export const CURSOR_HOME = '\x1b[H';
export const CLEAR_SCREEN = '\x1b[2J';
const CLEAR_BELOW = '\x1b[J';

/**
 * Terminals that may ignore the alternate-screen switch (pure, for tests): the Linux console
 * before it gained one, GNU screen without `altscreen on`, tmux with `alternate-screen off`.
 */
export function mayLackAltScreen(env: NodeJS.ProcessEnv = process.env): boolean {
  return Boolean(env.TMUX || env.STY) || /^(linux|screen|tmux)/.test(env.TERM ?? '');
}

/**
 * Bytes that open a view. Where the switch may be ignored, the screen is first scrolled up by its
 * own height, so a view drawn on the main screen erases nothing (TEAL-1241). On a real alternate
 * screen those line feeds only move blank rows.
 */
export const openViewBytes = (rows: number, env?: NodeJS.ProcessEnv): string =>
  ENTER_ALT_SCREEN + (mayLackAltScreen(env) ? `\x1b[${rows};1H${'\n'.repeat(rows)}` : '');

/** Bytes that close a view, wiping it first where it may have been drawn on the main screen. */
export const closeViewBytes = (env?: NodeJS.ProcessEnv): string =>
  (mayLackAltScreen(env) ? CURSOR_HOME + CLEAR_BELOW : '') + EXIT_ALT_SCREEN;

// Keys that scroll a frame taller than the terminal (TEAL-53). Most Linux
// terminals also send Up/Down for the mouse wheel inside the alternate screen.
const SCROLL_KEYS: Record<string, 'up' | 'down' | 'pageUp' | 'pageDown' | 'home' | 'end'> = {
  '\x1b[A': 'up',
  '\x1bOA': 'up',
  '\x1b[B': 'down',
  '\x1bOB': 'down',
  '\x1b[5~': 'pageUp',
  '\x1b[6~': 'pageDown',
  '\x1b[H': 'home',
  '\x1bOH': 'home',
  '\x1b[1~': 'home',
  '\x1b[F': 'end',
  '\x1bOF': 'end',
  '\x1b[4~': 'end',
};

// Watches currently showing the alternate screen. Output printed meanwhile
// must become a watch message, or the alternate screen discards it (TEAL-53).
let altScreenWatches = 0;
export const altScreenWatchShowing = (): boolean => altScreenWatches > 0;

// One key per token: a CSI/SS3 escape sequence or a single byte. A mouse-wheel
// notch, or auto-repeat while a frame renders, arrives as several keys in one chunk.
const KEY_TOKEN_RE = /\x1b\[[0-9;]*[A-Za-z~]|\x1bO[A-Za-z]|[\s\S]/g;

// Shared formatters still prepend clear/home codes; the watch surface owns
// these controls so they never disrupt row counting or escape into a pipe.
const withoutScreenControls = (content: string): string => content.replace(/\x1b\[(?:[0123]?J|(?:1;1)?H)/g, '');

/**
 * The visible part of `content` for a `rows` x `cols` screen, scrolled to
 * `offset` wrapped rows (pure, exported for tests). When everything fits it is returned
 * unchanged with offset 0. Otherwise one row is kept for a dimmed hint naming
 * the visible line range and the scroll keys, and `offset` is clamped so the
 * last line can be reached but never scrolled past.
 */
export function viewportFrame(
  content: string,
  rows: number,
  cols: number,
  offset: number,
): { frame: string; offset: number; overflow: boolean } {
  const width = Math.max(1, cols);
  const height = Math.max(1, rows);
  const text = withoutScreenControls(content).replace(/\n+$/, '');
  // Slice physical rows so even one oversized line can be paged; wrapping also
  // carries ANSI styles across slices and counts wide/combining characters.
  const wrap = (value: string) => wrapAnsi(value, width, { hard: true, wordWrap: false, trim: false });
  const lines = wrap(text).split('\n');
  if (lines.length <= height) return { frame: text, offset: 0, overflow: false };
  const body = height > 1 ? height - 1 : 1;
  const start = Math.min(Math.max(0, offset), lines.length - body);
  const end = start + body;
  const visible = lines.slice(start, end);
  if (height > 1) {
    const hint = `-- lines ${start + 1}-${end} of ${lines.length}  Up/Down PgUp/PgDn Home/End --`;
    visible.push(`\x1b[2m${wrap(hint).split('\n')[0]}\x1b[0m`);
  }
  return { frame: visible.join('\n'), offset: start, overflow: true };
}

/**
 * Execution mode determines which exit keys are active
 */
export type ExecutionMode = 'repl' | 'cli';

export interface WatchModeConfig {
  /**
   * Execution mode:
   * - 'repl': Exit with Escape or Ctrl+X (Ctrl+C stays with readline)
   * - 'cli': Exit with Ctrl+C, Escape, or Ctrl+X
   */
  mode: ExecutionMode;

  /** Use alternate screen buffer (prevents scrollback pollution). Default: true */
  useAltScreen?: boolean;

  /** Called after terminal state is restored (typically recreateReadline) */
  onCleanup?: () => void;

  /** Called before cleanup starts (for custom cleanup like clearing intervals) */
  onBeforeCleanup?: () => void;

  /** Messages kept during the watch, printed to the main screen if the process exits mid-watch */
  exitTranscript?: () => string;
}

/**
 * WatchMode class - manages terminal state for suspending commands
 *
 * @example
 * ```typescript
 * const watch = new WatchMode({
 *   mode: 'repl',
 *   onCleanup: () => recreateReadline(),
 * });
 *
 * // Pause readline before entering
 * rl.pause();
 * watch.enter();
 *
 * // Set up render loop
 * const interval = setInterval(() => watch.render(getOutput()), 1000);
 *
 * // Store cleanup for interval
 * watch.onBeforeCleanup = () => clearInterval(interval);
 *
 * // User presses Escape/Ctrl+X -> automatic cleanup
 * // Or call watch.exit() programmatically
 * ```
 */
export class WatchMode {
  private config: Required<Omit<WatchModeConfig, 'onBeforeCleanup' | 'exitTranscript'>> &
    Pick<WatchModeConfig, 'onBeforeCleanup' | 'exitTranscript'>;
  private _isActive = false;
  private onRawKey: ((data: Buffer) => void) | null = null;
  private exitResolvers: Array<() => void> = [];
  private scrollOffset = 0;
  private lastContent: string | null = null;
  // An exit mid-watch (an uncaught error ends in process.exit) must not leave
  // the shell on the alternate screen, which has no scrollback, or drop the
  // messages kept during the watch, the error among them (TEAL-53).
  private readonly restoreMainScreen = (): void => {
    if (process.stdin.isTTY) process.stdin.setRawMode(false);
    process.stdout.write(closeViewBytes() + terminalText(this.config.exitTranscript?.() ?? ''));
  };
  // A signal's default action skips 'exit'; exiting on it runs the restore above.
  private readonly exitOnSigterm = (): void => process.exit(143);
  private readonly exitOnSigint = (): void => process.exit(130);

  constructor(config: WatchModeConfig) {
    this.config = {
      useAltScreen: true,
      onCleanup: () => {},
      ...config,
    };
    // Redirected output keeps plain, scrollable text: never switch a pipe or a
    // file to the alternate screen.
    if (!process.stdout.isTTY) this.config.useAltScreen = false;
  }

  /**
   * Check if a key code is an exit key for the current mode
   */
  private isExitKey(keyCode: number): boolean {
    if (this.config.mode === 'repl') {
      // REPL mode: Escape or Ctrl+X
      return keyCode === KEY_ESCAPE || keyCode === KEY_CTRL_X;
    } else {
      // CLI mode: Ctrl+C, Escape, or Ctrl+X
      return keyCode === KEY_CTRL_C || keyCode === KEY_ESCAPE || keyCode === KEY_CTRL_X;
    }
  }

  /**
   * Get the exit message for the current mode
   */
  get exitMessage(): string {
    if (this.config.mode === 'repl') {
      return 'Press Escape or Ctrl+X to exit';
    } else {
      return 'Press Ctrl+C or Escape to exit';
    }
  }

  /**
   * Get a dimmed exit message (for embedding in output)
   */
  get exitMessageDim(): string {
    return `\x1b[2m${this.exitMessage}\x1b[0m`;
  }

  /**
   * Check if watch mode is currently active
   */
  get isActive(): boolean {
    return this._isActive;
  }

  /**
   * Set the before-cleanup callback (useful for clearing intervals)
   */
  set onBeforeCleanup(fn: () => void) {
    this.config.onBeforeCleanup = fn;
  }

  /**
   * Enter watch mode - sets up raw stdin and optional alt screen, then draws `firstFrame`.
   * If that throws, the view closes before the error reaches the caller, so it prints above
   * the prompt instead of on a screen that is about to be discarded.
   */
  enter(firstFrame?: () => void): void {
    if (this._isActive) {
      throw new Error('WatchMode already active');
    }

    this._isActive = true;

    // Enter alternate screen buffer
    if (this.config.useAltScreen) {
      // Reset the top status-line + bottom footer scroll regions before the alt
      // buffer takes over; resumed on exit below.
      suspendStatusLine();
      suspendFooter();
      process.stdout.write(openViewBytes(process.stdout.rows || 24));
      altScreenWatches += 1;
      process.on('exit', this.restoreMainScreen);
      process.on('SIGTERM', this.exitOnSigterm);
      process.on('SIGINT', this.exitOnSigint);
    }

    this.scrollOffset = 0;
    this.lastContent = null;

    // Set up raw key handler. Arrow and paging keys arrive as escape sequences
    // starting with the ESC byte, so only a chunk that is exactly ESC counts as
    // Escape. Every scroll key in a batched chunk is applied.
    this.onRawKey = (data: Buffer) => {
      const chunk = data.toString('latin1');
      if (chunk === '\x1b') {
        if (this.isExitKey(KEY_ESCAPE)) this.exit();
        return;
      }
      const scrolls: Array<(typeof SCROLL_KEYS)[string]> = [];
      for (const token of chunk.match(KEY_TOKEN_RE) ?? []) {
        const scroll = SCROLL_KEYS[token];
        if (scroll) scrolls.push(scroll);
        else if (token.length === 1 && token !== '\x1b' && this.isExitKey(token.charCodeAt(0))) {
          this.exit();
          return;
        }
      }
      if (scrolls.length > 0) this.scroll(scrolls);
    };

    // Enter raw mode and start listening
    if (process.stdin.isTTY) {
      process.stdin.setRawMode(true);
    }
    process.stdin.resume();
    process.stdin.on('data', this.onRawKey);

    try {
      firstFrame?.();
    } catch (error) {
      this.exit();
      throw error;
    }
  }

  /**
   * Exit watch mode and restore terminal state
   */
  exit(): void {
    if (!this._isActive) return;
    this._isActive = false;

    // Call before-cleanup (e.g., clear intervals)
    if (this.config.onBeforeCleanup) {
      this.config.onBeforeCleanup();
    }

    // Remove raw key handler
    if (this.onRawKey) {
      process.stdin.removeListener('data', this.onRawKey);
      this.onRawKey = null;
    }

    // Exit raw mode and resume stdin (ensure it's flowing for readline)
    if (process.stdin.isTTY) {
      process.stdin.setRawMode(false);
    }
    process.stdin.resume();

    // Exit alternate screen buffer
    if (this.config.useAltScreen) {
      process.off('exit', this.restoreMainScreen);
      process.off('SIGTERM', this.exitOnSigterm);
      process.off('SIGINT', this.exitOnSigint);
      altScreenWatches -= 1;
      process.stdout.write(closeViewBytes());
      // Re-pin the alert bar + footer after returning to the main buffer.
      resumeStatusLine();
      resumeFooter();
    }

    // Resolve any waiting promises
    for (const resolve of this.exitResolvers) {
      resolve();
    }
    this.exitResolvers = [];

    // Call cleanup callback (typically recreateReadline)
    this.config.onCleanup();
  }

  /**
   * Returns a promise that resolves when watch mode exits
   */
  untilExit(): Promise<void> {
    if (!this._isActive) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      this.exitResolvers.push(resolve);
    });
  }

  /**
   * Render content to the screen (handles alt screen cursor positioning). On the
   * alt screen a frame taller than the terminal shows a scrollable window onto
   * it; the scroll position is kept across the view's periodic re-renders.
   */
  render(content: string): void {
    if (!this._isActive) return;
    const text = withoutScreenControls(content);
    if (this.config.useAltScreen) {
      this.lastContent = text;
      const { frame, offset } = viewportFrame(
        text,
        process.stdout.rows || 24,
        process.stdout.columns || 80,
        this.scrollOffset,
      );
      this.scrollOffset = offset;
      process.stdout.write(CURSOR_HOME + CLEAR_SCREEN + terminalText(frame));
    } else {
      process.stdout.write(terminalText(text));
    }
  }

  /** Apply scroll keys in order to the last rendered frame, then redraw it once. */
  private scroll(directions: Array<'up' | 'down' | 'pageUp' | 'pageDown' | 'home' | 'end'>): void {
    if (!this._isActive || this.lastContent === null || !this.config.useAltScreen) return;
    const page = Math.max(1, (process.stdout.rows || 24) - 2);
    for (const direction of directions) {
      if (direction === 'home') this.scrollOffset = 0;
      else if (direction === 'end') this.scrollOffset = Number.MAX_SAFE_INTEGER;
      else this.scrollOffset += { up: -1, down: 1, pageUp: -page, pageDown: page }[direction];
      // Clamp as we go so Up after End moves from the last line, not from MAX_SAFE_INTEGER.
      this.scrollOffset = viewportFrame(
        this.lastContent,
        process.stdout.rows || 24,
        process.stdout.columns || 80,
        this.scrollOffset,
      ).offset;
    }
    this.render(this.lastContent);
  }

  /** Current scroll offset in wrapped rows (for tests). */
  get offset(): number {
    return this.scrollOffset;
  }

  /**
   * Write raw content without clearing (for incremental updates)
   */
  write(content: string): void {
    if (!this._isActive) return;
    process.stdout.write(terminalText(content));
  }
}

/**
 * Helper to create exit key checker function for the given mode
 */
export function createExitKeyChecker(mode: ExecutionMode): (keyCode: number) => boolean {
  if (mode === 'repl') {
    return (keyCode: number) => keyCode === KEY_ESCAPE || keyCode === KEY_CTRL_X;
  } else {
    return (keyCode: number) => keyCode === KEY_CTRL_C || keyCode === KEY_ESCAPE || keyCode === KEY_CTRL_X;
  }
}

/**
 * Get exit message for the given mode
 */
export function getExitMessage(mode: ExecutionMode): string {
  if (mode === 'repl') {
    return 'Press Escape or Ctrl+X to exit';
  } else {
    return 'Press Ctrl+C or Escape to exit';
  }
}
