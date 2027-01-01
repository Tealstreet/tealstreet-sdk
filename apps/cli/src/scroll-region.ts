/**
 * Single owner of the terminal's DECSTBM scroll region (`ESC[top;bottomr`).
 *
 * A terminal has exactly ONE scroll region, so the alert bar (`status-line.ts`)
 * and the footer (`footer.ts`) cannot each set it independently — they'd
 * clobber each other. Both register how many BOTTOM rows they reserve here, and
 * this module computes the one combined region and applies it.
 *
 * **The region always starts at row 1, and both surfaces stack at the bottom
 * (TEAL-53).** xterm, VTE (gnome-terminal and most Linux terminals), Konsole and
 * xterm.js push a line that scrolls out of the region into scrollback ONLY when
 * the region's top margin is row 1. The alert bar used to pin rows 1-2, so every
 * REPL line was discarded instead of saved: users could not scroll back, and
 * output taller than the window lost its top. Never reserve rows at the top.
 *
 * tmux and GNU screen keep history only for a FULL-screen region, so inside them
 * no region is applied at all (`pinnedSurfacesEnabled`) and both surfaces stay
 * hidden; alerts still print in the scrollback. `TEALSTREET_PINNED_SURFACES=off`
 * forces that plain mode anywhere, `=on` forces the pinned surfaces back on.
 *
 * Layout (1-indexed rows), bottom up: footer rows, then alert rows above them,
 * then the scrollable region `[1, rows - footer - alert]`. When nothing is
 * reserved, or the terminal is too short to leave a scrollable row, the region
 * is reset to full-screen so a clipped region can never strand the prompt.
 *
 * Surfaces keep owning their own CONTENT (drawing into their reserved rows) and
 * register a listener here so they redraw after the region is re-applied — on
 * resize and whenever a reservation changes (which moves the alert row). This
 * module owns the single `resize` + `process 'exit'` handlers; the exit reset is
 * the bulletproof bit — a leaked region breaks the user's shell.
 */
const ESC = '\x1b';
const SAVE_CURSOR = `${ESC}7`;
const RESTORE_CURSOR = `${ESC}8`;
// DECSTBM homes the cursor, on a reset too. A bare reset before a watch view made the terminal
// save row 1 as the place to return to, and the prompt then overwrote the screen (TEAL-1241).
const RESET_REGION = `${SAVE_CURSOR}${ESC}[r${RESTORE_CURSOR}`;
const setRegionSeq = (top: number, bottom: number): string => `${ESC}[${top};${bottom}r`;

let footerReserved = 0;
let alertReserved = 0;
let applied = false;
let suspended = false;
let handlersAttached = false;
const resizeListeners = new Set<() => void>();

const isTty = (): boolean => Boolean(process.stdout.isTTY);
const rows = (): number => process.stdout.rows || 24;

/**
 * Whether pinned surfaces may reserve rows in this terminal (pure, for tests).
 * Off inside tmux/screen, whose history only receives lines scrolled out of a
 * full-screen region, so any reservation there would cost the user scrollback.
 */
export function pinnedSurfacesEnabled(env: NodeJS.ProcessEnv = process.env): boolean {
  const override = env.TEALSTREET_PINNED_SURFACES?.trim().toLowerCase();
  if (override === 'off' || override === '0' || override === 'false') return false;
  if (override === 'on' || override === '1' || override === 'true') return true;
  if (env.TMUX || env.STY) return false;
  const term = env.TERM ?? '';
  return !(term.startsWith('screen') || term.startsWith('tmux'));
}

/**
 * Pure region math (exported for unit tests). Returns the 1-indexed
 * `[1, bottom]` scroll region, or `null` when the region should be full-screen:
 * nothing reserved, or not enough room for at least one scrollable row. The top
 * is always row 1 so scrolled-off lines reach the terminal's scrollback.
 */
export function computeRegion(totalRows: number, reservedBottom: number): [number, number] | null {
  const b = Math.max(0, reservedBottom);
  if (b === 0) return null;
  const regionBottom = totalRows - b;
  if (regionBottom < 1) return null;
  return [1, regionBottom];
}

/**
 * 1-indexed row of the first alert row (the alert bar sits directly above the
 * footer), or `null` when no alert rows are reserved or the region is not
 * applied (too short, suspended, or pinned surfaces are off).
 */
export function alertRow(): number | null {
  if (alertReserved === 0 || !applied) return null;
  return rows() - footerReserved - alertReserved + 1;
}

/** Whether the bottom reservation is currently in effect, so surfaces may draw. */
export function regionActive(): boolean {
  return applied;
}

/** Bottom row of the region currently applied (the full screen when none is). */
let appliedBottom: number | null = null;

/**
 * Make room before a region is set or shrunk. DECSTBM is wrapped in cursor
 * save/restore, so a cursor already on a row the new region excludes (a REPL
 * launched from a full screen sits on the last row) would be restored BELOW the
 * region. Line feeds there never scroll, so every line overwrote that one row
 * and nothing reached scrollback. IND (`ESC D`) moves down, scrolling at the
 * current margin into scrollback, without resetting the column; the cursor then
 * steps back up by the same count and lands inside the new region.
 */
function makeRoom(newBottom: number): void {
  const currentBottom = appliedBottom ?? rows();
  const shrink = currentBottom - newBottom;
  if (shrink > 0) process.stdout.write(`${ESC}D`.repeat(shrink) + `${ESC}[${shrink}A`);
}

/** Drop the applied region and erase the pinned rows below it, leaving the cursor where it was. */
function releaseRegion(): void {
  if (!applied) return;
  const firstPinnedRow = (appliedBottom ?? rows()) + 1;
  process.stdout.write(`${SAVE_CURSOR}${ESC}[r${ESC}[${firstPinnedRow};1H${ESC}[J${RESTORE_CURSOR}`);
  applied = false;
  appliedBottom = null;
}

function applyRegion(): void {
  if (!isTty() || suspended || !pinnedSurfacesEnabled()) return;
  const region = computeRegion(rows(), footerReserved + alertReserved);
  if (!region) {
    if (applied) {
      process.stdout.write(RESET_REGION);
      applied = false;
      appliedBottom = null;
    }
    return;
  }
  makeRoom(region[1]);
  // Wrap in save/restore so applying the region (DECSTBM homes the cursor as a
  // side effect) doesn't yank a live prompt's cursor around on resize.
  process.stdout.write(SAVE_CURSOR + setRegionSeq(region[0], region[1]) + RESTORE_CURSOR);
  applied = true;
  appliedBottom = region[1];
}

function notifyListeners(): void {
  for (const cb of resizeListeners) {
    try {
      cb();
    } catch {
      // A surface's redraw must never break the resize handler for the others.
    }
  }
}

function onResize(): void {
  applyRegion();
  notifyListeners();
}

function onExit(): void {
  releaseRegion();
}

function ensureHandlers(): void {
  if (handlersAttached || !isTty()) return;
  handlersAttached = true;
  process.stdout.on('resize', onResize);
  process.on('exit', onExit);
}

/**
 * Reserve `n` footer rows at the very bottom and re-apply the region. Listeners
 * are notified because the alert row above the footer moves with it.
 */
export function reserveBottom(n: number): void {
  footerReserved = Math.max(0, n);
  ensureHandlers();
  applyRegion();
  notifyListeners();
}

/** Reserve `n` alert rows directly above the footer and re-apply the region. */
export function reserveAlert(n: number): void {
  alertReserved = Math.max(0, n);
  ensureHandlers();
  applyRegion();
  notifyListeners();
}

/**
 * Register a callback fired after the region is re-applied (on resize or a
 * reservation change), so a surface can redraw its content at the (possibly
 * new) row and width. Returns an unsubscribe function.
 */
export function addResizeListener(cb: () => void): () => void {
  resizeListeners.add(cb);
  return () => resizeListeners.delete(cb);
}

/**
 * Reset the region to full-screen WITHOUT clearing reservations, e.g. before an
 * alt-screen takeover (watch modes). `resumeRegion()` re-applies it.
 */
export function suspendRegion(): void {
  if (suspended) return;
  suspended = true;
  releaseRegion();
}

/** Re-apply the region after returning from an alt-screen takeover. */
export function resumeRegion(): void {
  if (!suspended) return;
  suspended = false;
  applyRegion();
}

/** Hard reset: drop all reservations and restore the full-screen region. */
export function resetRegion(): void {
  footerReserved = 0;
  alertReserved = 0;
  releaseRegion();
}

/** Test-only: reset module state without touching the real terminal. */
export function __resetScrollRegionForTest(): void {
  // Detach the real resize/exit handlers + reset the attached flag too, or
  // tests leak listeners and become order-dependent (duplicate callbacks).
  if (handlersAttached) {
    process.stdout.off('resize', onResize);
    process.off('exit', onExit);
    handlersAttached = false;
  }
  footerReserved = 0;
  alertReserved = 0;
  applied = false;
  appliedBottom = null;
  suspended = false;
  resizeListeners.clear();
}
