/**
 * A timer this late means the page did not run: it slept, was busy, or is a slowed background tab. Use
 * it only to give a sent write more time. Dropping a connection or distrusting data needs a longer gap
 * (`cosigned/pulse.ts`), or a busy page would count as a sleep.
 */
export const LATE_MS = 1_000;
/** What a write that was already sent still gets for its answer when its time ran out during a sleep. */
export const ANSWER_GRACE_MS = 5_000;
/** A hidden tab's timers can run a minute late each time, so extra time ends here. */
export const MAX_GRACES = 3;

/**
 * Runs `expire` after `ms`; returns the cancel. A timer that ran out while the page did not run fires on
 * waking, before an answer that already arrived is read, so a sent write waits a little longer.
 */
export const startAnswerWait = (ms: number, expire: () => void, isSentWrite: () => boolean): (() => void) => {
  let timer: ReturnType<typeof setTimeout>;
  let graces = 0;
  const arm = (wait: number) => {
    const dueAt = Date.now() + wait;
    timer = setTimeout(() => {
      if (graces < MAX_GRACES && Date.now() - dueAt > LATE_MS && isSentWrite()) {
        graces++;
        arm(ANSWER_GRACE_MS);
      } else expire();
    }, wait);
  };
  arm(ms);
  return () => clearTimeout(timer);
};
