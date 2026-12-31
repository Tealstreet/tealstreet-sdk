/** Waits between the reads of one account: the first gives the store time to settle what a frame may yet show. */
export const EVIDENCE_READ_BACKOFF_MS = [1_500, 3_000, 6_000, 15_000, 30_000, 60_000] as const;
const FIRST_MS = EVIDENCE_READ_BACKOFF_MS[0];

/** What a read could settle for an account now. */
export interface EvidenceReadPlan {
  /** Absent while no read could settle anything. A rejection is a failed read, which proves nothing. */
  readonly read?: () => Promise<void>;
  /** How soon there may be more to read for, in ms: the loop looks again no later. Absent, nothing is awaited. */
  readonly nextIn?: number;
}

export interface EvidenceReadsHost {
  /** Something still counts that a read could let go. The loop ends once nothing does. */
  readonly hasWork: (account: string) => boolean;
  readonly plan: (account: string) => EvidenceReadPlan;
}

interface Loop {
  timer: ReturnType<typeof setTimeout> | undefined;
  dueAt: number;
  attempt: number;
  /** New evidence came while a read was running: the next one follows it this soon. */
  within?: number;
}

/**
 * The per-account read loop of a reservation ledger (rule 4), one for every host: it only decides when to ask the
 * exchange, and the host decides what an answer proves. A failed read's wait outlives its loop, so no event, however
 * often it repeats, brings the next read forward while reads fail.
 */
export const createEvidenceReads = ({ hasWork, plan }: EvidenceReadsHost) => {
  const loops = new Map<string, Loop>();
  /** Accounts whose last read failed: how many turns it has backed off, and when the next may go. */
  const failing = new Map<string, { readonly attempt: number; readonly until: number }>();

  const arm = (account: string, loop: Loop, delay: number) => {
    if (loop.timer !== undefined) clearTimeout(loop.timer);
    loop.dueAt = Date.now() + delay;
    loop.timer = setTimeout(() => void tick(account, loop), delay);
    (loop.timer as { unref?: () => void }).unref?.();
  };

  const tick = async (account: string, loop: Loop): Promise<void> => {
    loop.timer = undefined;
    let failed = false;
    try {
      const { read, nextIn = Infinity } = plan(account);
      if (!read) {
        loop.attempt = failing.get(account)?.attempt ?? 0;
        if (nextIn === Infinity) loops.delete(account);
        else arm(account, loop, Math.min(nextIn, FIRST_MS));
        return;
      }
      await read();
    } catch {
      failed = true;
    }
    // stopped while it read: an account forgotten, or a loop that took its place
    if (loops.get(account) !== loop) return;
    const delay = EVIDENCE_READ_BACKOFF_MS[Math.min(loop.attempt, EVIDENCE_READ_BACKOFF_MS.length - 1)];
    loop.attempt += 1;
    if (failed) failing.set(account, { attempt: loop.attempt, until: Date.now() + delay });
    else failing.delete(account);
    if (!hasWork(account)) {
      loops.delete(account);
      failing.delete(account);
      return;
    }
    let nextIn = Infinity;
    try {
      if (!failed) nextIn = plan(account).nextIn ?? Infinity;
    } catch {
      // the next turn asks again, and counts it as a failed read
    }
    const { within } = loop;
    loop.within = undefined;
    arm(account, loop, !failed && within !== undefined ? within : Math.min(delay, Math.max(nextIn, FIRST_MS)));
  };

  /** Starts reading, unless a loop runs already. */
  const start = (account: string): void => {
    if (!hasWork(account)) {
      failing.delete(account);
      return;
    }
    if (loops.has(account)) return;
    const { attempt, until } = failing.get(account) ?? { attempt: 0, until: 0 };
    const loop: Loop = { timer: undefined, dueAt: 0, attempt };
    loops.set(account, loop);
    arm(account, loop, Math.max(FIRST_MS, until - Date.now()));
  };

  /** The same for new evidence, `within` this long: not waiting out the longer turn of a loop whose reads succeed. */
  const soon = (account: string, within: number = FIRST_MS): void => {
    start(account);
    const loop = loops.get(account);
    if (!loop || failing.has(account)) return;
    loop.attempt = 0;
    // no timer: a read is running, which may have been asked for too early to hold it
    if (loop.timer === undefined) loop.within = Math.min(loop.within ?? within, within);
    else if (loop.dueAt > Date.now() + within) arm(account, loop, within);
  };

  /** Forgets one account, or every one. */
  const stop = (account?: string): void => {
    for (const key of account === undefined ? [...loops.keys()] : [account]) {
      clearTimeout(loops.get(key)?.timer);
      loops.delete(key);
    }
    if (account === undefined) failing.clear();
    else failing.delete(account);
  };

  return { start, soon, stop };
};
