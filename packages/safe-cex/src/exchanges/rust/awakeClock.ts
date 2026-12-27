import { LATE_MS, MAX_GRACES } from '@tealstreet/http-over-websocket/src/answerWait';

/** How often the clock is read while a write is unanswered, so that a longer gap means the page did not run. */
export const BEAT_MS = 500;

/**
 * `performance.now()`, but while a sent write is unanswered any time the page did not run is left out.
 * Some devices' clocks keep running in suspend, and every limit on that write would pass before its
 * answer is read. A busy page or a slowed background tab counts too: it only gives the write more time.
 * Like the write's own limit, it does so at most three times, or a hidden tab would hold back every timer.
 */
export const createAwakeClock = () => {
  let leftOut = 0;
  let lastRead = performance.now();
  let unanswered = 0;
  let graces = 0;
  let beat: ReturnType<typeof setTimeout> | undefined;
  const now = () => {
    const read = performance.now();
    const missed = read - lastRead - BEAT_MS;
    if (unanswered > 0 && graces < MAX_GRACES && missed > LATE_MS) {
      graces++;
      leftOut += missed;
    }
    lastRead = read;
    return read - leftOut;
  };
  const keepReading = () => {
    beat = setTimeout(() => {
      try {
        now();
      } finally {
        if (unanswered > 0) keepReading();
      }
    }, BEAT_MS);
  };
  return {
    now,
    awaitAnswer: () => {
      now();
      graces = 0;
      if (unanswered++ === 0) keepReading();
      let waiting = true;
      return () => {
        if (!waiting) return;
        waiting = false;
        now();
        if (--unanswered === 0) clearTimeout(beat);
      };
    },
  };
};
