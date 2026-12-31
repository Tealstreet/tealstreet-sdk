import type { ActiveChaser, ActiveTWAP, OrderSide } from '../../types';

import { TwapStatus } from '../../webworker/twap/TwapStatus';

/** A stop that has not shown up in the account's rows is sent again this often: it is idempotent. */
const STOP_RESEND_MS = 5_000;
const NOT_CONFIRMED_MS = 15_000;
const STOP_GIVE_UP_MS = 60_000;
/** After a stop the user was told was uncertain is confirmed, the chase's own end has this long to say how it ended. */
const OUTCOME_WAIT_MS = 10_000;
/** A chase's row and its completion arrive together; past this, a row gone alone is a chase that died. */
const UNENDED_CHASE_MS = 3_000;

type Rows = { activeChasers: ActiveChaser[]; activeTWAPs: ActiveTWAP[] };

/** The `chaser:complete` fields this reads. */
export type ChaseEnd = {
  id?: string;
  symbol?: string;
  side?: OrderSide;
  size?: number;
  filled?: number;
  outcomeTold?: boolean;
  /** The server replayed it to a page that was away when the chase ended. */
  replayed?: boolean;
};

/** Chase ends this tab has heard, live or replayed. */
export type SeenEnds = { has: (id: string) => boolean; add: (id: string) => void };

const SEEN_ENDS_KEY = 'tealstreet:seenChaseEnds';
/** Past the hosted server's 30-minute replay window (`UNHEARD_TTL`). */
const SEEN_ENDS_KEEP_MS = 60 * 60_000;
const SEEN_ENDS_MAX = 256;
/** TWAP slice chase ids remembered so their ends never confirm a claimed start; oldest go first. */
const SLICES_KEPT = 1_024;

/**
 * Chase ends this tab has heard, kept in its sessionStorage: a reloaded tab is a
 * new hosted device, which the server replays an end the tab already showed.
 * Keyed by venue and account, since chase ids repeat across accounts. Until the
 * account is named, or without storage, it remembers them for this page only.
 */
export const tabSeenEnds = (
  venue: string,
  account: () => string | undefined,
  now: () => number = Date.now,
): SeenEnds => {
  const page = new Set<string>();
  const key = (id: string) => {
    const name = account();
    return name === undefined ? undefined : `${venue}\n${name}\n${id}`;
  };
  const read = (): Array<[string, number]> => {
    try {
      const rows: unknown = JSON.parse(sessionStorage?.getItem(SEEN_ENDS_KEY) ?? '[]');
      if (!Array.isArray(rows)) return [];
      return rows.filter(
        (row): row is [string, number] =>
          Array.isArray(row) && typeof row[0] === 'string' && typeof row[1] === 'number' && now() - row[1] < SEEN_ENDS_KEEP_MS,
      );
    } catch {
      return [];
    }
  };
  return {
    has: (id) => {
      const stored = key(id);
      return page.has(id) || (stored !== undefined && read().some(([seen]) => seen === stored));
    },
    add: (id) => {
      page.add(id);
      if (page.size > SEEN_ENDS_MAX) page.delete(page.values().next().value as string);
      const stored = key(id);
      if (stored === undefined) return;
      try {
        const rows = read().filter(([seen]) => seen !== stored);
        rows.push([stored, now()]);
        sessionStorage?.setItem(SEEN_ENDS_KEY, JSON.stringify(rows.slice(-SEEN_ENDS_MAX)));
      } catch {
        // A full or blocked storage leaves only this page's memory.
      }
    },
  };
};

const pageSeenEnds = (): SeenEnds => {
  const ids = new Set<string>();
  return { has: (id) => ids.has(id), add: (id) => void ids.add(id) };
};

/** A stop the user was told was uncertain: they are owed how it ended. */
type Owed = { label: string; done?: () => void };

const chaseOutcome = ({ symbol, size, filled = 0 }: ChaseEnd) => {
  if (!(filled > 0)) return `Chase on ${symbol} stopped with nothing filled.`;
  if (size !== undefined && filled >= size) return `Chase on ${symbol} filled ${filled} before its stop took effect.`;
  return `Chase on ${symbol} stopped after filling ${filled}${size !== undefined ? ` of ${size}` : ''}.`;
};

/** A running chase lost with its engine: no completion will ever say how it ended. */
const unendedChase = (chase: ActiveChaser) => {
  const orders = chase.currentOrderIds?.length ? `order ${chase.currentOrderIds.join(', ')}` : 'order';
  return (
    // NX isPageEngineLostChaseNotice matches this prefix to keep it off Hosted accounts.
    `Chase on ${chase.symbol} ended without a result: it was interrupted. ` +
    `Its ${orders} may still be open or may have filled. Check your open orders and positions.`
  );
};

/** How a chase ended while the page was away; its fill toast went with the page. */
const awayOutcome = ({ symbol, size, filled = 0 }: ChaseEnd) => {
  if (!(filled > 0)) return `Chase on ${symbol} stopped while you were away, with nothing filled.`;
  if (size !== undefined && filled >= size) return `Chase on ${symbol} filled ${filled} while you were away.`;
  return `Chase on ${symbol} stopped while you were away, after filling ${filled}${size !== undefined ? ` of ${size}` : ''}.`;
};

/**
 * A page caller that tells the user how its own chase start went (TEAL-49), passed beside the
 * `chaser:start` data. The watch marks it `claimed`; an engine that leaves it unclaimed confirms
 * nothing. Its verdict comes once: `onConfirmed`, or at 15 s of silence `onUnconfirmed` instead
 * of the generic notice. After that the watch keeps looking and may still say `onConfirmed`, once,
 * until `release`. A disposed watch says `onUnconfirmed` only to a claim still owed its verdict.
 */
export type ChaseStartClaim = {
  claimed?: boolean;
  onConfirmed: () => void;
  onUnconfirmed: () => void;
  /** Set by the watch: stops it. */
  release?: () => void;
};

const isChaseStartClaim = (value: unknown): value is ChaseStartClaim =>
  typeof (value as ChaseStartClaim | undefined)?.onConfirmed === 'function' &&
  typeof (value as ChaseStartClaim | undefined)?.onUnconfirmed === 'function';

type AlgoWatchHost = {
  rows: () => Rows;
  subscribe: (listener: () => void) => () => void;
  /** Sends the op again through the account's bridge, as the original click did. */
  resend: (op: string, data: unknown) => void;
  tell: (message: string) => void;
  /** Chase ends heard before, by this tab; this page's alone when absent. */
  seen?: SeenEnds;
};

const chaserStopped = (rows: Rows, id: string) => {
  const row = rows.activeChasers.find((chaser) => chaser.id === id);
  return !row || row.isStopped;
};
const twapStatus = (rows: Rows, id: string) => rows.activeTWAPs.find((twap) => twap.id === id)?.status;
const twapStopped = (rows: Rows, id: string) => {
  const status = twapStatus(rows, id);
  return status === undefined || status === TwapStatus.Completed;
};

/**
 * Algo ops are one way: the server's only answer is the account's rows, so a frame
 * lost with a dying socket used to say nothing. This watches those rows. A stop is
 * sent again until they confirm it; a start, resume or pause is never sent again,
 * and the user is told when it is not confirmed.
 */
export class AlgoControlWatch {
  private readonly watches = new Set<() => void>();
  private resending = false;

  /** Chases the rows show running, and those whose completion came. */
  private running = new Map<string, ActiveChaser>();
  private readonly ended = new Set<string>();
  /** Chase ends already heard, so a replay of one is not told as news. */
  private readonly seen: SeenEnds;
  /** Chases a stop was sent for: whoever sent it reports how they end. */
  private readonly stopSent = new Set<string>();
  private readonly unended = new Map<string, ReturnType<typeof setTimeout>>();
  private readonly stopTracking: () => void;

  constructor(private readonly host: AlgoWatchHost) {
    this.seen = host.seen ?? pageSeenEnds();
    this.stopTracking = host.subscribe(() => this.trackChases());
    this.trackChases();
  }

  /** A chase whose row goes with no completion died with its engine: say so, naming its order. */
  private trackChases() {
    const rows = new Map(this.host.rows().activeChasers.map((chase) => [chase.id, chase]));
    for (const [id, chase] of this.running) {
      if (rows.has(id) || this.unended.has(id)) continue;
      if (this.ended.delete(id) || this.stopSent.delete(id) || this.owed.has(id)) continue;
      this.unended.set(
        id,
        setTimeout(() => {
          this.unended.delete(id);
          if (!this.ended.delete(id)) this.host.tell(unendedChase(chase));
        }, UNENDED_CHASE_MS),
      );
    }
    for (const id of this.stopSent) if (!rows.has(id)) this.stopSent.delete(id);
    for (const [id, chase] of rows) {
      if (chase.twapId && !this.slices.has(id)) {
        this.slices.add(id);
        if (this.slices.size > SLICES_KEPT) this.slices.delete(this.slices.values().next().value as string);
      }
      const timer = this.unended.get(id);
      if (timer !== undefined) clearTimeout(timer);
      this.unended.delete(id);
    }
    this.running = rows;
  }

  /** The op just went out; call for every chaser or TWAP control op. */
  observe(op: string, data: unknown, claim?: unknown) {
    if (this.resending) return;
    const id = typeof data === 'string' ? data : undefined;
    if (op === 'chaser:terminate' && id) this.stopSent.add(id);
    const rows = this.host.rows();
    switch (op) {
      case 'chaser:terminate':
        if (id && !chaserStopped(rows, id)) this.watchStop(op, id, 'Chase', (next) => chaserStopped(next, id));
        break;
      case 'twap:stop':
        if (id && !twapStopped(rows, id)) this.watchStop(op, id, 'TWAP', (next) => twapStopped(next, id));
        break;
      case 'twap:pause':
        if (id && twapStatus(rows, id) === TwapStatus.Running) {
          this.watchOnce('TWAP pause', (next) => twapStatus(next, id) !== TwapStatus.Running);
        }
        break;
      case 'twap:resume':
        if (id && twapStatus(rows, id) === TwapStatus.Paused) {
          this.watchOnce('TWAP resume', (next) => twapStatus(next, id) !== TwapStatus.Paused);
        }
        break;
      case 'chaser:start':
      case 'twap:start': {
        const { symbol, side } = (data ?? {}) as { symbol?: string; side?: OrderSide };
        if (op === 'twap:start') {
          const before = new Set(rows.activeTWAPs.map((twap) => twap.id));
          this.watchOnce(`TWAP start for ${symbol}`, (next) => next.activeTWAPs.some((twap) => !before.has(twap.id)));
        } else {
          const before = new Set(rows.activeChasers.map((chaser) => chaser.id));
          const started = (next: Rows) =>
            this.completedChaseSymbols.delete(symbol ?? '') ||
            next.activeChasers.some((chaser) => !before.has(chaser.id) && chaser.symbol === symbol && chaser.side === side);
          if (isChaseStartClaim(claim)) this.watchClaimedStart(claim, before, { symbol, side });
          else this.watchOnce(`Chase start for ${symbol}`, started);
        }
        break;
      }
      default:
    }
  }

  private readonly completedChaseSymbols = new Set<string>();
  /** The completion its checks are running for, for a claimed start's stricter reading. */
  private completing?: ChaseEnd;
  /** TWAP slice chases the rows have shown, so their ends are never taken for a start. */
  private readonly slices = new Set<string>();

  /** A chase can finish between two row updates, leaving no row to see. */
  chaseCompleted(event: ChaseEnd) {
    if (event.id !== undefined) {
      const timer = this.unended.get(event.id);
      if (timer !== undefined) clearTimeout(timer);
      this.unended.delete(event.id);
      if (this.running.has(event.id)) this.ended.add(event.id);
    }
    if (event.symbol) {
      this.completedChaseSymbols.add(event.symbol);
      this.completing = event;
      try {
        for (const check of [...this.checks]) check();
      } finally {
        this.completing = undefined;
        this.completedChaseSymbols.delete(event.symbol);
      }
    }
    const heardBefore = event.id !== undefined && this.seen.has(event.id);
    if (event.id !== undefined) this.seen.add(event.id);
    const owed = event.id === undefined ? undefined : this.owed.get(event.id);
    if (!owed || event.id === undefined) {
      // Once per chase, across a rejoin or a reload of this tab: either may replay it.
      if (event.replayed && !event.outcomeTold && event.id !== undefined && !heardBefore) {
        this.host.tell(awayOutcome(event));
      }
      return;
    }
    this.settle(event.id);
    // A stop the chaser had to retry ends with its own message: one outcome, not two.
    if (!event.outcomeTold) this.host.tell(chaseOutcome(event));
  }

  private readonly owed = new Map<string, Owed>();

  private owe(id: string, label: string) {
    if (!this.owed.has(id)) this.owed.set(id, { label });
  }

  private settle(id: string) {
    this.owed.get(id)?.done?.();
    this.owed.delete(id);
  }

  /** The stop landed after the user was told it might not: say how it ended. */
  private confirmedLate(id: string) {
    const owed = this.owed.get(id);
    if (!owed) return;
    if (owed.label !== 'Chase') {
      this.settle(id);
      this.host.tell(`${owed.label} has now stopped.`);
      return;
    }
    // A chase says how it ended in its own completion; a confirmation alone cannot.
    const timer = setTimeout(() => {
      this.settle(id);
      this.host.tell('The chase has stopped. Check your open orders and positions for fills.');
    }, OUTCOME_WAIT_MS);
    owed.done = () => clearTimeout(timer);
  }

  private readonly checks = new Set<() => void>();

  private watch(confirmed: (rows: Rows) => boolean, timers: Array<[number, () => void]>) {
    const handles = timers.map(([ms, run]) => setTimeout(run, ms));
    const check = () => {
      if (confirmed(this.host.rows())) stop();
    };
    const unsubscribe = this.host.subscribe(check);
    const stop = () => {
      handles.forEach(clearTimeout);
      unsubscribe();
      this.checks.delete(check);
      this.watches.delete(stop);
    };
    this.checks.add(check);
    this.watches.add(stop);
    return stop;
  }

  private watchOnce(what: string, confirmed: (rows: Rows) => boolean) {
    const stop = this.watch(confirmed, [
      [
        NOT_CONFIRMED_MS,
        () => {
          stop();
          this.host.tell(
            `${what} wasn’t confirmed after ${NOT_CONFIRMED_MS / 1000}s. ` +
              'Check your open orders before trying again.',
          );
        },
      ],
    ]);
  }

  /** Claimed starts still owed their verdict, each with how a disposed watch gives it. */
  private readonly unsettledClaims = new Map<ChaseStartClaim, () => void>();

  /**
   * Only this start's own chase confirms a claim, since the caller tells the user it started: a new
   * row on that symbol and side that is not a TWAP's slice, or the live end of such a chase. An end
   * whose chase the watch cannot tell from a slice (one was seen, or a TWAP runs on that side) does
   * not count. The generic watch reads any new row or end on the symbol, and stays as it was.
   */
  private watchClaimedStart(
    claim: ChaseStartClaim,
    before: ReadonlySet<string>,
    { symbol, side }: { symbol?: string; side?: OrderSide },
  ) {
    const ownRow = (rows: Rows) =>
      rows.activeChasers.some(
        (chaser) => !before.has(chaser.id) && chaser.symbol === symbol && chaser.side === side && !chaser.twapId,
      );
    const ownEnd = (rows: Rows, end: ChaseEnd | undefined) =>
      end?.id !== undefined &&
      !end.replayed &&
      !before.has(end.id) &&
      end.symbol === symbol &&
      end.side === side &&
      !this.slices.has(end.id) &&
      !rows.activeTWAPs.some((twap) => twap.symbol === symbol && twap.side === side);
    // Each verdict happens once: confirming stops the watch, and only a claim still in
    // `unsettledClaims` is owed `onUnconfirmed`, by the deadline or by a dispose.
    const confirmed = (rows: Rows) => {
      if (!ownRow(rows) && !ownEnd(rows, this.completing)) return false;
      this.unsettledClaims.delete(claim);
      claim.onConfirmed();
      return true;
    };
    claim.claimed = true;
    this.unsettledClaims.set(claim, () => claim.onUnconfirmed());
    let stop = this.watch(confirmed, [
      [
        NOT_CONFIRMED_MS,
        () => {
          stop();
          this.unsettledClaims.delete(claim);
          // The rows can still bring it: the caller's notice hears of it until released.
          stop = this.watch(confirmed, []);
          claim.onUnconfirmed();
        },
      ],
    ]);
    claim.release = () => {
      this.unsettledClaims.delete(claim);
      stop();
    };
  }

  private readonly stopping = new Set<string>();

  private watchStop(op: string, id: string, label: string, confirmed: (rows: Rows) => boolean) {
    // A second click on a stop already being retried adds nothing.
    if (this.stopping.has(id)) return;
    this.stopping.add(id);
    const timers: Array<[number, () => void]> = [
      [
        NOT_CONFIRMED_MS,
        () => {
          this.owe(id, label);
          this.host.tell(`Still trying to stop ${label}.`);
        },
      ],
    ];
    for (let at = STOP_RESEND_MS; at < STOP_GIVE_UP_MS; at += STOP_RESEND_MS) {
      timers.push([
        at,
        () => {
          this.resending = true;
          try {
            this.host.resend(op, id);
          } finally {
            this.resending = false;
          }
        },
      ]);
    }
    timers.push([
      STOP_GIVE_UP_MS,
      () => {
        stop();
        this.stopping.delete(id);
        this.owe(id, label);
        this.host.tell(
          `We couldn’t confirm that ${label} stopped after ${STOP_GIVE_UP_MS / 1000}s. Check it before stopping it again.`,
        );
        // Sent no more, but still watched: the user is told how it ends when the connection returns.
        const owed = this.owed.get(id);
        const unwatch = this.watch((rows) => {
          const done = confirmed(rows);
          if (done) this.confirmedLate(id);
          return done;
        }, []);
        if (owed) owed.done = unwatch;
      },
    ]);
    const stop = this.watch((rows) => {
      const done = confirmed(rows);
      if (done) {
        this.stopping.delete(id);
        this.confirmedLate(id);
      }
      return done;
    }, timers);
  }

  dispose() {
    this.stopTracking();
    this.unended.forEach(clearTimeout);
    this.unended.clear();
    for (const stop of [...this.watches]) stop();
    for (const [claim, unconfirm] of [...this.unsettledClaims]) {
      this.unsettledClaims.delete(claim);
      unconfirm();
    }
    for (const id of [...this.owed.keys()]) this.settle(id);
    this.stopping.clear();
  }
}
