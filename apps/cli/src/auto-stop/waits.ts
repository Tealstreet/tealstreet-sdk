// What Auto SL waits for on each account, for `autosl status` and one notice per wait. The crate names the waits
// (`AutoStopMaintainer.waits`); this only dates and words them. It never schedules a round or touches a stop.

import type { AutoStopSide, AutoStopSideWait } from './core';

/** How long a wait goes unmentioned (web's `BALANCE_WAIT_NOTICE_MS`). */
export const WAIT_NOTICE_MS = 15_000;
/** Accounts whose waits began together share one line: the terminal drops lines past its rate limit. */
const GATHER_MS = 1_000;

export interface AutoStopWait {
  /** Absent where the whole account waits. */
  readonly symbol?: string;
  readonly side?: AutoStopSide;
  readonly reason: AutoStopSideWait['reason'] | 'accountLoading';
  /** A stop loss rests on the position meanwhile. */
  readonly stopped: boolean;
  /** The currency whose balance is unread. */
  readonly currency?: string;
}

export interface DatedWait extends AutoStopWait {
  readonly since: number;
}

interface HeldWait {
  readonly wait: AutoStopWait;
  readonly since: number;
  readonly told: boolean;
}

export const waitCause = ({ reason, currency }: AutoStopWait): string => {
  switch (reason) {
    case 'balanceUnread':
      return `the ${currency || 'account'} balance has not loaded`;
    case 'turnOnPending':
      return 'it was open when Auto SL was turned on and has not been checked yet';
    case 'listOutOfDate':
      return 'the list of positions or orders is out of date';
    case 'dataUnread':
      return 'its price or position data has not loaded';
    case 'stopNotShown':
      return 'the stop Auto SL sent has not shown up yet';
    case 'placing':
      return 'Auto SL has not placed it yet';
    case 'accountLoading':
      return 'its positions and orders have not loaded';
  }
};

/** What the wait means for the position `on` names. */
export const waitEffect = (wait: AutoStopWait, on: string): string => {
  if (wait.symbol === undefined) return `No position is checked on ${on}`;
  if (wait.stopped) return `${on} keeps its stop, but Auto SL cannot move it yet`;
  // an out-of-date list or an unanswered send may hide one
  const seen = wait.reason === 'listOutOfDate' || wait.reason === 'stopNotShown' ? 'No stop seen' : 'No stop';
  return `${seen} on ${on}`;
};

export const waitPosition = ({ symbol, side }: AutoStopWait): string => `${symbol} ${side}`;

const keyOf = ({ symbol, side }: AutoStopWait): string => JSON.stringify([symbol, side]);

const noticeOf = (told: readonly { readonly account: string; readonly wait: AutoStopWait }[]): string => {
  const groups = new Map<string, { readonly wait: AutoStopWait; readonly on: string[] }>();
  for (const { account, wait } of told) {
    const cause = JSON.stringify([waitEffect(wait, ''), waitCause(wait)]);
    const group = groups.get(cause) ?? { wait, on: [] };
    group.on.push(wait.symbol === undefined ? account : `${waitPosition(wait)} (${account})`);
    groups.set(cause, group);
  }
  const lines = [...groups.values()].map(({ wait, on }) => `${waitEffect(wait, on.join(', '))}: ${waitCause(wait)}.`);
  const action = told.some(({ wait }) => !wait.stopped) ? ' Place your own stop where you need one now.' : '';
  return `Auto SL is waiting. ${lines.join(' ')}${action}`;
};

export interface AutoStopWaits {
  /** What waits on the account now, after a round. */
  update(account: string, waits: readonly AutoStopWait[]): void;
  /** This process stopped maintaining the account; `say` it where a wait had been named. */
  drop(account: string, say: boolean): void;
  /** What waits now, dated from when it was first seen. */
  list(account: string): DatedWait[];
}

export const createAutoStopWaits = (env: {
  readonly now: () => number;
  readonly warn: (text: string) => void;
  readonly info: (text: string) => void;
  /** What waits in the store as it is now; undefined when that cannot be read. */
  readonly look: (account: string) => readonly AutoStopWait[] | undefined;
}): AutoStopWaits => {
  const held = new Map<string, Map<string, HeldWait>>();
  let timer: ReturnType<typeof setTimeout> | undefined;

  const arm = (overdueToo: boolean): void => {
    clearTimeout(timer);
    const now = env.now();
    const due = [...held.values()]
      .flatMap((waits) => [...waits.values()])
      .filter(({ told }) => !told)
      .map(({ since }) => since + WAIT_NOTICE_MS)
      .filter((at) => overdueToo || at > now);
    if (due.length === 0) return;
    timer = setTimeout(tell, Math.max(Math.min(...due) - now, 0) + GATHER_MS);
    (timer as { unref?: () => void }).unref?.();
  };

  const tell = (): void => {
    const told: { account: string; wait: AutoStopWait }[] = [];
    for (const [account, waits] of held) {
      const due = [...waits].filter(([, { since, told }]) => !told && env.now() - since >= WAIT_NOTICE_MS);
      if (due.length === 0) continue;
      // it may have ended since the last round
      const looked = env.look(account);
      const fresh = looked && new Map(looked.map((wait) => [keyOf(wait), wait]));
      for (const [key, { wait, since }] of due) {
        const still = fresh ? fresh.get(key) : wait;
        if (!still) continue;
        waits.set(key, { wait: still, since, told: true });
        told.push({ account, wait: still });
      }
    }
    if (told.length > 0) env.warn(noticeOf(told));
    // one that ended in the store alone is settled by the account's next round
    arm(false);
  };

  return {
    update: (account, waits) => {
      const before = held.get(account);
      const after = new Map<string, HeldWait>();
      for (const wait of waits) {
        const known = before?.get(keyOf(wait));
        const lostStop = known?.wait.stopped === true && !wait.stopped;
        after.set(keyOf(wait), {
          wait,
          since: known?.since ?? env.now(),
          told: known?.told === true && !lostStop,
        });
      }
      if (after.size > 0) held.set(account, after);
      else held.delete(account);
      const ended = [...(before ?? [])]
        .filter(([key, { told }]) => told && !after.has(key))
        .map(([, { wait }]) => wait);
      const sides = ended.filter(({ symbol }) => symbol !== undefined).map(waitPosition);
      if (sides.length > 0) env.info(`Auto SL is no longer waiting on ${sides.join(', ')} (${account}).`);
      else if (ended.length > 0) env.info(`Auto SL is no longer waiting on ${account}.`);
      arm(true);
    },
    drop: (account, say) => {
      const waits = held.get(account);
      if (!waits) return;
      held.delete(account);
      arm(true);
      const told = [...waits.values()].filter(({ told }) => told).map(({ wait }) => wait);
      if (!say || told.length === 0) return;
      const sides = told.filter(({ symbol }) => symbol !== undefined).map(waitPosition);
      const waiting =
        sides.length > 0 ? ` ${sides.join(', ')} ${sides.length > 1 ? 'were' : 'was'} still waiting.` : '';
      env.info(`This CLI no longer maintains Auto SL on ${account}.${waiting}`);
    },
    list: (account) => {
      const waits = held.get(account);
      const looked = env.look(account) ?? [...(waits?.values() ?? [])].map(({ wait }) => wait);
      return looked.map((wait) => ({ ...wait, since: waits?.get(keyOf(wait))?.since ?? env.now() }));
    },
  };
};
