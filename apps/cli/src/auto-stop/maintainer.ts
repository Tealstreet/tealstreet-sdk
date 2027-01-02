// The REPL's Auto SL host (TEAL-751). It gathers the store into the crate's views, holds the account's maintainer
// lease, executes the writes the crate asks for, schedules the rechecks it names and prints its warnings. It decides
// nothing itself: every plan, price and message is `AutoStopMaintainer`'s (see `core.ts`).
//
// The one rule this file adds: a background round writes only while this process holds a live lease grant, checked
// immediately before EVERY send; a grant lost mid-round ends it and nothing more is sent. The pre-entry tighten is
// the exception, as on web (TEAL-648): it runs on the device sending the order, whatever its standing.

import {
  cliTradeSpec,
  nativeRemainingOf,
  runningCliChases,
  runningCliTwaps,
} from '@tealstreet/cli-core/src/order/enforcedRisk/book';
import { asAutoStopSend } from '@tealstreet/cli-core/src/order/enforcedRisk/gate';
import {
  cliLedgerOf,
  hasFreshPositionsRead,
  followCliStore,
  onCliCountsProven,
  sentBracketsOf,
  symbolsWithUnprovenFills,
  unprovenCliFills,
} from '@tealstreet/cli-core/src/order/enforcedRisk/ledger';
import {
  callEnforcedRisk,
  type CliAdmitOutcome,
  type CliAlgoStartInput,
  type CliAlgoStartOutcome,
  type CliGateBase,
  type CliGateOrder,
  type EnforcedRiskModeSettings,
  type EnforcedRiskPlannedStops,
} from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { getMarginCurrency } from '@tealstreet/safe-cex/src/utils/sizing';
import { answered, READ_LIMIT_MS } from '@tealstreet/cli-core/src/order/positionProof';
import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import type {
  CliAutoStopAdmitRequest,
  CliAutoStopEntryAnswer,
  CliTraderFullStopHandoff,
} from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import {
  OrderSide,
  OrderTimeInForce,
  OrderType,
  type Order,
  type PlaceOrderOpts,
} from '@tealstreet/safe-cex/src/types';
import type {
  AutoStopAction,
  AutoStopCore,
  AutoStopCoreSettings,
  AutoStopEvent,
  AutoStopSendResult,
  AutoStopSide,
  AutoStopSideWait,
  AutoStopStep,
  AutoStopStoreView,
} from './core';
import { autoStopLeaseKey, type AutoStopLeases, type LeaseStanding, type PrivateSocketHealth } from './lease';
import { createAutoStopWaits, type AutoStopWait, type DatedWait } from './waits';

/** What `cliAdmitOrder` reads: the gate's base input and the order. */
export type CliAdmitInput = CliGateBase & { readonly order: CliGateOrder };

/** Store changes arriving together run one round. */
const DEBOUNCE_MS = 250;
/** Accounts enabled or removed, and settings changes, are noticed at least this often. */
export const SYNC_INTERVAL_MS = 5_000;
/** Every maintained account runs a round at least this often, whatever the store did. */
export const SAFETY_ROUND_MS = 30_000;
/** The crate's recheck delay is padded by this, as the web host pads it. */
const RECHECK_PAD_MS = 100;
/** How long a proof of the symbol's orders is waited for, and how often it is asked for again (as web). */
const ORDERS_READ_WAIT_MS = 3_000;
const ORDERS_REASK_MS = 1_000;
const ORDERS_READ_POLL_MS = 50;
/** A pre-entry tighten waits this long for a running pass before it refuses the opening. */
const TIGHTEN_WAIT_MS = 5_000;
/** An opening waits this long for a maintainer that is still starting, a settings read or a takeover's read. */
const START_WAIT_MS = 5_000;
const START_POLL_MS = 50;
/** A run the crate keeps going after it was told to stop is abandoned after this many answers. */
const MAX_ABORT_ANSWERS = 8;
/** No run takes more steps than this; past it the host stops answering and says so. */
const MAX_RUN_STEPS = 500;
/** How soon a round looks again while a stop waits for the settings to be read. */
const STOPS_HELD_RETRY_MS = 2_000;
/** A round under a new grant checks again this often until a settings read after the grant has landed. */
const GRANT_READ_WAIT_MS = 1_000;
/**
 * After a grant a round waits this long for a write the previous holder had in flight to show, then for an account
 * frame that arrived after it (`TAKEOVER_FALLBACK_MS` without one), as web's maintainer does.
 */
const TAKEOVER_SETTLE_MS = 2_000;
const TAKEOVER_FALLBACK_MS = 10_000;
/** A round waits this long for the account's positions and orders to load before it looks again. */
const BOOK_WAIT_MS = 1_000;
/** A frozen record write's size bound, in UTF-8 bytes of its JSON: the route refuses a body over 64 KiB. */
const FROZEN_BATCH_BYTES = 32 * 1024;
/** An exclusion forget write's size bound, in UTF-8 bytes of its sides, under the same 64 KiB limit. */
const FORGET_BATCH_BYTES = 32 * 1024;
const utf8 = new TextEncoder();
const utf8Bytes = (text: string): number => utf8.encode(text).length;

const isPlainRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

/** An own key's value, never an inherited one: an account or symbol may be named `constructor`. */
const own = (value: unknown, key: string): unknown =>
  isPlainRecord(value) && Object.hasOwn(value, key) ? value[key] : undefined;

/** A map keyed by account, symbol or side: no prototype, so no key is ever already present. */
const emptyRecord = (): Record<string, unknown> => Object.create(null) as Record<string, unknown>;

/** One side of a `{account: {symbol: {side: record}}}` record. */
const sideOf = (record: unknown, account: string, symbol: string, side: string): unknown =>
  own(own(own(record, account), symbol), side);

/** JSON with every object's keys sorted: two records compare by content, never by key order. */
const canonical = (value: unknown): string =>
  JSON.stringify(value, (_key, item: unknown) =>
    isPlainRecord(item)
      ? Object.fromEntries(
          Object.keys(item)
            .sort()
            .map((key) => [key, item[key]]),
        )
      : item,
  );

interface FrozenSideChange {
  readonly account: string;
  readonly symbol: string;
  readonly side: string;
  /** The side's new record; null removes it. */
  readonly record: unknown;
  /** What the side held when this process changed it (null: none). Local only: a takeover's read is checked
   * against it. The server fences writes by the record's counter (`frozenRevision`), never by side. */
  changedFrom: unknown;
  /**
   * The frozen record's counter `changedFrom` belongs to: the read it was made over, or, built on this process's own
   * write, the counter that write left. A read past it that shows the side moved from `changedFrom` decides.
   * Undefined while the write it was built on is still out.
   */
  overRevision?: number;
  /** The write still out that this change was built on: its outcome settles `changedFrom` and `overRevision`. */
  builtOn?: FrozenSideChange;
  /** Acknowledged: the counter its write left. */
  landedRevision?: number;
  readonly grant: number | 'send';
  /** The tracked account a round's change was made for: a replacement instance under the same name never sends it. */
  readonly entry?: Tracked;
  sent?: boolean;
  /** Its write is out and unanswered: a change made over it is built on it, even once the queue dropped it. */
  inFlight?: boolean;
  /** The base the write carrying it named: a read whose counter passed it shows the record as the server keeps it. */
  sentBase?: number;
  /** Acknowledged: kept until the installed settings read is at least this request number (sent after the ack). */
  ackedUntilSeq?: number;
}

const frozenKey = (account: string, symbol: string, side: string) => JSON.stringify([account, symbol, side]);

/** An exclusion the crate forgot, the revision of the read it was seen under, and where its write-back stands. */
interface ForgottenMark {
  readonly revision: number | undefined;
  state: 'pending' | 'sending' | 'sent';
}

/** Sets one side in a `{account: {symbol: {side: record}}}` record; null removes it, or is kept as null for a change. */
const setFrozenSide = (
  target: Record<string, unknown>,
  account: string,
  symbol: string,
  side: string,
  record: unknown,
  keepNull = false,
) => {
  const accountRow = Object.assign(emptyRecord(), own(target, account));
  const symbolRow = Object.assign(emptyRecord(), own(accountRow, symbol));
  if (record === null && !keepNull) delete symbolRow[side];
  else symbolRow[side] = record;
  if (Object.keys(symbolRow).length > 0) accountRow[symbol] = symbolRow;
  else delete accountRow[symbol];
  if (Object.keys(accountRow).length > 0) target[account] = accountRow;
  else delete target[account];
};

/**
 * The frozen max loss sides that differ between the stored record and the one the maintainer holds, as the routes'
 * side-by-side change (`{account: {symbol: {long|short: record | null}}}`); undefined when none does.
 */
export const frozenChange = (stored: unknown, held: unknown): Record<string, unknown> | undefined => {
  const keys = (value: unknown) => (isPlainRecord(value) ? Object.keys(value) : []);
  let change: Record<string, unknown> | undefined;
  for (const account of new Set([...keys(stored), ...keys(held)])) {
    for (const symbol of new Set([...keys(own(stored, account)), ...keys(own(held, account))])) {
      for (const side of ['long', 'short'] as const) {
        const was = sideOf(stored, account, symbol, side);
        const now = sideOf(held, account, symbol, side);
        if (canonical(was ?? null) === canonical(now ?? null)) continue;
        change ??= emptyRecord();
        setFrozenSide(change, account, symbol, side, isPlainRecord(now) ? now : null, true);
      }
    }
  }
  return change;
};

export interface MaintainedAccount {
  readonly name: string;
  readonly exchange: ExchangeLike;
  readonly accountConfig: ExchangeAccountConfig;
}

/** What the driver reads of the synced settings: the crate's mode, ownership, exclusions and planned stops. */
export interface AutoStopSettingsRead {
  readonly settings: EnforcedRiskModeSettings;
  readonly excluded: unknown;
  readonly owned: unknown;
  /** The stored frozen max loss record (`trade.enforcedRiskAutoStopFrozen`). */
  readonly frozen: unknown;
  /** The frozen record's write counter as read (`enforcedRiskAutoStopFrozenRevision`, 0 when absent). */
  readonly frozenRevision?: number;
  readonly plannedStops: EnforcedRiskPlannedStops;
  /** The settings' critical revision, when the server publishes it: forgotten exclusions are scoped to it. */
  readonly revision?: number;
}

/** The excluded sides a forget write names, `[account, symbol, side]`. */
export type ExcludedSide = readonly [string, string, string];

export interface AutoStopDriverEnv {
  readonly leases: AutoStopLeases;
  /** The crate's maintainer; `loading` while the engine loads, undefined when the loaded engine has none. */
  readonly createCore: (settings: AutoStopCoreSettings) => AutoStopCore | 'loading' | undefined;
  readonly accounts: () => MaintainedAccount[];
  readonly readSettings: () => AutoStopSettingsRead | null;
  /** TEAL-647: false while the stored read is older than a pushed revision or than the freshness bound. */
  readonly settingsCurrent: () => boolean;
  /** TEAL-1054: whether the setting was read just now, and the short read a stop waits for when it was not. */
  readonly settingsConfirmed: () => boolean;
  readonly confirmSettings: () => Promise<void>;
  /** A pushed revision is newer than the read (the crate words a refused tighten by it). */
  readonly settingsBehindPush?: () => boolean;
  /** Why the settings are not current, as a clause. */
  readonly settingsProblem?: () => string;
  /** The signed-in user and the login's lifetime: the crate builds its side keys from them. */
  readonly owner: () => string;
  readonly lifetime: () => number;
  /** False once the login that started this driver has ended. */
  readonly sessionCurrent: () => boolean;
  readonly warn: (text: string) => void;
  readonly info?: (text: string) => void;
  readonly now?: () => number;
  /** The number of the request whose settings answer is installed (`enforcedRiskSettingsReadSeq`). */
  readonly settingsReadSeq: () => number;
  /** Sends a settings read after every request already sent; returns the lowest request number that answers it. */
  readonly requestSettingsRead: () => number;
  /** Store the frozen max loss sides this process's rounds changed (TEAL-726). */
  /** Resolves with the sides the server left as stored (another device changed them), or `refused` for a change it
   * will never take (malformed, too large). Rejects when it may simply be retried. */
  /** Merge Auto SL's ownership record into the server's (a set: resending is harmless). */
  readonly persistOwned: (record: unknown) => Promise<void>;
  /**
   * Remove exclusions this process saw flat, only where the critical revision is still `baseRevision`. `moved`: the
   * revision moved and nothing was removed; `refused`: the server will never take it. Rejects when it may be retried.
   */
  readonly persistExcludedForget: (
    sides: readonly ExcludedSide[],
    baseRevision: number,
  ) => Promise<{ readonly forgotten: readonly (readonly string[])[] } | 'moved' | 'refused'>;
  /** The REPL's persisted simulation mode: while it is on, Auto SL holds no lease and sends nothing to the venue. */
  readonly simulating?: () => boolean;
  readonly persistFrozen: (change: Record<string, unknown>, base: number) => Promise<FrozenWriteOutcome | 'refused'>;
}

/**
 * A frozen record write's answer: `conflicts` names every side of the change when the record moved since `base`
 * (nothing written), else none; `frozenRevision` is the counter then, and `seq` the write's request number.
 */
export interface FrozenWriteOutcome {
  readonly conflicts: readonly (readonly string[])[];
  readonly frozenRevision?: number;
  readonly seq: number;
}

interface Tracked {
  readonly account: MaintainedAccount;
  readonly leaseKey: string;
  readonly unsubscribe: () => void;
  lastOrders: unknown;
  lastPositions: unknown;
  /** What `noteStore` last saw, and when the crate asked to look again. */
  lastNoted?: string;
  dueTimer?: ReturnType<typeof setTimeout>;
  asking?: boolean;
  debounce?: ReturnType<typeof setTimeout>;
  lastAction?: { text: string; at: number };
  /** Bumped on every grant and every loss: a round writes only under the grant it started with. */
  grants: number;
  /** Set by a grant: no round prices a stop, and no opening is admitted, until a settings answer at least this
   * request number (a read sent after the grant) is installed. */
  grantReadSeq?: number;
  /** Set by a grant: the venue evidence a round needs first, a frame after `after`, or `until` passing. */
  settling?: { readonly after: number; readonly until: number; fresh: boolean };
}

/** Where a run's writes go, and the rule each send must pass first. */
interface WriteTarget {
  readonly name: string;
  readonly exchange: ExchangeLike;
  /** The account and login are still the ones the run started for. */
  readonly current: () => boolean;
  readonly mayWrite: () => boolean;
  /**
   * What a check with no answer does to its stops (TEAL-1054). A round's wait for the next read. One moved for the
   * trader's own opening goes: that order was admitted on settings already judged current and is never refused for it.
   */
  readonly unanswered: 'wait' | 'send';
  readonly noteAction: (text: string) => void;
}

export interface AutoStopAccountStatus {
  readonly account: string;
  readonly standing: LeaseStanding;
  /** What Auto SL waits for here, only while this process maintains the account. */
  readonly waits: readonly DatedWait[];
  /** There may be more waits: the position list is not whole and current, or the waits could not be read. */
  readonly unknown?: 'positions' | 'unreadable';
  readonly lastAction?: { readonly text: string; readonly at: number };
}

export interface AutoStopDriver {
  start(): void;
  stop(): void;
  /** Re-read accounts and settings now. */
  sync(): void;
  status(): { readonly available: boolean; readonly accounts: readonly AutoStopAccountStatus[] };
  /**
   * The crate's `active` for the order's side: Auto SL governs it here. True too while Auto SL is on and its
   * maintainer has not started: the send waits for it, and refuses with the cause if it does not start.
   */
  active(exchange: ExchangeLike, account: string, symbol: string, side: AutoStopSide): boolean;
  /**
   * The pre-entry tighten for an opening, then the crate's admission under this process's Auto SL state. It runs on
   * the device that sends the order whatever its lease standing (TEAL-648, as web); only rounds need the lease.
   */
  tightenThenAdmit<R>(request: CliAutoStopAdmitRequest<R>): Promise<R>;
  noteOwnEntry(exchange: ExchangeLike, account: string, answer: CliAutoStopEntryAnswer): void;
  takeFullSlot(
    exchange: ExchangeLike,
    account: string,
    symbol: string,
    side: AutoStopSide,
    edited?: readonly string[],
  ): CliTraderFullStopHandoff;
  fullSlotRefusal(exchange: ExchangeLike, account: string, symbol: string, side: AutoStopSide): string | undefined;
  restoreFullSlot(exchange: ExchangeLike, account: string, ids: readonly string[]): void;
  algoStart(
    exchange: ExchangeLike,
    account: string,
    input: CliGateBase & { readonly input: CliAlgoStartInput; readonly sendId: string },
  ): CliAlgoStartOutcome;
  /** Resolves once every queued pass has finished (tests). */
  idle(): Promise<void>;
}

const unref = <T>(timer: T): T => {
  (timer as { unref?: () => void }).unref?.();
  return timer;
};

/** Runs `work` every `ms`, each run arming the next; returns the stop. */
const every = (ms: number, work: () => void): (() => void) => {
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const arm = (): void => {
    timer = unref(
      setTimeout(() => {
        try {
          work();
        } finally {
          if (!stopped) arm();
        }
      }, ms),
    );
  };
  arm();
  return () => {
    stopped = true;
    clearTimeout(timer);
  };
};

const errorMessage = (error: unknown): string => (error instanceof Error ? error.message : String(error));

/** Only a definitive engine outcome says a failed write did nothing; anything else may have landed. */
export const mayHaveTakenEffect = (error: unknown): boolean => {
  const outcome = typeof error === 'object' && error !== null ? (error as { outcome?: unknown }).outcome : undefined;
  return outcome !== 'notSent' && outcome !== 'rejected';
};

interface WaitsRead {
  readonly waits: AutoStopWait[];
  readonly unknown?: AutoStopAccountStatus['unknown'];
  /** Why the crate could not answer, in plain words. */
  readonly problem?: string;
  /** The crate answered. */
  readonly read?: true;
}

const isSideWait = (wait: AutoStopWait): wait is AutoStopWait & AutoStopSideWait => wait.symbol !== undefined;
/** A wait nothing current answers for: its stop is no longer known to rest. */
const doubted = (wait: AutoStopWait): AutoStopWait => (wait.stop === 'resting' ? { ...wait, stop: 'unproven' } : wait);

/** A trap in the engine throws `RuntimeError`; everything else is data it could not take. */
const waitProblemOf = (error: unknown): string =>
  error instanceof Error && error.name === 'RuntimeError'
    ? 'its engine stopped working'
    : "it could not read the account's data";

type StoreOf = NonNullable<ExchangeLike['store']>;

/** Every open position is in the list as it is now. */
const positionsProven = (store: StoreOf): boolean =>
  store.loaded?.positions === true && store.loaded.positionsComplete === true && store.loaded.positionsStale !== true;

/** The account's positions and orders are loaded: a round never plans from a book still loading. */
const bookLoaded = (store: StoreOf): boolean => store.loaded?.positions === true && store.loaded?.orders === true;

/**
 * A frame that observed the account itself, not just its prices: the private stream up and the book loaded. Only one
 * of these ends a takeover's settle early; a ticker on a dead private stream says nothing about the previous
 * holder's last write.
 */
const accountObserved = (store: StoreOf): boolean =>
  store.socketHealth?.privateInitialized === true && store.socketHealth.privateHealthy === true && bookLoaded(store);

const privateLive = (store: StoreOf): boolean =>
  store.socketHealth?.privateInitialized !== false && store.socketHealth?.privateHealthy !== false;

/**
 * Complete position lists seen per exchange. One counts when a new table arrives already proven complete, as web tells
 * tables apart; a store that does not number its tables never counts one.
 */
const completeLists = new WeakMap<ExchangeLike, { table: number | undefined; count: number }>();
const completeListsOf = (exchange: ExchangeLike): number => {
  const table = exchange.store?.observationIds?.positions;
  const seen = completeLists.get(exchange) ?? { table: undefined, count: 0 };
  const isNew = table !== undefined && table !== seen.table && exchange.store?.loaded?.positionsComplete === true;
  return seen.count + (isNew ? 1 : 0);
};
const noteCompleteList = (exchange: ExchangeLike): void => {
  completeLists.set(exchange, {
    count: completeListsOf(exchange),
    table: exchange.store?.observationIds?.positions,
  });
};

/** The symbols `account` has an excluded side on, in an exclusions record. */
const excludedSymbolsOf = (excluded: unknown, account: string): string[] =>
  Object.keys(isPlainRecord(own(excluded, account)) ? (own(excluded, account) as object) : {});

/** Symbols a call may visit: an open position or a working order, and any the caller names. */
const symbolsOf = (exchange: ExchangeLike, extra: readonly string[]): string[] => {
  const store = exchange.store ?? {};
  const symbols = new Set<string>(extra);
  for (const p of store.positions ?? []) if (p.contracts !== 0) symbols.add(p.symbol);
  for (const o of store.orders ?? []) symbols.add(o.symbol);
  return [...symbols];
};

/** The account's rows and what is known of them, without any symbol's book. */
const accountRowsOf = (exchange: ExchangeLike) => {
  const store = exchange.store ?? {};
  const orders = store.orders ?? [];
  const readAt = store.ordersReadCover?.('');
  return {
    exchangeName: exchange.name,
    orders,
    positions: store.positions ?? [],
    positionsLoaded: store.loaded?.positions === true,
    positionsComplete: store.loaded?.positionsComplete === true,
    positionsUndated: completeListsOf(exchange),
    balanceLoaded: store.loaded?.balance !== false,
    privateLive: privateLive(store),
    ordersLoaded: store.loaded?.orders !== false,
    ordersRead: store.loaded?.orders === true,
    ordersStale: store.loaded?.ordersStale === true,
    positionsStale: store.loaded?.positionsStale === true,
    ...(readAt !== undefined ? { accountOrdersReadAt: readAt } : {}),
    nativeRemaining: nativeRemainingOf(orders),
  };
};

/** The account's store as the crate reads it: the rows, and what each symbol it may visit shows. Only reads. */
export const storeViewOf = (
  account: string,
  exchange: ExchangeLike,
  plannedStops: EnforcedRiskPlannedStops | undefined,
  extra: readonly string[] = [],
): AutoStopStoreView => {
  const store = exchange.store ?? {};
  const trades: Record<string, ReturnType<typeof cliTradeSpec>> = {};
  const sentBrackets: Record<string, { long?: number; short?: number }> = {};
  const chases: ReturnType<typeof runningCliChases> = [];
  const twaps: ReturnType<typeof runningCliTwaps> = [];
  for (const symbol of symbolsOf(exchange, extra)) {
    const market = store.markets?.find((m) => m.symbol === symbol);
    if (!market) continue;
    try {
      trades[symbol] = cliTradeSpec(exchange, market);
    } catch {
      continue;
    }
    sentBrackets[symbol] = sentBracketsOf(account, symbol);
    chases.push(...runningCliChases(exchange, symbol));
    twaps.push(...runningCliTwaps(exchange, symbol));
  }
  return {
    ...accountRowsOf(exchange),
    trades,
    ...(plannedStops ? { plannedStops } : {}),
    sentBrackets,
    ledger: cliLedgerOf(account),
    unprovenFills: symbolsWithUnprovenFills(account, exchange),
    chases,
    twaps,
  };
};

/** The view a run works on. What the store proves now is settled first, so a later move cannot unprove it. */
const runViewOf: typeof storeViewOf = (account, exchange, plannedStops, extra) => {
  noteCompleteList(exchange);
  unprovenCliFills(account, exchange);
  return storeViewOf(account, exchange, plannedStops, extra);
};

type AutoStopWrite = Exclude<AutoStopAction, { readonly kind: 'pause' | 'readOrders' | 'readPosition' }>;

const describe = (action: AutoStopWrite): string => {
  switch (action.kind) {
    case 'placeStop':
      return `placed a stop on ${action.symbol} at ${action.price}`;
    case 'amend':
      return `moved a stop on ${action.order.symbol}${action.price !== undefined ? ` to ${action.price}` : ''}`;
    case 'cancel':
      return `cancelled ${action.orders.length} extra stop${action.orders.length === 1 ? '' : 's'}`;
  }
};

type PositionsRead = Awaited<ReturnType<NonNullable<ExchangeLike['readPositions']>>>;
/** One side of a fresh positions read; undefined where no answer came in time, or a malformed one: it says nothing. */
const sidePositionIn = (
  read: PositionsRead | undefined,
  symbol: string,
  side: string,
): 'flat' | 'open' | 'unlisted' | undefined => {
  if (!Array.isArray(read?.open) || !Array.isArray(read.skipped)) return undefined;
  if (read.skipped.includes(symbol)) return 'unlisted';
  return read.open.some((p) => p.symbol === symbol && p.side === side && p.contracts !== 0) ? 'open' : 'flat';
};

type SendStep = Extract<AutoStopStep, { readonly send: AutoStopAction }>;
type FinishedStep = Extract<AutoStopStep, { readonly finished: true }>;
const isWait = (step: AutoStopStep): step is { readonly wait: number } => 'wait' in step;

export const createAutoStopDriver = (env: AutoStopDriverEnv): AutoStopDriver => {
  const now = env.now ?? Date.now;
  const tracked = new Map<string, Tracked>();
  const warned = new Map<string, string>();
  /** Every round the crate asked for later, by kind and side: none of the kinds replaces another's. */
  const timers = new Map<
    string,
    { readonly account: string; readonly at: number; readonly timer: ReturnType<typeof setTimeout> }
  >();
  let core: AutoStopCore | undefined;
  let coreSettingsKey = '';
  /** Bumped whenever the core is retired: work queued under an older one must not admit. */
  let generation = 0;
  let unavailableWarned = false;
  /** Why the last attempt to start a core failed; undefined while its engine loads and once one runs. */
  let startProblem: string | undefined;
  let chain: Promise<void> = Promise.resolve();
  /** Rounds and tightens in progress: their freezes are not captured yet, so no read may reset the core's record. */
  let runningWork = 0;
  let stopSync: (() => void) | undefined;
  let stopSafetyRounds: (() => void) | undefined;
  let running = false;
  let plannedStops: EnforcedRiskPlannedStops | undefined;
  /** Every grant and loss takes the next number, across instances: a replaced account never reuses an old grant's. */
  let grantSeq = 0;

  /** The causes said of waits that could not be read, by account, until a read of them works again. */
  const waitProblems = new Map<string, Set<string>>();
  const noteWaitProblem = (name: string, cause: string): void => {
    const said = waitProblems.get(name) ?? new Set();
    if (said.has(cause)) return;
    waitProblems.set(name, said.add(cause));
    env.warn(`Auto SL can't tell what it is waiting for on ${name}: ${cause}. Check that your positions have a stop.`);
  };

  /** What Auto SL waits for on the account in its store as it is now. Only reads: `autosl status` asks too. */
  const readWaits = (name: string): WaitsRead => {
    const held = waits.held(name);
    const entry = tracked.get(name);
    if (!entry || !core) return { waits: held.map(doubted), unknown: 'unreadable' };
    const { exchange } = entry.account;
    const store = exchange.store ?? {};
    const loading = !bookLoaded(store);
    const account: AutoStopWait[] = loading ? [{ reason: 'accountLoading', stop: 'notSeen' }] : [];
    const sides = held.filter(isSideWait);
    const shown = (wait: AutoStopSideWait) =>
      store.positions?.some((p) => p.symbol === wait.symbol && p.side === wait.side) === true;
    // a list that is not whole and current proves no position gone, so a wait it does not show stays
    const kept = loading ? sides : positionsProven(store) ? [] : sides.filter((wait) => !shown(wait));
    if (loading && kept.length === 0) return { waits: account };
    try {
      const symbols = kept.map(({ symbol }) => symbol);
      const view = storeViewOf(name, exchange, plannedStops, symbols);
      const run = { account: name, owner: env.owner(), lifetime: env.lifetime() };
      const answered = core.waits?.({ ...run, view, now: now(), kept }) ?? [];
      // no other position is judged from a book still loading
      const waiting = answered.filter((wait) => !loading || symbols.includes(wait.symbol));
      const named = waiting.map((wait) => {
        const market = store.markets?.find((m) => m.symbol === wait.symbol);
        const currency = wait.reason === 'balanceUnread' ? getMarginCurrency(market) : '';
        return { ...wait, ...(currency ? { currency } : {}) };
      });
      const unknown = !loading && !positionsProven(store) ? 'positions' : undefined;
      return { waits: [...account, ...named], read: true, ...(unknown ? { unknown } : {}) };
    } catch (error) {
      return { waits: [...account, ...sides.map(doubted)], unknown: 'unreadable', problem: waitProblemOf(error) };
    }
  };
  const waits = createAutoStopWaits({
    now,
    warn: env.warn,
    info: (text) => env.info?.(text),
    look: (name) => readWaits(name).waits,
  });
  const noteWaits = (name: string): void => {
    if (!tracked.has(name)) return;
    const { waits: waiting, problem, read } = readWaits(name);
    if (problem) noteWaitProblem(name, problem);
    else if (read) waitProblems.delete(name);
    waits.update(name, waiting);
  };
  const waitStatusOf = (name: string): Pick<AutoStopAccountStatus, 'waits' | 'unknown'> => {
    if (env.leases.standing(name) !== 'holder') return { waits: [] };
    const { waits: waiting, unknown } = readWaits(name);
    return { waits: waits.list(name, waiting), ...(unknown ? { unknown } : {}) };
  };

  /** Simulation mode is on (an unreadable flag counts as on): nothing may reach the venue. */
  const simulating = (): boolean => {
    try {
      return env.simulating?.() === true;
    } catch {
      return true;
    }
  };

  /** The crate's settings, or null while Auto SL is not on for this user. */
  const autoStopOn = (): AutoStopSettingsRead | null => {
    let read: AutoStopSettingsRead | null;
    try {
      read = env.readSettings();
    } catch {
      return null;
    }
    plannedStops = read?.plannedStops;
    return read && read.settings.enabled === true && read.settings.autoStopLoss === true ? read : null;
  };

  /**
   * The frozen max loss sides this process changed and the server has not confirmed (TEAL-726), one per
   * account/symbol/side, latest wins. A round's change carries the grant it ran under and is dropped, never sent, once
   * that grant ended; a pre-entry tighten's carries `send` (the sending device writes whatever its standing). An
   * acknowledged change is kept until a settings read sent after the acknowledgement has landed.
   */
  const frozenChanges = new Map<string, FrozenSideChange>();
  /**
   * Every change built on a write still out, by that write: its outcome rebases each of them, the queued one and any
   * dropped since that a running run still holds.
   */
  const builtOnWrite = new Map<FrozenSideChange, Set<FrozenSideChange>>();
  const noteBuiltOn = (change: FrozenSideChange) => {
    if (!change.builtOn) return;
    const dependents = builtOnWrite.get(change.builtOn) ?? new Set<FrozenSideChange>();
    dependents.add(change);
    builtOnWrite.set(change.builtOn, dependents);
  };
  /**
   * Excluded sides the crate saw flat and forgot (TEAL-600), each scoped to the critical revision of the read it was
   * seen under. Until the server's record drops the side, each read at that revision is applied without it; a read at
   * another revision (an off/on cycle may have excluded a new trade there) drops the mark and decides. The forget is
   * also written back (`persistExcludedForget`), so the next holder does not inherit the exclusion.
   */
  const forgottenExclusions = new Map<string, ForgottenMark>();

  const excludedFor = (stored: unknown, revision: number | undefined): unknown => {
    if (!isPlainRecord(stored) || forgottenExclusions.size === 0) return stored;
    const merged = structuredClone(stored);
    for (const [key, mark] of [...forgottenExclusions]) {
      const [account, symbol, side] = JSON.parse(key) as [string, string, string];
      if (mark.revision !== revision || sideOf(merged, account, symbol, side) !== true) {
        forgottenExclusions.delete(key);
        continue;
      }
      setFrozenSide(merged, account, symbol, side, null);
    }
    return merged;
  };

  const captureForgottenExclusions = (before: unknown, after: unknown, revision: number | undefined) => {
    if (!isPlainRecord(before)) return;
    for (const [account, symbols] of Object.entries(before))
      for (const [symbol, sides] of Object.entries(isPlainRecord(symbols) ? symbols : {}))
        for (const side of ['long', 'short'])
          if (isPlainRecord(sides) && sides[side] === true) {
            const key = frozenKey(account, symbol, side);
            if (sideOf(after, account, symbol, side) !== true && !forgottenExclusions.has(key))
              forgottenExclusions.set(key, { revision, state: 'pending' });
          }
  };

  let forgetSending = false;
  let forgetWarned = false;
  /** One forget write at a time, one revision per write; a failed one is tried again after the next round. */
  const flushForgets = (): void => {
    if (forgetSending || !env.sessionCurrent()) return;
    const batch: { key: string; mark: ForgottenMark; side: ExcludedSide }[] = [];
    let revision: number | undefined;
    let size = 0;
    for (const [key, mark] of forgottenExclusions) {
      // a mark read without a revision cannot be written conditionally: it stays local
      if (mark.state !== 'pending' || mark.revision === undefined) continue;
      revision ??= mark.revision;
      if (mark.revision !== revision) continue;
      const cost = utf8Bytes(key) + 1;
      if (batch.length > 0 && size + cost > FORGET_BATCH_BYTES) break;
      size += cost;
      batch.push({ key, mark, side: JSON.parse(key) as ExcludedSide });
    }
    if (revision === undefined || batch.length === 0) return;
    const base = revision;
    for (const { mark } of batch) mark.state = 'sending';
    forgetSending = true;
    let next = false;
    env
      .persistExcludedForget(
        batch.map(({ side }) => side),
        base,
      )
      .then(
        (outcome) => {
          forgetWarned = false;
          next = true;
          // the revision moved: every mark read at it goes, and the next read decides
          if (outcome === 'moved') {
            for (const [key, mark] of [...forgottenExclusions])
              if (mark.revision === base) forgottenExclusions.delete(key);
            // the core still holds its own forget: the next sync applies the read again
            coreSettingsKey = '';
          } else for (const { key, mark } of batch) if (forgottenExclusions.get(key) === mark) mark.state = 'sent';
          if (outcome === 'refused')
            env.warn('Auto stop loss could not save an exclusion it saw closed: the server refused it');
          env.requestSettingsRead();
        },
        (error: unknown) => {
          for (const { key, mark } of batch) if (forgottenExclusions.get(key) === mark) mark.state = 'pending';
          if (forgetWarned) return;
          forgetWarned = true;
          env.warn(`Auto stop loss could not save an exclusion it saw closed: ${errorMessage(error)}`);
        },
      )
      .finally(() => {
        forgetSending = false;
        if (next) flushForgets();
      });
  };
  let frozenSending: Promise<void> | undefined;
  let frozenWarned = false;

  /**
   * A change the store already decides: its write named a base the read's counter has passed (it landed, or it will
   * conflict), or it was built on such a write the read does not show (one the read shows is confirmed, and a change
   * built on it stands).
   */
  const superseded = (
    change: FrozenSideChange,
    read: { readonly frozen: unknown; readonly revision: number },
  ): boolean =>
    (change.sent === true && change.sentBase !== undefined && read.revision > change.sentBase) ||
    (change.builtOn !== undefined &&
      superseded(change.builtOn, read) &&
      canonical(sideOf(read.frozen, change.account, change.symbol, change.side) ?? null) !==
        canonical(change.builtOn.record ?? null));

  /** The server's record with this process's unconfirmed sides over it, side by side: nothing else is overwritten. */
  const frozenFor = (stored: unknown, revision = 0): unknown => {
    const readSeq = env.settingsReadSeq();
    const merged = isPlainRecord(stored) ? structuredClone(stored) : {};
    for (const [key, change] of frozenChanges) {
      if (change.ackedUntilSeq !== undefined && readSeq >= change.ackedUntilSeq) {
        frozenChanges.delete(key);
        continue;
      }
      // a newer read shows another device moved the side: the read decides, and no admission prices over it
      if (!change.sent && change.ackedUntilSeq === undefined && movedSince(change, { frozen: stored, revision })) {
        frozenChanges.delete(key);
        continue;
      }
      // the read shows the side as the server keeps it after that write: never price over it
      if (superseded(change, { frozen: stored, revision })) continue;
      setFrozenSide(merged, change.account, change.symbol, change.side, change.record);
    }
    return merged;
  };

  /**
   * What a run's `before` was taken over: the read, and each change then laid over it (none a read already decided).
   * Taken when `before` is: a change may be sent, answered or dropped while the run goes on.
   */
  const frozenRunStart = (read: { readonly frozen: unknown; readonly revision: number }) => {
    const under = new Map<string, FrozenSideChange>();
    for (const [key, change] of frozenChanges) if (!superseded(change, read)) under.set(key, change);
    return { revision: read.revision, under };
  };

  /** Records the sides a run changed, comparing the core's record before and after it. */
  const captureFrozen = (
    before: unknown,
    start: ReturnType<typeof frozenRunStart>,
    after: unknown,
    grant: number | 'send',
    entry?: Tracked,
  ) => {
    const changed = frozenChange(before, after);
    if (!changed) return;
    for (const [account, symbols] of Object.entries(changed)) {
      // a round speaks for its own account only: a trade another one saw end is that one's round's to save
      if (entry && account !== entry.account.name) continue;
      for (const [symbol, sides] of Object.entries(symbols as Record<string, Record<string, unknown>>)) {
        for (const [side, record] of Object.entries(sides)) {
          const key = frozenKey(account, symbol, side);
          // the change the run started over, as it stands now: acknowledged, still out, or unsent or dropped since
          const existing = start.under.get(key);
          const provenance: Pick<FrozenSideChange, 'changedFrom' | 'overRevision' | 'builtOn'> =
            existing === undefined
              ? { changedFrom: sideOf(before, account, symbol, side) ?? null, overRevision: start.revision }
              : existing.ackedUntilSeq !== undefined
                ? { changedFrom: existing.record, overRevision: existing.landedRevision }
                : // out on the wire: its outcome settles where this one starts from
                  existing.inFlight === true
                  ? { changedFrom: existing.record, builtOn: existing }
                  : // unsent, or answered without landing: this one starts where it started
                    {
                      changedFrom: existing.changedFrom,
                      overRevision: existing.overRevision,
                      builtOn: existing.builtOn,
                    };
          const captured: FrozenSideChange = {
            account,
            symbol,
            side,
            record,
            ...provenance,
            grant,
            ...(entry ? { entry } : {}),
          };
          frozenChanges.set(key, captured);
          noteBuiltOn(captured);
        }
      }
    }
  };

  /**
   * A round's change goes only while the grant it ran under is still this process's and adopted, and is dropped once
   * that grant ended. A tighten's waits while the settings are not current or the account is being taken over.
   */
  const frozenSendable = (change: FrozenSideChange): 'send' | 'wait' | 'drop' => {
    const entry = tracked.get(change.account);
    if (change.grant === 'send') return env.settingsCurrent() && entry?.grantReadSeq === undefined ? 'send' : 'wait';
    if (entry === undefined || entry !== change.entry || entry.grants !== change.grant) return 'drop';
    return entry.grantReadSeq === undefined && writable(entry) ? 'send' : 'wait';
  };

  /** This process's last write that the server took: its counter, and the request number it was sent as. */
  let lastFrozenWrite: { readonly seq: number; readonly frozenRevision: number } | undefined;
  /** After a conflict, nothing is written until a read at least this new is installed: only a read decides. */
  let frozenReadBarrier: number | undefined;

  /**
   * The base a write names: the higher of the installed read's counter and this process's last taken write's, until
   * the read after that write is installed. A read sent before the write landed never rewinds it, and a late answer
   * never names a counter a read already passed; every change is checked against the read first (`movedSince`).
   */
  const frozenBase = (): number => {
    let installed = 0;
    try {
      installed = env.readSettings()?.frozenRevision ?? 0;
    } catch {
      installed = 0;
    }
    if (lastFrozenWrite && lastFrozenWrite.seq >= env.settingsReadSeq())
      return Math.max(installed, lastFrozenWrite.frozenRevision);
    return installed;
  };

  /** The installed read's frozen record and counter, or undefined when it cannot be read. */
  const installedFrozen = (): { readonly frozen: unknown; readonly revision: number } | undefined => {
    try {
      const read = env.readSettings();
      return read ? { frozen: read.frozen, revision: read.frozenRevision ?? 0 } : undefined;
    } catch {
      return undefined;
    }
  };

  const movedSince = (change: FrozenSideChange, installed = installedFrozen()): boolean => {
    if (change.overRevision === undefined || !installed || installed.revision <= change.overRevision) return false;
    const stored = installed.frozen;
    return (
      canonical(sideOf(stored, change.account, change.symbol, change.side) ?? null) !==
      canonical(change.changedFrom ?? null)
    );
  };

  /** One write at a time; changes made while it is out are sent after it settles, never dropped. */
  const flushFrozen = (): void => {
    if (frozenSending || !env.sessionCurrent()) return;
    if (frozenReadBarrier !== undefined && env.settingsReadSeq() < frozenReadBarrier) return;
    frozenReadBarrier = undefined;
    const base = frozenBase();
    const batch: [string, FrozenSideChange][] = [];
    for (const [key, change] of frozenChanges) {
      if (change.sent || change.ackedUntilSeq !== undefined) continue;
      // made over a read newer than the base this write would name (its own write's answer came after that read): it
      // waits for the read after that answer, which names a base it was made over
      if (change.overRevision !== undefined && change.overRevision > base) continue;
      // a read newer than the change shows its side moved (another device, or this change's own failed write that
      // landed after all): the read decides, and the change never goes over it
      if (movedSince(change)) {
        frozenChanges.delete(key);
        continue;
      }
      const sendable = frozenSendable(change);
      if (sendable === 'drop') frozenChanges.delete(key);
      if (sendable !== 'send') continue;
      batch.push([key, change]);
    }
    if (batch.length === 0) return;
    // one write stays well under the route's 64 KiB; what does not fit goes in the next one
    const body = emptyRecord();
    let size = 0;
    let taken = 0;
    for (const [, change] of batch) {
      // UTF-8 bytes of the side nested on its own: never less than what it adds to the body
      const nest = (value: unknown) => ({ [change.account]: { [change.symbol]: { [change.side]: value ?? null } } });
      const cost = utf8Bytes(JSON.stringify(nest(change.record)));
      if (taken > 0 && size + cost > FROZEN_BATCH_BYTES) break;
      size += cost;
      taken++;
      change.sent = true;
      change.inFlight = true;
      setFrozenSide(body, change.account, change.symbol, change.side, change.record, true);
    }
    batch.length = taken;
    const settled = (outcome: FrozenWriteOutcome | 'refused' | 'failed') => {
      // a read sent after the write saw it: until one is installed, a stored change stays over the stored record
      const readAfter = outcome === 'failed' ? undefined : env.requestSettingsRead();
      if (typeof outcome === 'object') {
        // the record moved since the base: another device wrote, so its counter is not ours to build on
        if (outcome.conflicts.length > 0) frozenReadBarrier = readAfter;
        // its counter stands until the read requested after its answer is installed: a read answered before it landed,
        // however recent its number, may show another device's later write that nothing has checked a change against
        else if (typeof outcome.frozenRevision === 'number' && readAfter !== undefined)
          lastFrozenWrite = { seq: readAfter - 1, frozenRevision: outcome.frozenRevision };
        // taken, but its counter unread: nothing builds on it until the read after it is installed
        else frozenReadBarrier = readAfter;
      }
      // the counter a taken write left; unread, its base: any read past that shows this write or a later one
      const landedAt = (change: FrozenSideChange) =>
        typeof outcome === 'object' && typeof outcome.frozenRevision === 'number'
          ? outcome.frozenRevision
          : change.sentBase;
      const conflicted = new Set(
        typeof outcome === 'object' ? outcome.conflicts.map(([a, sym, side]) => frozenKey(a, sym, side)) : [],
      );
      for (const [key, change] of batch) {
        // a newer change to the side replaced this one while it was out: that one is sent next. Built on this write,
        // it is checked against the read after it once it landed, and starts from where this write started otherwise
        const landed = outcome !== 'failed' && outcome !== 'refused' && !conflicted.has(key);
        // rebased in place, queued or dropped since: a run that started over one still holds it, and builds on it as
        // it now stands
        for (const dependent of builtOnWrite.get(change) ?? []) {
          if (dependent.builtOn !== change) continue;
          if (landed) {
            dependent.overRevision = landedAt(change);
            delete dependent.builtOn;
          } else {
            dependent.changedFrom = change.changedFrom;
            dependent.overRevision = change.overRevision;
            dependent.builtOn = change.builtOn;
            noteBuiltOn(dependent);
          }
        }
        builtOnWrite.delete(change);
        change.inFlight = false;
        // a newer change replaced this one, or the queue dropped it: only its own record of the outcome is kept, for a
        // run that started over it
        const queued = frozenChanges.get(key) === change;
        if (outcome === 'failed') {
          if (queued) change.sent = false;
        }
        // another device changed the side since, or the server will never take it: the read decides
        else if (!landed) {
          if (queued) frozenChanges.delete(key);
        } else {
          change.ackedUntilSeq = readAfter;
          change.landedRevision = landedAt(change);
        }
      }
    };
    for (const [, change] of batch) change.sentBase = base;
    frozenSending = env
      .persistFrozen(body, base)
      .then(
        (outcome) => {
          frozenWarned = false;
          settled(outcome);
          if (outcome === 'refused')
            env.warn('Auto stop loss could not save its frozen max loss: the server refused it');
        },
        (error: unknown) => {
          settled('failed');
          if (frozenWarned) return;
          frozenWarned = true;
          env.warn(`Auto stop loss could not save its frozen max loss: ${errorMessage(error)}`);
        },
      )
      .finally(() => {
        frozenSending = undefined;
        // a failed write waits for the next run; changes queued behind a good one go now
        if (!frozenWarned) flushFrozen();
      });
  };

  /**
   * The ownership changes to send (TEAL-645): which stops are Auto SL's. A stop the venue cannot tag (Bybit's Full
   * slot) is known as Auto SL's only by this record, so a device taking over would otherwise read it as the trader's
   * and never move it. Each change is sent once, in turn: the server merges them as a set, in any order.
   */
  const ownedPending: unknown[] = [];
  let ownedSending = false;
  const captureOwned = () => {
    const record = core?.takeOwnedRecord();
    if (record !== undefined) ownedPending.push(record);
    flushOwned();
  };
  const flushOwned = (): void => {
    if (ownedSending || ownedPending.length === 0 || !env.sessionCurrent()) return;
    const record = ownedPending[0];
    ownedSending = true;
    let sent = false;
    env
      .persistOwned(record)
      .then(
        () => {
          // a retired core cleared the queue meanwhile: a newer head is not this one
          if (ownedPending[0] === record) ownedPending.shift();
          sent = true;
        },
        // kept at the head for the next run
        (error: unknown) => env.warn(`Auto stop loss could not save which stops are its own: ${errorMessage(error)}`),
      )
      .finally(() => {
        ownedSending = false;
        if (sent) flushOwned();
      });
  };

  /**
   * A grant began or ended: no change made before it shapes what the core reads from now on. A round's change under
   * an earlier grant is never sent, and nothing already sent or acknowledged lies over the stored record any more:
   * the read after the grant decides, so a freeze the next holder made in between is the one used. A write still
   * out settles on its own; the server's per-side compare keeps it off a side another device changed.
   */
  const dropStaleFrozen = (account: string) => {
    for (const [key, change] of frozenChanges)
      if (change.account === account && (change.grant !== 'send' || change.sent || change.ackedUntilSeq !== undefined))
        frozenChanges.delete(key);
  };

  /**
   * A grant's read is about to be installed. An unsent change made before the grant stands only while the adopted side
   * is still what it was changed from; otherwise another device changed the side since, and the read decides.
   */
  const reconcileWithTakeover = (account: string, adopted: unknown) => {
    for (const [key, change] of frozenChanges) {
      if (change.account !== account || change.sent || change.ackedUntilSeq !== undefined) continue;
      if (
        canonical(sideOf(adopted, account, change.symbol, change.side) ?? null) !==
        canonical(change.changedFrom ?? null)
      )
        frozenChanges.delete(key);
    }
  };

  /** The account's instance was replaced: none of the old instance's unsent changes may reach the new one's record. */
  const dropUnsentFrozen = (account: string) => {
    for (const [key, change] of frozenChanges)
      if (change.account === account && !change.sent && change.ackedUntilSeq === undefined) frozenChanges.delete(key);
  };

  const ensureCore = (read: AutoStopSettingsRead, entering = false): AutoStopCore | undefined => {
    const shared = { mode: read.settings, owned: read.owned, excluded: excludedFor(read.excluded, read.revision) };
    const key = JSON.stringify(shared);
    if (core) {
      // a run in progress applies the record at its start; one between runs follows the latest read
      const frozen = runningWork === 0 || entering ? frozenFor(read.frozen, read.frozenRevision ?? 0) : undefined;
      if (frozen !== undefined && JSON.stringify(frozen) !== JSON.stringify(core.frozen()))
        core.setSettings({ ...shared, frozen });
      else if (key !== coreSettingsKey) core.setSettings(shared);
      coreSettingsKey = key;
      return core;
    }
    const settings: AutoStopCoreSettings = { ...shared, frozen: read.frozen ?? null };
    let created: AutoStopCore | 'loading' | undefined;
    try {
      created = env.createCore(settings);
    } catch (error) {
      startProblem = errorMessage(error);
      if (!unavailableWarned) env.warn(`Auto stop loss could not start in this CLI: ${startProblem}`);
      unavailableWarned = true;
      return undefined;
    }
    if (created === 'loading') return undefined;
    core = created;
    startProblem = core ? undefined : 'this CLI version has no Auto SL engine';
    if (core) coreSettingsKey = key;
    else if (!unavailableWarned) {
      unavailableWarned = true;
      env.warn('Auto stop loss is on, but this CLI version cannot maintain it. Your other devices still do.');
    }
    return core;
  };

  const retireCore = (): void => {
    generation++;
    try {
      core?.free();
    } catch {
      // already freed
    }
    core = undefined;
    coreSettingsKey = '';
    // a new core starts from the server's record; a change of the retired one may belong to another login
    frozenChanges.clear();
    lastFrozenWrite = undefined;
    frozenReadBarrier = undefined;
    forgottenExclusions.clear();
    ownedPending.length = 0;
  };

  const enqueue = <T>(work: () => Promise<T>): Promise<T> => {
    const run = chain.then(async () => {
      runningWork++;
      try {
        return await work();
      } finally {
        runningWork--;
      }
    });
    chain = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  };

  /** A round may write for the account: it is still maintained here, holds a live grant, on current settings. */
  const writable = (entry: Tracked): boolean =>
    running &&
    !simulating() &&
    tracked.get(entry.account.name) === entry &&
    env.sessionCurrent() &&
    env.settingsCurrent() &&
    env.leases.standing(entry.account.name) === 'holder';

  /** The auto stop's client order id: the venue's own minted id with the crate's auto stop tag, else none. */
  const autoStopClientOrderId = (exchange: ExchangeLike, opts: PlaceOrderOpts): string | undefined => {
    const mint = (exchange as { mintClientOrderId?: (opts: PlaceOrderOpts) => string | undefined }).mintClientOrderId;
    if (typeof mint !== 'function') return undefined;
    try {
      const minted = mint.call(exchange, opts);
      if (!minted) return undefined;
      const tagged = callEnforcedRisk<string | null>('tagAutoStopClientOrderId', { minted });
      return typeof tagged === 'string' ? tagged : undefined;
    } catch {
      return undefined;
    }
  };

  /** Whether the store came to hold a read of the symbol's orders sent after this ask. */
  const readOrdersAgain = async (target: WriteTarget, symbol: string): Promise<boolean> => {
    const { exchange } = target;
    if (!exchange.requestOrdersRead || typeof exchange.store?.hasOrdersReadCover !== 'function') return false;
    const until = performance.now() + ORDERS_READ_WAIT_MS;
    const tokens: string[] = [];
    let askedAt = -Infinity;
    let refused = false;
    while (target.current()) {
      exchange.syncAccountState?.();
      if (tokens.some((token) => exchange.store?.hasOrdersReadCover?.(symbol, token))) return true;
      if (refused || performance.now() >= until) return false;
      // a row change during a read's flight leaves it unproven: ask again
      if (performance.now() - askedAt >= ORDERS_REASK_MS) {
        askedAt = performance.now();
        exchange.requestOrdersRead([symbol]).then(
          (token) => tokens.push(token),
          () => (refused = true),
        );
      }
      await sleep(ORDERS_READ_POLL_MS);
    }
    return false;
  };

  const execute = async (target: WriteTarget, action: AutoStopAction): Promise<AutoStopSendResult> => {
    const { exchange } = target;
    if (action.kind === 'pause') {
      await sleep(action.delayMs);
      return target.current() ? { kind: 'done', ids: [] } : { kind: 'accountChanged' };
    }
    if (action.kind === 'readOrders') {
      const proven = await readOrdersAgain(target, action.symbol);
      if (!target.current()) return { kind: 'accountChanged' };
      return proven
        ? { kind: 'done', ids: [] }
        : { kind: 'failed', message: 'the open orders could not be read again', mayHaveTakenEffect: false };
    }
    if (action.kind === 'readPosition') {
      const asked = hasFreshPositionsRead(exchange) ? answered(exchange.readPositions!(), READ_LIMIT_MS) : undefined;
      const read = await asked?.catch(() => undefined);
      if (!target.current()) return { kind: 'accountChanged' };
      const position = sidePositionIn(read, action.symbol, action.side);
      if (position === 'flat') return { kind: 'done', ids: [] };
      const message = position === 'open' ? '' : 'nothing says whether the side is flat';
      return { kind: 'failed', message, mayHaveTakenEffect: false };
    }
    try {
      let ids: string[] = [];
      if (action.kind === 'placeStop') {
        if (!exchange.placeOrder)
          throw Object.assign(new Error('this account cannot place orders'), { outcome: 'notSent' });
        const opts: PlaceOrderOpts = {
          symbol: action.symbol,
          side: action.side,
          type: OrderType.StopLoss,
          price: action.price,
          triggerPrice: action.price,
          amount: action.amount,
          reduceOnly: true,
          timeInForce: OrderTimeInForce.GoodTillCancel,
          ...(action.slTriggerType ? { slTriggerType: action.slTriggerType } : {}),
        };
        const clientOrderId = action.clientOrderId ?? autoStopClientOrderId(exchange, opts);
        ids = await exchange.placeOrder(
          asAutoStopSend(clientOrderId !== undefined ? { ...opts, clientOrderId } : opts),
        );
      } else if (action.kind === 'amend') {
        if (!exchange.updateOrder)
          throw Object.assign(new Error('this account cannot amend orders'), { outcome: 'notSent' });
        const update = action.price !== undefined ? { price: action.price } : { amount: action.amount ?? 0 };
        ids = await exchange.updateOrder({ order: action.order, update });
      } else {
        if (!exchange.cancelOrders)
          throw Object.assign(new Error('this account cannot cancel orders'), { outcome: 'notSent' });
        await exchange.cancelOrders([...action.orders] as Order[]);
      }
      target.noteAction(describe(action));
      if (!target.current()) return { kind: 'accountChanged' };
      return { kind: 'done', ids };
    } catch (error) {
      if (!target.current()) return { kind: 'accountChanged' };
      target.noteAction(`${describe(action)}: failed (${errorMessage(error)})`);
      const { venueCode, protection } = (error ?? {}) as { venueCode?: unknown; protection?: unknown };
      return {
        kind: 'failed',
        message: errorMessage(error),
        mayHaveTakenEffect: mayHaveTakenEffect(error),
        ...(typeof venueCode === 'string' ? { venueCode } : {}),
        ...(protection === 'unprotected' ? { unprotected: true } : {}),
      };
    }
  };

  /**
   * A round's target: the tracked account, writable only while this process holds the grant the round started
   * under. A lease lost and taken back mid-round is a new grant: the old round sends nothing more.
   */
  const roundTarget = (entry: Tracked): WriteTarget => {
    const grant = entry.grants;
    return {
      name: entry.account.name,
      exchange: entry.account.exchange,
      current: () => running && tracked.get(entry.account.name) === entry && env.sessionCurrent(),
      mayWrite: () => writable(entry) && entry.grants === grant,
      unanswered: 'wait',
      noteAction: (text) => (entry.lastAction = { text, at: now() }),
    };
  };

  const accountOf = (event: { readonly k: string; readonly account?: string }): string | undefined =>
    event.account ?? event.k.split('\u0000')[1];
  const timerKey = (kind: string, k: string) => `${kind}\u0000${k}`;
  const cancelTimer = (key: string): void => {
    clearTimeout(timers.get(key)?.timer);
    timers.delete(key);
  };
  /** The event's round, at the earliest time asked for: a later ask never puts it off. */
  const roundAfter = (
    event: { readonly kind: string; readonly k: string; readonly account?: string },
    delayMs: number,
  ): void => {
    const account = accountOf(event);
    if (!account) return;
    const key = timerKey(event.kind, event.k);
    const delay = Math.max(delayMs, 0);
    const at = now() + delay;
    if ((timers.get(key)?.at ?? Infinity) <= at) return;
    cancelTimer(key);
    const timer = unref(
      setTimeout(() => {
        timers.delete(key);
        scheduleRound(account, 0);
      }, delay),
    );
    timers.set(key, { account, at, timer });
  };
  const sleep = (ms: number) => new Promise<void>((resolve) => unref(setTimeout(resolve, Math.max(ms, 0))));

  const drainEvents = (): void => {
    if (!core) return;
    let events: AutoStopEvent[];
    try {
      events = core.takeEvents();
    } catch {
      return;
    }
    for (const event of events) {
      switch (event.kind) {
        case 'warn':
        case 'nearLiquidation': {
          const key = `${event.kind}\u0000${event.m}`;
          const text = event.message.text;
          if (warned.get(key) === text) break;
          warned.set(key, text);
          env.warn(text);
          break;
        }
        case 'clearWarning':
          warned.delete(`warn\u0000${event.m}`);
          warned.delete(`nearLiquidation\u0000${event.m}`);
          break;
        case 'recheckAfter':
          roundAfter(event, event.delayMs + RECHECK_PAD_MS);
          break;
        case 'checkPastLossAfter':
        case 'retryAfter':
          roundAfter(event, event.delayMs);
          break;
        case 'cancelRetry':
          cancelTimer(timerKey('retryAfter', event.k));
          break;
        case 'cancelPastLossCheck':
          cancelTimer(timerKey('checkPastLossAfter', event.k));
          break;
        case 'passAgain': {
          const account = accountOf(event);
          if (account) scheduleRound(account, 0);
          break;
        }
      }
    }
  };

  /** Told once per account until one of its stops goes out again. */
  const stopsHeldWarned = new Set<string>();
  const stopsHeld = (name: string): void => {
    scheduleRound(name, STOPS_HELD_RETRY_MS);
    if (!autoStopOn() || stopsHeldWarned.has(name)) return;
    stopsHeldWarned.add(name);
    env.warn(
      `Auto stop loss places and moves no stop on ${name} for now: it could not check that it is still on (${env.settingsProblem?.() ?? 'the server did not answer'}). Stops already placed stay.`,
    );
  };

  /**
   * Runs one crate run (a round or a tighten) from its first step to the end. Before every send the target's write
   * rule is checked again (a round's: a live lease grant); once it fails every later send is answered
   * `accountChanged` without being executed, so the run ends and nothing more reaches the venue. A run is always
   * driven to its end: the crate holds one run at a time.
   */
  const drive = async (
    target: WriteTarget,
    first: AutoStopStep,
    extra: readonly string[],
  ): Promise<FinishedStep & { truncated?: true }> => {
    const { name, exchange } = target;
    let step = first;
    let aborted = 0;
    for (let steps = 0; !('finished' in step); steps++) {
      drainEvents();
      if (!core || steps > MAX_RUN_STEPS || aborted > MAX_ABORT_ANSWERS) {
        if (!core) return { finished: true, truncated: true };
        env.warn(`Auto stop loss stopped checking ${name}: its run did not finish.`);
        // the crate still holds the run: a fresh maintainer starts from the next sync
        retireCore();
        return { finished: true, truncated: true };
      }
      let result: AutoStopSendResult;
      if (isWait(step)) {
        await sleep(step.wait);
        result = { kind: 'poll' };
      } else {
        const { send } = step as SendStep;
        const setsStop = send.kind === 'placeStop' || send.kind === 'amend';
        if (aborted === 0 && !env.settingsConfirmed() && target.mayWrite()) {
          // a stop waits for the read; an orders read before it runs beside it
          if (setsStop) await env.confirmSettings();
          else void env.confirmSettings();
        }
        const unconfirmed = target.unanswered === 'wait' && setsStop && !env.settingsConfirmed();
        if (aborted === 0 && setsStop && target.mayWrite()) {
          if (unconfirmed) stopsHeld(name);
          else stopsHeldWarned.delete(name);
        }
        if (aborted > 0 || simulating() || !target.mayWrite() || unconfirmed || (setsStop && !autoStopOn())) {
          // checked immediately before every place, amend and cancel: simulation turned on stops queued work too
          aborted++;
          result = { kind: 'accountChanged' };
        } else {
          result = await execute(target, send);
          if (result.kind === 'accountChanged') aborted++;
        }
      }
      if (!core) return { finished: true, truncated: true };
      step = core.resolve({
        result,
        view: runViewOf(name, exchange, plannedStops, extra),
        now: now(),
        settingsCurrent: env.settingsCurrent(),
      });
    }
    drainEvents();
    return step;
  };

  const runRound = async (name: string): Promise<void> => {
    const entry = tracked.get(name);
    if (!entry || !core || !writable(entry)) return;
    // a device taking the lease prices from the server's frozen records, not its own (TEAL-726)
    if (entry.grantReadSeq !== undefined && env.settingsReadSeq() < entry.grantReadSeq) {
      scheduleRound(name, GRANT_READ_WAIT_MS);
      return;
    }
    // the previous holder's last stop may still be on its way: plan from an account frame that arrived after it could
    // show, or after the bounded fallback on a quiet book
    if (entry.settling) {
      const at = now();
      if (!entry.settling.fresh && at < entry.settling.until) {
        scheduleRound(name, Math.max(entry.settling.after - at, 0) + DEBOUNCE_MS);
        return;
      }
      entry.settling = undefined;
    }
    // a book still loading would read a working stop as missing
    if (!bookLoaded(entry.account.exchange.store ?? {})) {
      noteWaits(name);
      scheduleRound(name, BOOK_WAIT_MS);
      return;
    }
    const read = autoStopOn();
    if (!read) return;
    // the read after the grant is the record this grant starts from: changes made before it are checked against it
    if (entry.grantReadSeq !== undefined) reconcileWithTakeover(name, read.frozen);
    if (!ensureCore(read, true)) return;
    entry.grantReadSeq = undefined;
    const grant = entry.grants;
    // the record as stored, not as the core holds it: a trade the core already saw end goes out as this round's removal
    const frozenBefore = frozenFor(read.frozen, read.frozenRevision ?? 0);
    const frozenStart = frozenRunStart({ frozen: read.frozen, revision: read.frozenRevision ?? 0 });
    const excludedBefore = core.excluded();
    let first: AutoStopStep;
    try {
      first = core.beginRound({
        account: name,
        owner: env.owner(),
        lifetime: env.lifetime(),
        // an excluded symbol with nothing open is still visited: the crate forgets its exclusion once it is flat
        view: runViewOf(name, entry.account.exchange, plannedStops, excludedSymbolsOf(excludedBefore, name)),
        now: now(),
        settingsCurrent: env.settingsCurrent(),
      });
    } catch (error) {
      env.warn(`Auto stop loss could not check ${name}: ${errorMessage(error)}`);
      return;
    }
    try {
      await drive(roundTarget(entry), first, []);
    } catch (error) {
      env.warn(`Auto stop loss could not check ${name}: ${errorMessage(error)}`);
    }
    // under the grant this round started with only: a later holder's freeze is never overwritten by this one's, and a
    // round whose account instance was replaced while it ran captures nothing for the replacement
    if (core && tracked.get(name) === entry) {
      captureFrozen(frozenBefore, frozenStart, core.frozen(), grant, entry);
      captureForgottenExclusions(excludedBefore, core.excluded(), read.revision);
    }
    if (core) captureOwned();
    flushFrozen();
    flushForgets();
    if (tracked.get(name) === entry && entry.grants === grant) noteWaits(name);
  };

  function scheduleRound(name: string, delay = DEBOUNCE_MS): void {
    const entry = tracked.get(name);
    if (!entry || !running) return;
    if (entry.debounce) return;
    entry.debounce = unref(
      setTimeout(() => {
        entry.debounce = undefined;
        void enqueue(() => runRound(name)).catch((error) =>
          env.warn(`Auto stop loss stopped on ${name}: ${errorMessage(error)}`),
        );
      }, delay),
    );
  }

  const endMaintenance = (account: string, handedOver: boolean): void => {
    try {
      core?.endMaintenance({ account, handedOver, now: now() });
    } catch {
      // the next round starts from what the crate holds
    }
  };

  /**
   * The store changed: the crate follows what only a store seen as it changes shows (an open trade's row leaving, the
   * connection dropping, a shared stop on its way back). It writes nothing; what it ends is saved by the next round.
   */
  const noteStore = (entry: Tracked): void => {
    const { name, exchange } = entry.account;
    if (!running || !core || tracked.get(name) !== entry || !env.sessionCurrent()) return;
    clearTimeout(entry.dueTimer);
    entry.dueTimer = undefined;
    const store = exchange.store ?? {};
    noteCompleteList(exchange);
    const asking = core;
    let noted: ReturnType<AutoStopCore['noteStore']>;
    try {
      noted = core.noteStore({
        account: name,
        owner: env.owner(),
        view: { ...accountRowsOf(exchange), trades: {} },
        listedMarkets: (store.markets ?? []).map((m) => m.symbol),
        privateConnected: store.socketHealth?.privateInitialized !== false,
        privateCloses: store.socketHealth?.privateCloseCountTotal ?? 0,
        // the lease holder asks: one device's read is enough
        canAsk: entry.asking !== true && hasFreshPositionsRead(exchange) && writable(entry),
        now: now(),
      });
    } catch (error) {
      env.warn(`Auto stop loss could not follow ${name}: ${errorMessage(error)}`);
      return;
    }
    if (noted.round) scheduleRound(name);
    if (noted.dueAt !== undefined)
      entry.dueTimer = unref(setTimeout(() => noteStore(entry), Math.max(noted.dueAt - now(), 0) + RECHECK_PAD_MS));
    if (noted.asks.length === 0) return;
    entry.asking = true;
    void answered(exchange.readPositions!(), READ_LIMIT_MS)
      .then(
        (read) => {
          if (core !== asking || tracked.get(name) !== entry) return;
          let ended = false;
          for (const ask of noted.asks) {
            const position = sidePositionIn(read, ask.symbol, ask.side);
            if (position !== undefined && core.noteSideAnswer({ account: name, ...ask, position })) ended = true;
          }
          if (ended) scheduleRound(name);
        },
        () => undefined,
      )
      .finally(() => {
        entry.asking = false;
        noteStore(entry);
      });
  };

  /** What `noteStore` reads beside the rows, so a price tick alone never calls it. */
  const notedKey = (store: StoreOf): string => {
    const { loaded, socketHealth, observationIds } = store;
    return JSON.stringify([
      observationIds?.positions,
      loaded?.positions,
      loaded?.positionsComplete,
      loaded?.balance,
      loaded?.orders,
      loaded?.ordersStale,
      loaded?.positionsStale,
      socketHealth?.privateInitialized,
      socketHealth?.privateHealthy,
      socketHealth?.privateCloseCountTotal,
      store.markets?.length,
    ]);
  };

  const untrack = (name: string, release: boolean): void => {
    const entry = tracked.get(name);
    if (!entry) return;
    tracked.delete(name);
    clearTimeout(entry.debounce);
    clearTimeout(entry.dueTimer);
    endMaintenance(name, false);
    waits.drop(name, false);
    waitProblems.delete(name);
    entry.unsubscribe();
    env.leases.leave(name, release);
    for (const [key, { account }] of [...timers]) if (account === name) cancelTimer(key);
  };

  const subscribeStore = (account: MaintainedAccount, onUpdate: () => void): (() => void) => {
    const store = account.exchange.store as { subscribe?: (listener: () => void) => () => void } | undefined;
    if (typeof store?.subscribe === 'function') return store.subscribe(onUpdate);
    account.exchange.emitter.on('update', onUpdate);
    return () => account.exchange.emitter.off('update', onUpdate);
  };

  const track = (account: MaintainedAccount, leaseKey: string): void => {
    followCliStore(account.name, account.exchange);
    const existing = tracked.get(account.name);
    if (existing && existing.account.exchange === account.exchange && existing.leaseKey === leaseKey) return;
    if (existing) {
      untrack(account.name, true);
      dropUnsentFrozen(account.name);
    }
    let entry: Tracked | undefined;
    const onUpdate = () => {
      if (!entry || tracked.get(account.name) !== entry) return;
      const store = account.exchange.store ?? {};
      // the lease renews only while this process could maintain: with no current settings read (failing reads, a
      // stream that is down) it lapses after its frame window, and a device that can maintain takes over
      if (env.settingsCurrent())
        env.leases.noteFrame(account.name, store.socketHealth as PrivateSocketHealth | undefined);
      if (entry.settling && now() >= entry.settling.after && accountObserved(store)) entry.settling.fresh = true;
      const moved = store.orders !== entry.lastOrders || store.positions !== entry.lastPositions;
      const noted = notedKey(store);
      if (moved || noted !== entry.lastNoted) {
        entry.lastNoted = noted;
        noteStore(entry);
      }
      if (moved) {
        // a move that shows our fills is told apart from a later one only as it comes
        try {
          unprovenCliFills(account.name, account.exchange);
        } catch (error) {
          env.warn(`Auto stop loss could not follow ${account.name}: ${errorMessage(error)}`);
        }
        entry.lastOrders = store.orders;
        entry.lastPositions = store.positions;
        scheduleRound(account.name);
      }
    };
    entry = {
      account,
      leaseKey,
      unsubscribe: subscribeStore(account, onUpdate),
      lastOrders: account.exchange.store?.orders,
      lastPositions: account.exchange.store?.positions,
      grants: 0,
    };
    tracked.set(account.name, entry);
    const tracking = entry;
    env.leases.contend(account.name, leaseKey, {
      onGranted: () => {
        tracking.grants = ++grantSeq;
        dropStaleFrozen(account.name);
        tracking.grantReadSeq = env.requestSettingsRead();
        const at = now();
        tracking.settling = { after: at + TAKEOVER_SETTLE_MS, until: at + TAKEOVER_FALLBACK_MS, fresh: false };
        scheduleRound(account.name, 0);
      },
      onLost: () => {
        tracking.grants = ++grantSeq;
        // a takeover lost before its read landed no longer holds anything here, nor refuses this device's openings
        tracking.grantReadSeq = undefined;
        dropStaleFrozen(account.name);
        endMaintenance(account.name, true);
        waits.drop(account.name, true);
      },
    });
  };

  const sync = (): void => {
    if (!running) return;
    const read = autoStopOn();
    if (!read) {
      for (const name of [...tracked.keys()]) untrack(name, true);
      // Auto SL is off: no opening may be admitted as if a maintainer still guarded it
      if (core) retireCore();
      return;
    }
    // simulation sends nothing to the venue: stand down and hand the lease to a device that maintains
    if (simulating() || !ensureCore(read)) {
      for (const name of [...tracked.keys()]) untrack(name, true);
      return;
    }
    let accounts: MaintainedAccount[];
    try {
      accounts = env.accounts();
    } catch {
      accounts = [];
    }
    const live = new Set<string>();
    const keys = new Set<string>();
    for (const account of accounts) {
      const leaseKey = autoStopLeaseKey(account.accountConfig);
      if (!leaseKey) continue;
      // two labels of one venue account would both hold its lease here and both place its first stop
      if (keys.has(leaseKey)) continue;
      keys.add(leaseKey);
      live.add(account.name);
      track(account, leaseKey);
    }
    for (const name of [...tracked.keys()]) if (!live.has(name)) untrack(name, true);
    // a read that lands after a conflict releases what waited behind it; a failed write still waits for a run
    if (frozenReadBarrier !== undefined) flushFrozen();
  };

  const active: AutoStopDriver['active'] = (exchange, account, symbol, side) => {
    if (!running || !env.sessionCurrent()) return false;
    // a confirmed off is read here, not left to the next sync
    const read = autoStopOn();
    if (!read) {
      if (core) retireCore();
      return false;
    }
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (!market) return false;
    // simulation starts no core and sends nothing; otherwise the send waits for one still starting
    const held = core ?? (simulating() ? undefined : ensureCore(read));
    if (!held) return !simulating();
    try {
      return held.active({ account, market, exchangeName: exchange.name, side });
    } catch {
      return false;
    }
  };

  // web's settle: an answered entry and the stop it carried are Auto SL's, sent to the server at once
  const noteOwnEntry: AutoStopDriver['noteOwnEntry'] = (exchange, account, answer) => {
    if (!running || !core?.noteOwnEntry || !env.sessionCurrent()) return;
    core.noteOwnEntry({ account, exchangeName: exchange.name, ...answer, now: now() });
    captureOwned();
  };
  const takeFullSlot: AutoStopDriver['takeFullSlot'] = (exchange, account, symbol, side, edited) => {
    if (!running || !core?.noteTraderFullStop || !env.sessionCurrent()) return { taken: [] };
    const answer = core.noteTraderFullStop({
      account,
      exchangeName: exchange.name,
      symbol,
      side,
      orders: exchange.store?.orders ?? [],
      ...(edited ? { edited } : {}),
      now: now(),
    });
    if ('refused' in answer) return { refused: answer.refused.text };
    captureOwned();
    return answer;
  };
  const fullSlotRefusal: AutoStopDriver['fullSlotRefusal'] = (exchange, account, symbol, side) => {
    if (!running || !core?.traderFullStopRefusal || !env.sessionCurrent()) return undefined;
    const answer = core.traderFullStopRefusal({
      account,
      exchangeName: exchange.name,
      symbol,
      side,
      orders: exchange.store?.orders ?? [],
      now: now(),
    });
    return answer.refused?.text;
  };
  const restoreFullSlot: AutoStopDriver['restoreFullSlot'] = (_exchange, account, ids) => {
    if (!running || !core?.restoreOwnAutoStops || !env.sessionCurrent()) return;
    core.restoreOwnAutoStops({ account, ids, now: now() });
    captureOwned();
  };
  // an opening algo is priced as a direct order: the side's frozen max loss, never mid-takeover or on stale settings
  const algoStart: AutoStopDriver['algoStart'] = (_exchange, account, input) => {
    const refused = (message: string): CliAlgoStartOutcome => ({ kind: 'refused', message });
    if (running && !core && env.sessionCurrent() && autoStopOn())
      return refused(
        startProblem
          ? `Not started. Auto stop loss could not start in this CLI: ${startProblem}.`
          : 'Not started. Auto stop loss is still starting. Try again in a moment.',
      );
    if (!running || !core?.algoStart || !env.sessionCurrent())
      return refused('Not started. Auto stop loss is not running in this CLI session.');
    if (!env.settingsCurrent())
      return refused('Not started. Your enforced risk settings are updating. Try again in a moment.');
    if (tracked.get(account)?.grantReadSeq !== undefined)
      return refused('Not started. Auto stop loss is taking over this account. Try again in a moment.');
    // a running round keeps the record it started with: a freeze read since (another device's) prices this start
    const read = autoStopOn();
    if (!read) return refused('Not started. Auto stop loss is not running in this CLI session.');
    if (runningWork > 0) {
      const latest = frozenFor(read.frozen, read.frozenRevision ?? 0);
      if (canonical(latest) !== canonical(core.frozen()))
        return refused('Not started. Your enforced risk settings are updating. Try again in a moment.');
    } else ensureCore(read);
    return core.algoStart({ ...input, at: now() });
  };

  /**
   * The REPL's first seconds, a reconnect or a takeover: wait for the maintainer to be able to tighten. Returns early
   * once waiting cannot help; what is still missing is refused by its own cause.
   */
  const awaitReady = async (account: string, ungoverned: () => boolean): Promise<void> => {
    const until = performance.now() + START_WAIT_MS;
    while (running && env.sessionCurrent() && !simulating()) {
      const read = autoStopOn();
      if (!read) return;
      if (!core) ensureCore(read);
      if (startProblem) return;
      if (ungoverned() && env.settingsBehindPush?.() !== true) return;
      if (core && env.settingsCurrent() && tracked.get(account)?.grantReadSeq === undefined) return;
      if (performance.now() >= until) return;
      await sleep(START_POLL_MS);
    }
  };

  async function tightenThenAdmit<R>({ exchange, account, inputOf, apply }: CliAutoStopAdmitRequest<R>): Promise<R> {
    // beside everything else the order waits for: only a stop it needs moved first waits for the answer
    if (!env.settingsConfirmed()) void env.confirmSettings();
    const { order } = inputOf();
    const symbol = order.symbol;
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    const side = order.side === OrderSide.Buy ? 'long' : 'short';
    /** Deferred while no core could say so, the side turns out not to be Auto SL's (exempt, excluded). */
    const ungoverned = () =>
      core !== undefined &&
      market !== undefined &&
      !core.active({ account, market, exchangeName: exchange.name, side });
    await awaitReady(account, ungoverned);
    if (running && !core && env.sessionCurrent() && !simulating() && autoStopOn())
      return apply({
        kind: 'refused',
        message: `Not sent. Auto stop loss could not start in this CLI: ${startProblem ?? 'its engine is still loading'}. Try again in a moment.`,
      });
    if (!running || !core) throw new Error('auto stop loss is not running in this CLI session');
    const plain = autoStopOn() !== null && ungoverned();
    if ((plain ? env.settingsBehindPush?.() === true : !env.settingsCurrent()) && autoStopOn())
      return apply({
        kind: 'refused',
        message: `Not sent. Auto stop loss could not read your current settings: ${env.settingsProblem?.() ?? 'they are updating'}. Try again in a moment.`,
      });
    if (plain) return apply(core.admitOrder({ ...inputOf(), at: now() }));
    const enabledAt = generation;
    // a tighten that waited out a running round never starts later: its opening was already refused
    let state: 'waiting' | 'started' | 'gaveUp' = 'waiting';
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<CliAdmitOutcome>((resolve) => {
      timer = unref(
        setTimeout(() => {
          if (state !== 'waiting') return;
          state = 'gaveUp';
          resolve({ kind: 'refused', message: 'Auto stop loss is still moving this side. Try again in a moment.' });
        }, TIGHTEN_WAIT_MS),
      );
    });
    const epochCurrent = env.sessionCurrent;
    const target: WriteTarget = {
      name: account,
      exchange,
      current: () => running && epochCurrent(),
      // the sending device tightens whatever its lease standing, never on out-of-date settings, nor while this process
      // is taking the account over and has not read the previous holder's freeze
      mayWrite: () => running && epochCurrent() && env.settingsCurrent() && !takingOver(),
      unanswered: 'send',
      noteAction: (text) => {
        const entry = tracked.get(account);
        if (entry) entry.lastAction = { text, at: now() };
      },
    };
    /** Still the maintainer this opening was deferred to, with Auto SL still on. */
    const stillOn = () => generation === enabledAt && core !== undefined && autoStopOn() !== null;
    const turnedOff: CliAdmitOutcome = {
      kind: 'refused',
      message: 'Auto stop loss was turned off while this order waited. Send it again.',
    };
    const takingOver = () => tracked.get(account)?.grantReadSeq !== undefined;
    const takeover: CliAdmitOutcome = {
      kind: 'refused',
      message: 'Auto stop loss is taking over this account. Try again in a moment.',
    };
    const simulated: CliAdmitOutcome = {
      kind: 'refused',
      message: 'Simulation is on: auto stop loss moves no stop, so this opening was not sent.',
    };
    const work = enqueue(async (): Promise<{ applied: R } | undefined> => {
      if (state === 'gaveUp') return undefined;
      state = 'started';
      clearTimeout(timer);
      if (!stillOn()) return { applied: apply(turnedOff) };
      if (simulating()) return { applied: apply(simulated) };
      // a takeover that has not read the previous holder's freeze would price and admit from an older one
      if (takingOver()) return { applied: apply(takeover) };
      const read = autoStopOn();
      if (!read || !ensureCore(read, true)) return { applied: apply(turnedOff) };
      const frozenBefore = frozenFor(read.frozen, read.frozenRevision ?? 0);
      const frozenStart = frozenRunStart({ frozen: read.frozen, revision: read.frozenRevision ?? 0 });
      const begin = inputOf();
      const firstStep = core!.beginTighten({
        account,
        owner: env.owner(),
        lifetime: env.lifetime(),
        order: begin.order,
        trade: begin.trade,
        view: runViewOf(account, exchange, plannedStops, [symbol]),
        now: now(),
        settingsCurrent: env.settingsCurrent(),
        settingsBehindPush: env.settingsBehindPush?.() === true,
      });
      const last = await drive(target, firstStep, [symbol]);
      // a side it froze is the sending device's to record, only on current settings and outside a takeover; otherwise
      // the next read puts the core back on the stored record
      if (core && env.settingsCurrent() && !takingOver()) {
        captureFrozen(frozenBefore, frozenStart, core.frozen(), 'send');
        flushFrozen();
      }
      // a stop the tighten placed is Auto SL's whatever the settings say: the record says so
      captureOwned();
      if (last.refused) return { applied: apply({ kind: 'refused', message: last.refused.text }) };
      // a tighten cut short never admits: the stop may not hold with the order
      if (last.truncated)
        return {
          applied: apply({ kind: 'refused', message: 'Auto stop loss could not finish moving the stop. Not sent.' }),
        };
      if (last.retired || !target.current())
        throw new Error('your login changed while auto stop loss was moving the stop');
      // simulation turned on mid-tighten cut it short: the stop may not hold with the order
      if (simulating()) return { applied: apply(simulated) };
      if (!stillOn()) return { applied: apply(turnedOff) };
      if (!env.settingsCurrent())
        return {
          applied: apply({
            kind: 'refused',
            message: 'Your enforced risk settings are updating. Try again in a moment.',
          }),
        };
      if (takingOver()) return { applied: apply(takeover) };
      // a read installed during the tighten may carry another device's freeze: the admission prices on it
      const latest = autoStopOn();
      if (!latest || !ensureCore(latest, true)) return { applied: apply(turnedOff) };
      // read after the tighten and admitted in the same synchronous step as its reservation
      const input = inputOf();
      return { applied: apply(core!.admitOrder({ ...input, at: now() })) };
    });
    const outcome = await Promise.race([work, timeout.then((refused) => ({ refused }))]);
    if (outcome && 'applied' in outcome) return outcome.applied;
    return apply(outcome?.refused ?? (await timeout));
  }

  return {
    start: () => {
      if (running) return;
      running = true;
      onCliCountsProven((name) => scheduleRound(name));
      sync();
      stopSync = every(SYNC_INTERVAL_MS, sync);
      stopSafetyRounds = every(SAFETY_ROUND_MS, () => {
        for (const name of tracked.keys()) scheduleRound(name, 0);
      });
    },
    stop: () => {
      if (!running) return;
      for (const name of [...tracked.keys()]) untrack(name, true);
      running = false;
      onCliCountsProven(undefined);
      stopSync?.();
      stopSafetyRounds?.();
      for (const key of [...timers.keys()]) cancelTimer(key);
      warned.clear();
      retireCore();
    },
    sync,
    status: () => ({
      available: core !== undefined,
      accounts: [...tracked.values()].map((entry) => ({
        account: entry.account.name,
        standing: env.leases.standing(entry.account.name),
        ...waitStatusOf(entry.account.name),
        ...(entry.lastAction ? { lastAction: entry.lastAction } : {}),
      })),
    }),
    active,
    tightenThenAdmit,
    noteOwnEntry,
    takeFullSlot,
    fullSlotRefusal,
    restoreFullSlot,
    algoStart,
    idle: async () => {
      for (;;) {
        const current = chain;
        await current;
        if (current === chain) return;
      }
    },
  };
};
