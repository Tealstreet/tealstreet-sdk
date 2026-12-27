/** A page that ran nothing for this long was asleep or frozen, and its connections may be dead. */
const GAP_MS = 10_000;

/**
 * Notices that the page did not run. Both clocks count: the monotonic one stops during sleep on some
 * phones, and the wall clock can be set back. A wall clock set forward looks like a gap, once.
 */
export function createPulse() {
  let wall = Date.now();
  let steady = performance.now();
  return {
    overdue: (): boolean => Date.now() - wall > GAP_MS || performance.now() - steady > GAP_MS,
    beat(): void {
      wall = Date.now();
      steady = performance.now();
    },
  };
}
