/**
 * Reserved alert bar ("toaster"). Pins one row directly above the footer via the
 * shared ANSI scroll region (DECSTBM, `scroll-region.ts`); the REPL output and
 * readline prompt scroll in rows 1..N above it. Mirrors the latest *notable* log
 * event (warn/error/critical) on the bar with category styling, auto-dimming
 * after a few seconds.
 *
 * It sat at rows 1-2 until TEAL-53. A region whose top margin is not row 1
 * discards every scrolled-off line instead of saving it to scrollback, so on
 * Linux terminals the REPL had no scrollback at all. Keep it at the bottom.
 *
 * It is an ADDITIONAL glanceable surface — the full lines still print in
 * scrollback (Phase 2 writeAbovePrompt) and the file. Routine info/operational
 * lines are NOT shown here (they'd flicker the bar); only warn/error/critical.
 *
 * Design constraints learned in review:
 *  - Establish the region EARLY (before the startup banner) so banner/connect
 *    output flows into the region instead of fighting an after-the-fact cursor
 *    move. DECSTBM moves the cursor to the region's home on set, which is
 *    harmless when done before any prompt exists.
 *  - Cleanup is bulletproof via `process.on('exit')` — a leaked scroll region
 *    would leave the user's *shell* unable to use row 1.
 *  - Hard TTY guard: every public fn no-ops when stdout isn't a TTY (CI, pipes).
 *  - Watch modes (alt-screen) call suspend/resume so the region is reset before
 *    the alt buffer takes over and re-established on return.
 */
import chalk from 'chalk';
import { captureStorageSession, isStorageSessionCurrent, onStorageOwnerChange } from './storage-context';

import type { LogCategory } from './log-classify';
import { addResizeListener, alertRow, reserveAlert, resumeRegion, suspendRegion } from './scroll-region';
import { G, terminalText } from './console-glyphs';

const ESC = '\x1b';
const SAVE_CURSOR = `${ESC}7`;
const RESTORE_CURSOR = `${ESC}8`;
const CLEAR_ROW = `${ESC}[2K`;
const moveTo = (row: number, col: number): string => `${ESC}[${row};${col}H`;

/** Categories worth pinning to the status line. */
const NOTABLE: ReadonlySet<LogCategory> = new Set<LogCategory>(['warn', 'error', 'critical']);

const DIM_AFTER_MS = 5000;

// One row: the bar, directly above the footer (or the last row without one).
// Blank until the first notable event.
const ALERT_ROWS = 1;

let enabled = false;
let suspended = false;
let current: { text: string; category: LogCategory } | null = null;
let dimTimer: ReturnType<typeof setTimeout> | null = null;
let removeResizeListener: (() => void) | null = null;

const isTty = (): boolean => Boolean(process.stdout.isTTY);
const cols = (): number => process.stdout.columns || 80;

/**
 * Build the styled row-1 string for a notable event. Pure (given a width) so it
 * can be unit-tested. Collapses whitespace, truncates to the terminal width
 * with an ellipsis, pads to the FULL width, and reverse-videos it (tinted by
 * category) so it reads as a pinned bar — not a normal output line. Dims once
 * stale.
 */
/**
 * Per-category bar palette. Explicit bg/fg hex (not the SGR `dim` attribute,
 * which only dims the foreground) so the whole bar — background included —
 * mutes when stale. `active` is bright; `stale` is the same hue, darkened.
 */
const BAR_STYLES: Record<
  'warn' | 'error' | 'critical',
  { activeBg: string; staleBg: string; activeFg: string; staleFg: string; bold?: boolean }
> = {
  warn: { activeBg: '#c9a227', staleBg: '#4a3d10', activeFg: '#1a1a1a', staleFg: '#b8a96a' },
  error: { activeBg: '#c0392b', staleBg: '#3d1a16', activeFg: '#ffffff', staleFg: '#c89a92' },
  critical: { activeBg: '#e01b1b', staleBg: '#4a0d0d', activeFg: '#ffffff', staleFg: '#c98a8a', bold: true },
};

export function formatStatusContent(text: string, category: LogCategory, width: number, dim: boolean): string {
  const icon = category === 'warn' ? G.warn : category === 'critical' ? G.critical : G.error;
  const prefix = `${icon} `;
  const clean = text.replace(/\s+/g, ' ').trim();
  const max = Math.max(0, width - prefix.length);
  const body = terminalText(clean.length > max ? `${clean.slice(0, Math.max(0, max - 1))}…` : clean);
  // Clamp to EXACTLY the terminal width, then pad to it: the bar must never be
  // longer than one row, or it would wrap into the gap/scroll-region rows and
  // corrupt the layout (e.g. when width < the icon prefix). slice() handles the
  // tiny-width edge; padEnd() fills the rest so the background spans the row.
  const safeWidth = Math.max(0, width);
  const line = (prefix + body).slice(0, safeWidth).padEnd(safeWidth);
  const style = BAR_STYLES[category === 'warn' || category === 'critical' ? category : 'error'];
  const bg = dim ? style.staleBg : style.activeBg;
  const fg = dim ? style.staleFg : style.activeFg;
  let paint = chalk.bgHex(bg).hex(fg);
  if (style.bold) paint = paint.bold;
  return paint(line);
}

/** Reserve the bar row via the scroll-region coordinator and blank it. */
function establishRegion(): void {
  reserveAlert(ALERT_ROWS);
  blankBarRow();
}

/**
 * Blank the pinned bar row without moving the prompt. Draws nothing when the
 * coordinator has no reservation in effect (too short, suspended, or pinned
 * surfaces off inside tmux/screen): that row then belongs to the output.
 */
function blankBarRow(row: number | null = alertRow()): void {
  if (row === null) return;
  process.stdout.write(SAVE_CURSOR + moveTo(row, 1) + CLEAR_ROW + RESTORE_CURSOR);
}

function drawStatus(dim: boolean): void {
  const row = alertRow();
  if (!enabled || suspended || !current || row === null) return;
  const styled = formatStatusContent(current.text, current.category, cols(), dim);
  // Single write, cursor preserved.
  process.stdout.write(SAVE_CURSOR + moveTo(row, 1) + CLEAR_ROW + styled + RESTORE_CURSOR);
}

/** Release the bar row (coordinator preserves any footer reservation) and clear it. */
function teardownRegion(): void {
  const row = alertRow();
  reserveAlert(0);
  blankBarRow(row);
}

/**
 * Pin the bar row and start mirroring notable events. Call EARLY in startRepl (before
 * the banner) so startup output flows into the region. Idempotent; no-op on
 * non-TTY.
 */
export function enableStatusLine(): void {
  if (enabled || !isTty()) return;
  const ownerSession = captureStorageSession();
  enabled = true;
  establishRegion();

  // The scroll-region coordinator owns the resize + exit region handling
  // (including the too-short reset). We redraw the bar after a resize or a
  // footer reservation change, both of which can move its row.
  removeResizeListener = addResizeListener(() => {
    if (!enabled || suspended || !ownerSession.isCurrent()) return;
    if (current) drawStatus(false);
    else blankBarRow();
  });
}

/** Restore the full-screen region and stop. Idempotent. */
export function disableStatusLine(): void {
  if (!enabled) return;
  enabled = false;
  if (dimTimer) {
    clearTimeout(dimTimer);
    dimTimer = null;
  }
  if (removeResizeListener) {
    removeResizeListener();
    removeResizeListener = null;
  }
  teardownRegion();
}

/** Reset the region before an alt-screen takeover (watch modes). */
export function suspendStatusLine(): void {
  if (!enabled || suspended) return;
  suspended = true;
  if (dimTimer) {
    clearTimeout(dimTimer);
    dimTimer = null;
  }
  suspendRegion();
}

/** Re-pin the bar row and redraw the last status after returning from alt-screen. */
export function resumeStatusLine(): void {
  if (!enabled || !suspended) return;
  suspended = false;
  resumeRegion();
  // The alt screen wiped the bar row — re-blank and redraw.
  blankBarRow();
  if (current) drawStatus(false);
}

/**
 * Repaint the bar after readline's `_refreshLine`, whose `clearScreenDown` wipes
 * every row below the prompt — the footer and this bar alike. No-op when
 * disabled / suspended / non-TTY.
 */
export function redrawStatusLine(): void {
  if (!enabled || suspended || !isTty()) return;
  if (current) drawStatus(dimTimer === null);
}

/**
 * Mirror a notable event to the status line. Only warn/error/critical are
 * shown (info/operational would flicker the bar). No-op when disabled,
 * suspended, or non-TTY. Resets the auto-dim timer.
 */
export function setStatus(text: string, category: LogCategory): void {
  if (!isStorageSessionCurrent()) return;
  if (!enabled || !isTty() || !NOTABLE.has(category)) return;
  const ownerSession = captureStorageSession();
  current = { text, category };
  drawStatus(false);
  if (dimTimer) clearTimeout(dimTimer);
  dimTimer = setTimeout(() => {
    if (!ownerSession.isCurrent()) return;
    drawStatus(true);
    dimTimer = null;
  }, DIM_AFTER_MS);
}

onStorageOwnerChange(() => {
  const restart = enabled;
  disableStatusLine();
  current = null;
  if (restart) enableStatusLine();
});
