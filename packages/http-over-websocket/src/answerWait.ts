/** Longer than this between two moments that should be close together means the device slept. */
export const SLEEP_GAP_MS = 10_000;
/** What a write that was already sent still gets for its answer when its time ran out during a sleep. */
export const ANSWER_GRACE_MS = 5_000;
// A hidden tab's timers can run a minute late each time, which looks like a new sleep.
const MAX_GRACES = 3;

/**
 * Runs `expire` after `ms`; returns the cancel. A timer that ran out while the device slept fires on
 * waking, before an answer that already arrived is read, so a sent write waits a little longer.
 */
export const startAnswerWait = (ms: number, expire: () => void, isSentWrite: () => boolean): (() => void) => {
  let timer: ReturnType<typeof setTimeout>;
  let graces = 0;
  const arm = (wait: number) => {
    const dueAt = Date.now() + wait;
    timer = setTimeout(() => {
      if (graces < MAX_GRACES && Date.now() - dueAt > SLEEP_GAP_MS && isSentWrite()) {
        graces++;
        arm(ANSWER_GRACE_MS);
      } else expire();
    }, wait);
  };
  arm(ms);
  return () => clearTimeout(timer);
};
