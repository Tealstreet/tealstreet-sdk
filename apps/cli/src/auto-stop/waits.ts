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
  /** What is known of the position's stop loss meanwhile. */
  readonly stop: AutoStopSideWait['stop'];
  /** The currency whose balance is unread. */
  readonly currency?: string;
}

export interface DatedWait extends AutoStopWait {
  readonly since: number;
}

interface HeldWait {
  readonly wait: AutoStopWait;
  readonly since: number;
  /** What the notice said of its stop; undefined before one. */
  readonly told: Certainty | undefined;
  /** When it may be named: a stop only an out-of-date list hides gets the full delay again. */
  readonly dueAt: number;
}

/** The trader may need a stop of their own: never beside one that rests, or one sent whose outcome is open. */
const wantsOwnStop = ({ reason, stop }: AutoStopWait): boolean => stop !== 'resting' && reason !== 'stopNotShown';

/** How bad the stop's state is, so a notice repeats only for a worse one. */
type Certainty = 0 | 1 | 2;
const certaintyOf = (wait: AutoStopWait): Certainty => (!wantsOwnStop(wait) ? 0 : wait.stop === 'none' ? 2 : 1);
const untold = ({ wait, told }: HeldWait): boolean => told === undefined || certaintyOf(wait) > told;

const LIST_OUT_OF_DATE = 'the list of positions or orders is out of date';

export const waitCause = ({ reason, currency, stop }: AutoStopWait): string => {
  switch (reason) {
    case 'balanceUnread': {
      const balance = `the ${currency || 'account'} balance has not loaded`;
      return stop === 'unproven' || stop === 'notSeen' ? `${balance}, and ${LIST_OUT_OF_DATE}` : balance;
    }
    case 'turnOnPending':
      return 'it was open when Auto SL was turned on and has not been checked yet';
    case 'listOutOfDate':
      return LIST_OUT_OF_DATE;
    case 'dataUnread':
      return 'its price or position data has not loaded';
    case 'stopNotShown':
      return 'it is not confirmed yet';
    case 'placing':
      return 'Auto SL has not placed it yet';
    case 'accountLoading':
      return 'its positions and orders have not loaded';
  }
};

/** What the wait means for the position `on` names. */
export const waitEffect = (wait: AutoStopWait, on: string): string => {
  if (wait.symbol === undefined) return `No position is checked on ${on}`;
  if (wait.reason === 'stopNotShown') return `Auto SL sent a stop on ${on}`;
  switch (wait.stop) {
    case 'resting':
      return `${on} keeps its stop, but Auto SL cannot move it yet`;
    case 'unproven':
      return `Auto SL can't tell whether the stop is still there on ${on}`;
    case 'notSeen':
      return `No stop seen on ${on}`;
    case 'none':
      return `No stop on ${on}`;
  }
};

export const waitPosition = ({ symbol, side }: AutoStopWait): string => `${symbol} ${side}`;

const keyOf = ({ symbol, side }: AutoStopWait): string => JSON.stringify([symbol, side]);

const onOf = (account: string, wait: AutoStopWait): string =>
  wait.symbol === undefined ? account : `${waitPosition(wait)} (${account})`;

const noticeOf = (told: readonly { readonly account: string; readonly wait: AutoStopWait }[]): string => {
  const groups = new Map<string, { readonly wait: AutoStopWait; readonly on: string[] }>();
  for (const { account, wait } of told) {
    const cause = JSON.stringify([waitEffect(wait, ''), waitCause(wait)]);
    const group = groups.get(cause) ?? { wait, on: [] };
    group.on.push(onOf(account, wait));
    groups.set(cause, group);
  }
  const lines = [...groups.values()].map(({ wait, on }) => `${waitEffect(wait, on.join(', '))}: ${waitCause(wait)}.`);
  const bare = told.filter(({ wait }) => wantsOwnStop(wait));
  // beside a stop still unconfirmed the positions that lack one are named, so no second stop is placed there
  const where = told.some(({ wait }) => wait.reason === 'stopNotShown')
    ? `on ${bare.map(({ account, wait }) => onOf(account, wait)).join(', ')} if you need one now`
    : 'where you need one now';
  const action = bare.length > 0 ? ` Place your own stop ${where}.` : '';
  return `Auto SL is waiting. ${lines.join(' ')}${action}`;
};

/** A stop seen resting again: losing it for sure is news, one more doubt is not. */
const toldOf = (known: HeldWait | undefined, wait: AutoStopWait): Certainty | undefined =>
  known?.told === 2 && wait.stop === 'resting' ? 1 : known?.told;

export interface AutoStopWaits {
  /** What waits on the account now, after a round. */
  update(account: string, waits: readonly AutoStopWait[]): void;
  /** This process stopped maintaining the account; `say` it where a wait had been named. */
  drop(account: string, say: boolean): void;
  /** What waits now, dated from when it was first seen. */
  list(account: string, looked: readonly AutoStopWait[]): DatedWait[];
  /** What waited at the last round. */
  held(account: string): AutoStopWait[];
}

export const createAutoStopWaits = (env: {
  readonly now: () => number;
  readonly warn: (text: string) => void;
  readonly info: (text: string) => void;
  /** What waits in the store as it is now. */
  readonly look: (account: string) => readonly AutoStopWait[];
}): AutoStopWaits => {
  const held = new Map<string, Map<string, HeldWait>>();
  let timer: ReturnType<typeof setTimeout> | undefined;

  const heldOf = (account: string): AutoStopWait[] => [...(held.get(account)?.values() ?? [])].map(({ wait }) => wait);

  const arm = (overdueToo: boolean): void => {
    clearTimeout(timer);
    const now = env.now();
    const due = [...held.values()]
      .flatMap((waits) => [...waits.values()])
      .filter(untold)
      .map(({ dueAt }) => dueAt)
      .filter((at) => overdueToo || at > now);
    if (due.length === 0) return;
    timer = setTimeout(tell, Math.max(Math.min(...due) - now, 0) + GATHER_MS);
    (timer as { unref?: () => void }).unref?.();
  };

  const tell = (): void => {
    const told: { account: string; wait: AutoStopWait }[] = [];
    for (const [account, waits] of held) {
      const due = [...waits].filter(([, wait]) => untold(wait) && env.now() >= wait.dueAt);
      if (due.length === 0) continue;
      // it may have ended since the last round
      const fresh = new Map(env.look(account).map((wait) => [keyOf(wait), wait]));
      for (const [key, before] of due) {
        const still = fresh.get(key);
        if (!still || !untold({ ...before, wait: still })) continue;
        waits.set(key, { ...before, wait: still, told: certaintyOf(still) });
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
        const now = env.now();
        const next = {
          wait,
          since: known?.since ?? now,
          told: toldOf(known, wait),
          dueAt: known?.dueAt ?? now + WAIT_NOTICE_MS,
        };
        const doubted = known !== undefined && !untold(known) && untold(next) && certaintyOf(wait) === 1;
        after.set(keyOf(wait), doubted ? { ...next, dueAt: now + WAIT_NOTICE_MS } : next);
      }
      if (after.size > 0) held.set(account, after);
      else held.delete(account);
      const ended = [...(before ?? [])]
        .filter(([key, { told }]) => told !== undefined && !after.has(key))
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
      const told = [...waits.values()].filter(({ told }) => told !== undefined).map(({ wait }) => wait);
      if (!say || told.length === 0) return;
      const sides = told.filter(({ symbol }) => symbol !== undefined).map(waitPosition);
      const waiting =
        sides.length > 0 ? ` ${sides.join(', ')} ${sides.length > 1 ? 'were' : 'was'} still waiting.` : '';
      env.info(`This CLI no longer maintains Auto SL on ${account}.${waiting}`);
    },
    held: heldOf,
    list: (account, looked) => {
      const waits = held.get(account);
      return looked.map((wait) => ({ ...wait, since: waits?.get(keyOf(wait))?.since ?? env.now() }));
    },
  };
};
