/**
 * A timer this late means the page did not run: it slept, was busy, or is a slowed background tab. Use
 * it only to give a sent write more time. Dropping a connection or distrusting data needs a longer gap
 * (`cosigned/pulse.ts`), or a busy page would count as a sleep.
 */
export const LATE_MS = 1_000;
/** What a write that was already sent still gets for its answer when its time ran out during a sleep. */
export const ANSWER_GRACE_MS = 5_000;
const MAX_GRACES = 3;
/** A browser runs a long-hidden tab's timers once a minute, never later: more than this is a sleep. */
const MAX_THROTTLED_MS = 65_000;

/**
 * Whether being `late` may give a sent write more time. A hidden tab is awake, but one slow tick looks
 * like a short sleep, so all that could be either gets one slow tick's worth in total.
 */
export const createExtraTime = () => {
  let maybeThrottled = 0;
  return (late: number): boolean => {
    if (late <= LATE_MS) return false;
    if (late > MAX_THROTTLED_MS) return true;
    if (maybeThrottled + late > MAX_THROTTLED_MS) return false;
    maybeThrottled += late;
    return true;
  };
};

/**
 * Runs `expire` after `ms`; returns the cancel. A timer that ran out while the page did not run fires on
 * waking, before an answer that already arrived is read, so a sent write waits a little longer.
 */
export const startAnswerWait = (ms: number, expire: () => void, isSentWrite: () => boolean): (() => void) => {
  let timer: ReturnType<typeof setTimeout>;
  let graces = 0;
  const mayExtend = createExtraTime();
  const arm = (wait: number) => {
    const dueAt = Date.now() + wait;
    timer = setTimeout(() => {
      if (graces < MAX_GRACES && isSentWrite() && mayExtend(Date.now() - dueAt)) {
        graces++;
        arm(ANSWER_GRACE_MS);
      } else expire();
    }, wait);
  };
  arm(ms);
  return () => clearTimeout(timer);
};
