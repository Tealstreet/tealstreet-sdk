// The REPL's Auto SL host (TEAL-751). It gathers the store into the crate's views, holds the account's maintainer
// lease, executes the writes the crate asks for, schedules the rechecks it names and prints its warnings. It decides
// nothing itself: every plan, price and message is `AutoStopMaintainer`'s (see `core.ts`).
//
// The one rule this file adds: a background round writes only while this process holds a live lease grant, checked
// immediately before EVERY send; a grant lost mid-round ends it and nothing more is sent. The pre-entry tighten is
// the exception, as on web (TEAL-648): it runs on the device sending the order, whatever its standing.

import { cliTradeSpec, runningCliChases, runningCliTwaps } from '@tealstreet/cli-core/src/order/enforcedRisk/book';
import { cliLedgerOf, sentBracketsOf } from '@tealstreet/cli-core/src/order/enforcedRisk/ledger';
import {
  callEnforcedRisk,
  type CliAdmitOutcome,
  type CliGateBase,
  type CliGateOrder,
  type EnforcedRiskModeSettings,
  type EnforcedRiskPlannedStops,
} from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import type { CliAutoStopAdmitRequest } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import { OrderTimeInForce, OrderType, type Order, type PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type {
  AutoStopAction,
  AutoStopCore,
  AutoStopCoreSettings,
  AutoStopEvent,
  AutoStopSendResult,
  AutoStopSide,
  AutoStopStep,
  AutoStopStoreView,
} from './core';
import { autoStopLeaseKey, type AutoStopLeases, type LeaseStanding, type PrivateSocketHealth } from './lease';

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
/** A pre-entry tighten waits this long for a running pass before it refuses the opening. */
const TIGHTEN_WAIT_MS = 5_000;
/** A run the crate keeps going after it was told to stop is abandoned after this many answers. */
const MAX_ABORT_ANSWERS = 8;
/** No run takes more steps than this; past it the host stops answering and says so. */
const MAX_RUN_STEPS = 500;
/** A round under a new grant checks again this often until a settings read after the grant has landed. */
const GRANT_READ_WAIT_MS = 1_000;
/**
 * After a grant a round waits this long for a write the previous holder had in flight to show, then for an account
 * frame that arrived after it (`TAKEOVER_FALLBACK_MS` without one), as web's maintainer does.
 */
const TAKEOVER_SETTLE_MS = 2_000;
const TAKEOVER_FALLBACK_MS = 10_000;
/** A frozen record write's size bound, in UTF-8 bytes of its JSON: the route refuses a body over 64 KiB. */
const FROZEN_BATCH_BYTES = 32 * 1024;
const utf8 = new TextEncoder();
const utf8Bytes = (text: string): number => utf8.encode(text).length;

const isPlainRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

interface FrozenSideChange {
  readonly account: string;
  readonly symbol: string;
  readonly side: string;
  /** The side's new record; null removes it. */
  readonly record: unknown;
  /** What the side held on the server when this process changed it (null: none). Sent with the change, so the
   * server leaves a side another device changed since, however late this write arrives. */
  readonly expected: unknown;
  readonly grant: number | 'send';
  sent?: boolean;
  /** Acknowledged: kept until the installed settings read is at least this request number (sent after the ack). */
  ackedUntilSeq?: number;
}

const frozenKey = (account: string, symbol: string, side: string) => JSON.stringify([account, symbol, side]);

/** Sets one side in a `{account: {symbol: {side: record}}}` record; null removes it, or is kept as null for a change. */
const setFrozenSide = (
  target: Record<string, unknown>,
  account: string,
  symbol: string,
  side: string,
  record: unknown,
  keepNull = false,
) => {
  const accountRow = isPlainRecord(target[account]) ? { ...target[account] } : {};
  const symbolRow = isPlainRecord(accountRow[symbol]) ? { ...accountRow[symbol] } : {};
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
  const row = (value: unknown, key: string) =>
    isPlainRecord(value) && Object.hasOwn(value, key) ? value[key] : undefined;
  let change: Record<string, Record<string, Record<string, unknown>>> | undefined;
  for (const account of new Set([...keys(stored), ...keys(held)])) {
    for (const symbol of new Set([...keys(row(stored, account)), ...keys(row(held, account))])) {
      for (const side of ['long', 'short'] as const) {
        const was = row(row(row(stored, account), symbol), side);
        const now = row(row(row(held, account), symbol), side);
        if (JSON.stringify(was ?? null) === JSON.stringify(now ?? null)) continue;
        change ??= {};
        change[account] ??= {};
        change[account][symbol] ??= {};
        change[account][symbol][side] = isPlainRecord(now) ? now : null;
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
  readonly plannedStops: EnforcedRiskPlannedStops;
}

export interface AutoStopDriverEnv {
  readonly leases: AutoStopLeases;
  /** The crate's maintainer; `loading` while the engine loads, undefined when the loaded engine has none. */
  readonly createCore: (settings: AutoStopCoreSettings) => AutoStopCore | 'loading' | undefined;
  readonly accounts: () => MaintainedAccount[];
  readonly readSettings: () => AutoStopSettingsRead | null;
  /** TEAL-647: false while the stored read is older than a pushed revision or than the freshness bound. */
  readonly settingsCurrent: () => boolean;
  /** A pushed revision is newer than the read (the crate words a refused tighten by it). */
  readonly settingsBehindPush?: () => boolean;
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
  readonly persistFrozen: (
    change: Record<string, unknown>,
    expected: Record<string, unknown>,
  ) => Promise<{ readonly conflicts: readonly (readonly string[])[] } | 'refused'>;
}

interface Tracked {
  readonly account: MaintainedAccount;
  readonly leaseKey: string;
  readonly unsubscribe: () => void;
  lastOrders: unknown;
  lastPositions: unknown;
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
  readonly noteAction: (text: string) => void;
}

export interface AutoStopAccountStatus {
  readonly account: string;
  readonly standing: LeaseStanding;
  readonly lastAction?: { readonly text: string; readonly at: number };
}

export interface AutoStopDriver {
  start(): void;
  stop(): void;
  /** Re-read accounts and settings now. */
  sync(): void;
  status(): { readonly available: boolean; readonly accounts: readonly AutoStopAccountStatus[] };
  /** The crate's `active` for the order's side: Auto SL governs it here. False while no maintainer runs. */
  active(exchange: ExchangeLike, account: string, symbol: string, side: AutoStopSide): boolean;
  /**
   * The pre-entry tighten for an opening, then the crate's admission under this process's Auto SL state. It runs on
   * the device that sends the order whatever its lease standing (TEAL-648, as web); only rounds need the lease.
   */
  tightenThenAdmit<R>(request: CliAutoStopAdmitRequest<R>): Promise<R>;
  /** Resolves once every queued pass has finished (tests). */
  idle(): Promise<void>;
}

const unref = <T>(timer: T): T => {
  (timer as { unref?: () => void }).unref?.();
  return timer;
};

const errorMessage = (error: unknown): string => (error instanceof Error ? error.message : String(error));

/** Only a definitive engine outcome says a failed write did nothing; anything else may have landed. */
export const mayHaveTakenEffect = (error: unknown): boolean => {
  const outcome = typeof error === 'object' && error !== null ? (error as { outcome?: unknown }).outcome : undefined;
  return outcome !== 'notSent' && outcome !== 'rejected';
};

/** The symbols `account` has an excluded side on, in an exclusions record. */
const excludedSymbolsOf = (excluded: unknown, account: string): string[] =>
  isPlainRecord(excluded) && isPlainRecord(excluded[account]) ? Object.keys(excluded[account]) : [];

/** Symbols a call may visit: an open position or a working order, and any the caller names. */
const symbolsOf = (exchange: ExchangeLike, extra: readonly string[]): string[] => {
  const store = exchange.store ?? {};
  const symbols = new Set<string>(extra);
  for (const p of store.positions ?? []) if (p.contracts !== 0) symbols.add(p.symbol);
  for (const o of store.orders ?? []) symbols.add(o.symbol);
  return [...symbols];
};

/** The account's store as the crate reads it: the rows, and what the store shows for each symbol it may visit. */
export const storeViewOf = (
  account: string,
  exchange: ExchangeLike,
  plannedStops: EnforcedRiskPlannedStops | undefined,
  extra: readonly string[] = [],
): AutoStopStoreView => {
  const store = exchange.store ?? {};
  const orders = store.orders ?? [];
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
    exchangeName: exchange.name,
    orders,
    positions: store.positions ?? [],
    positionsLoaded: store.loaded?.positions === true,
    positionsComplete: store.loaded?.positionsComplete === true,
    ordersLoaded: store.loaded?.orders !== false,
    nativeRemaining: Object.fromEntries(orders.map((o) => [o.id, o.extra?.remainingNative ?? o.remaining])),
    trades,
    ...(plannedStops ? { plannedStops } : {}),
    sentBrackets,
    ledger: cliLedgerOf(account),
    chases,
    twaps,
  };
};

const describe = (action: AutoStopAction): string => {
  switch (action.kind) {
    case 'placeStop':
      return `placed a stop on ${action.symbol} at ${action.price}`;
    case 'amend':
      return `moved a stop on ${action.order.symbol}${action.price !== undefined ? ` to ${action.price}` : ''}`;
    case 'cancel':
      return `cancelled ${action.orders.length} extra stop${action.orders.length === 1 ? '' : 's'}`;
  }
};

type SendStep = Extract<AutoStopStep, { readonly send: AutoStopAction }>;
type FinishedStep = Extract<AutoStopStep, { readonly finished: true }>;
const isWait = (step: AutoStopStep): step is { readonly wait: number } => 'wait' in step;

export const createAutoStopDriver = (env: AutoStopDriverEnv): AutoStopDriver => {
  const now = env.now ?? Date.now;
  const tracked = new Map<string, Tracked>();
  const warned = new Map<string, string>();
  const rechecks = new Map<string, ReturnType<typeof setTimeout>>();
  let core: AutoStopCore | undefined;
  let coreSettingsKey = '';
  /** Bumped whenever the core is retired: work queued under an older one must not admit. */
  let generation = 0;
  let unavailableWarned = false;
  let chain: Promise<void> = Promise.resolve();
  /** Rounds and tightens in progress: their freezes are not captured yet, so no read may reset the core's record. */
  let runningWork = 0;
  let syncTimer: ReturnType<typeof setInterval> | undefined;
  let roundTimer: ReturnType<typeof setInterval> | undefined;
  let running = false;
  let plannedStops: EnforcedRiskPlannedStops | undefined;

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
   * Excluded sides the crate saw flat and forgot (TEAL-600). The CLI cannot write the exclusions back, so the stored
   * record keeps them until a web or mobile device sees the side flat too; until then each read is applied without
   * them, so a later trade on the side is maintained. Dropped once the stored record no longer lists the side.
   */
  const forgottenExclusions = new Set<string>();

  const excludedFor = (stored: unknown): unknown => {
    if (!isPlainRecord(stored) || forgottenExclusions.size === 0) return stored;
    const merged = structuredClone(stored);
    for (const key of [...forgottenExclusions]) {
      const [account, symbol, side] = JSON.parse(key) as [string, string, string];
      const sides = (merged[account] as Record<string, Record<string, unknown>> | undefined)?.[symbol];
      if (!isPlainRecord(sides) || sides[side] !== true) {
        forgottenExclusions.delete(key);
        continue;
      }
      setFrozenSide(merged, account, symbol, side, null);
    }
    return merged;
  };

  const captureForgottenExclusions = (before: unknown, after: unknown) => {
    if (!isPlainRecord(before)) return;
    for (const [account, symbols] of Object.entries(before))
      for (const [symbol, sides] of Object.entries(isPlainRecord(symbols) ? symbols : {}))
        for (const side of ['long', 'short'])
          if (isPlainRecord(sides) && sides[side] === true) {
            const kept = isPlainRecord(after) ? (after[account] as Record<string, Record<string, unknown>>) : undefined;
            if (kept?.[symbol]?.[side] !== true) forgottenExclusions.add(frozenKey(account, symbol, side));
          }
  };
  let frozenSending: Promise<void> | undefined;
  let frozenWarned = false;

  /** The server's record with this process's unconfirmed sides over it, side by side: nothing else is overwritten. */
  const frozenFor = (stored: unknown): unknown => {
    const readSeq = env.settingsReadSeq();
    const merged = isPlainRecord(stored) ? structuredClone(stored) : {};
    for (const [key, change] of frozenChanges) {
      if (change.ackedUntilSeq !== undefined && readSeq >= change.ackedUntilSeq) {
        frozenChanges.delete(key);
        continue;
      }
      setFrozenSide(merged, change.account, change.symbol, change.side, change.record);
    }
    return merged;
  };

  /** Records the sides a run changed, comparing the core's record before and after it. */
  const captureFrozen = (before: unknown, after: unknown, grant: number | 'send') => {
    const changed = frozenChange(before, after);
    if (!changed) return;
    for (const [account, symbols] of Object.entries(changed)) {
      for (const [symbol, sides] of Object.entries(symbols as Record<string, Record<string, unknown>>)) {
        for (const [side, record] of Object.entries(sides)) {
          const key = frozenKey(account, symbol, side);
          const existing = frozenChanges.get(key);
          const held = isPlainRecord(before) ? (before[account] as Record<string, Record<string, unknown>>) : undefined;
          // an unsent change to the side keeps what the server held before it; one out on the wire will have
          // written its own record by the time this one lands
          const expected =
            existing && existing.ackedUntilSeq === undefined
              ? existing.sent
                ? existing.record
                : existing.expected
              : (held?.[symbol]?.[side] ?? null);
          frozenChanges.set(key, { account, symbol, side, record, expected, grant });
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
    if (entry === undefined || entry.grants !== change.grant) return 'drop';
    return entry.grantReadSeq === undefined && writable(entry) ? 'send' : 'wait';
  };

  /** One write at a time; changes made while it is out are sent after it settles, never dropped. */
  const flushFrozen = (): void => {
    if (frozenSending || !env.sessionCurrent()) return;
    const batch: [string, FrozenSideChange][] = [];
    for (const [key, change] of frozenChanges) {
      if (change.sent || change.ackedUntilSeq !== undefined) continue;
      const sendable = frozenSendable(change);
      if (sendable === 'drop') frozenChanges.delete(key);
      if (sendable !== 'send') continue;
      batch.push([key, change]);
    }
    if (batch.length === 0) return;
    // one write stays well under the route's 64 KiB; what does not fit goes in the next one
    const body: Record<string, unknown> = {};
    const expected: Record<string, unknown> = {};
    let size = 0;
    let taken = 0;
    for (const [, change] of batch) {
      // UTF-8 bytes of the side in both envelopes, nested on its own: never less than what it adds to the body
      const nest = (value: unknown) => ({ [change.account]: { [change.symbol]: { [change.side]: value ?? null } } });
      const cost = utf8Bytes(JSON.stringify(nest(change.record))) + utf8Bytes(JSON.stringify(nest(change.expected)));
      if (taken > 0 && size + cost > FROZEN_BATCH_BYTES) break;
      size += cost;
      taken++;
      change.sent = true;
      setFrozenSide(body, change.account, change.symbol, change.side, change.record, true);
      setFrozenSide(expected, change.account, change.symbol, change.side, change.expected, true);
    }
    batch.length = taken;
    const settled = (outcome: { readonly conflicts: readonly (readonly string[])[] } | 'refused' | 'failed') => {
      // a read sent after the write saw it: until one is installed, a stored change stays over the stored record
      const readAfter = outcome === 'failed' ? undefined : env.requestSettingsRead();
      const conflicted = new Set(
        typeof outcome === 'object' ? outcome.conflicts.map(([a, sym, side]) => frozenKey(a, sym, side)) : [],
      );
      for (const [key, change] of batch) {
        // a newer change to the side replaced this one while it was out: that one is sent next
        if (frozenChanges.get(key) !== change) continue;
        if (outcome === 'failed') change.sent = false;
        // another device changed the side since, or the server will never take it: the read decides
        else if (outcome === 'refused' || conflicted.has(key)) frozenChanges.delete(key);
        else change.ackedUntilSeq = readAfter;
      }
    };
    frozenSending = env
      .persistFrozen(body, expected)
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

  const ensureCore = (read: AutoStopSettingsRead, entering = false): AutoStopCore | undefined => {
    const shared = { mode: read.settings, owned: read.owned, excluded: excludedFor(read.excluded) };
    const key = JSON.stringify(shared);
    if (core) {
      // a run in progress applies the record at its start; one between runs follows the latest read
      const frozen = runningWork === 0 || entering ? frozenFor(read.frozen) : undefined;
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
      if (!unavailableWarned) env.warn(`Auto stop loss could not start in this CLI: ${errorMessage(error)}`);
      unavailableWarned = true;
      return undefined;
    }
    if (created === 'loading') return undefined;
    core = created;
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

  const execute = async (target: WriteTarget, action: AutoStopAction): Promise<AutoStopSendResult> => {
    const { exchange } = target;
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
        };
        const clientOrderId = action.clientOrderId ?? autoStopClientOrderId(exchange, opts);
        ids = await exchange.placeOrder(clientOrderId !== undefined ? { ...opts, clientOrderId } : opts);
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
      return { kind: 'failed', message: errorMessage(error), mayHaveTakenEffect: mayHaveTakenEffect(error) };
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
      noteAction: (text) => (entry.lastAction = { text, at: now() }),
    };
  };

  const recheckAccount = (k: string): string | undefined => k.split('\u0000')[1];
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
        case 'recheckAfter': {
          clearTimeout(rechecks.get(event.k));
          const account = event.account ?? recheckAccount(event.k);
          rechecks.set(
            event.k,
            unref(
              setTimeout(
                () => {
                  rechecks.delete(event.k);
                  if (account) scheduleRound(account, 0);
                },
                Math.max(event.delayMs, 0) + RECHECK_PAD_MS,
              ),
            ),
          );
          break;
        }
        case 'cancelRecheck':
          clearTimeout(rechecks.get(event.k));
          rechecks.delete(event.k);
          break;
      }
    }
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
      } else if (aborted > 0 || !target.mayWrite()) {
        aborted++;
        result = { kind: 'accountChanged' };
      } else {
        result = await execute(target, (step as SendStep).send);
        if (result.kind === 'accountChanged') aborted++;
      }
      if (!core) return { finished: true, truncated: true };
      step = core.resolve({
        result,
        view: storeViewOf(name, exchange, plannedStops, extra),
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
    // the previous holder's last stop may still be on its way: plan from a frame that arrived after it could show
    if (entry.settling) {
      const at = now();
      if (!entry.settling.fresh && at < entry.settling.until) {
        scheduleRound(name, Math.max(entry.settling.after - at, 0) + DEBOUNCE_MS);
        return;
      }
      entry.settling = undefined;
    }
    const read = autoStopOn();
    // the read after the grant is the record this grant starts from
    if (!read || !ensureCore(read, true)) return;
    entry.grantReadSeq = undefined;
    const grant = entry.grants;
    const frozenBefore = core.frozen();
    const excludedBefore = core.excluded();
    let first: AutoStopStep;
    try {
      first = core.beginRound({
        account: name,
        owner: env.owner(),
        lifetime: env.lifetime(),
        // an excluded symbol with nothing open is still visited: the crate forgets its exclusion once it is flat
        view: storeViewOf(name, entry.account.exchange, plannedStops, excludedSymbolsOf(excludedBefore, name)),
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
    // under the grant this round started with only: a later holder's freeze is never overwritten by this one's
    if (core) {
      captureFrozen(frozenBefore, core.frozen(), grant);
      captureForgottenExclusions(excludedBefore, core.excluded());
      captureOwned();
    }
    flushFrozen();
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

  const untrack = (name: string, release: boolean): void => {
    const entry = tracked.get(name);
    if (!entry) return;
    tracked.delete(name);
    clearTimeout(entry.debounce);
    entry.unsubscribe();
    env.leases.leave(name, release);
    for (const [k, timer] of rechecks)
      if (recheckAccount(k) === name) {
        clearTimeout(timer);
        rechecks.delete(k);
      }
  };

  const subscribeStore = (account: MaintainedAccount, onUpdate: () => void): (() => void) => {
    const store = account.exchange.store as { subscribe?: (listener: () => void) => () => void } | undefined;
    if (typeof store?.subscribe === 'function') return store.subscribe(onUpdate);
    account.exchange.emitter.on('update', onUpdate);
    return () => account.exchange.emitter.off('update', onUpdate);
  };

  const track = (account: MaintainedAccount, leaseKey: string): void => {
    const existing = tracked.get(account.name);
    if (existing && existing.account.exchange === account.exchange && existing.leaseKey === leaseKey) return;
    if (existing) untrack(account.name, true);
    let entry: Tracked | undefined;
    const onUpdate = () => {
      if (!entry || tracked.get(account.name) !== entry) return;
      const store = account.exchange.store ?? {};
      // the lease renews only while this process could maintain: with no current settings read (failing reads, a
      // stream that is down) it lapses after its frame window, and a device that can maintain takes over
      if (env.settingsCurrent())
        env.leases.noteFrame(account.name, store.socketHealth as PrivateSocketHealth | undefined);
      if (entry.settling && now() >= entry.settling.after) entry.settling.fresh = true;
      if (store.orders !== entry.lastOrders || store.positions !== entry.lastPositions) {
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
        tracking.grants++;
        dropStaleFrozen(account.name);
        tracking.grantReadSeq = env.requestSettingsRead();
        const at = now();
        tracking.settling = { after: at + TAKEOVER_SETTLE_MS, until: at + TAKEOVER_FALLBACK_MS, fresh: false };
        scheduleRound(account.name, 0);
      },
      onLost: () => {
        tracking.grants++;
        // a takeover lost before its read landed no longer holds anything here, nor refuses this device's openings
        tracking.grantReadSeq = undefined;
        dropStaleFrozen(account.name);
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
    if (!ensureCore(read)) {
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
  };

  const active: AutoStopDriver['active'] = (exchange, account, symbol, side) => {
    if (!running || !core || !env.sessionCurrent()) return false;
    // a confirmed off is read here, not left to the next sync
    if (!autoStopOn()) {
      retireCore();
      return false;
    }
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (!market) return false;
    try {
      return core.active({ account, market, exchangeName: exchange.name, side });
    } catch {
      return false;
    }
  };

  async function tightenThenAdmit<R>({ exchange, account, inputOf, apply }: CliAutoStopAdmitRequest<R>): Promise<R> {
    if (!running || !core) throw new Error('auto stop loss is not running in this CLI session');
    const first = inputOf();
    const symbol = first.order.symbol;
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
    const work = enqueue(async (): Promise<{ applied: R } | undefined> => {
      if (state === 'gaveUp') return undefined;
      state = 'started';
      clearTimeout(timer);
      if (!stillOn()) return { applied: apply(turnedOff) };
      // a takeover that has not read the previous holder's freeze would price and admit from an older one
      if (takingOver()) return { applied: apply(takeover) };
      const read = autoStopOn();
      if (!read || !ensureCore(read, true)) return { applied: apply(turnedOff) };
      const frozenBefore = core!.frozen();
      const begin = inputOf();
      const firstStep = core!.beginTighten({
        account,
        owner: env.owner(),
        lifetime: env.lifetime(),
        order: begin.order,
        trade: begin.trade,
        view: storeViewOf(account, exchange, plannedStops, [symbol]),
        now: now(),
        settingsCurrent: env.settingsCurrent(),
        settingsBehindPush: env.settingsBehindPush?.() === true,
      });
      const last = await drive(target, firstStep, [symbol]);
      // a side it froze is the sending device's to record, only on current settings and outside a takeover; otherwise
      // the next read puts the core back on the stored record
      if (core && env.settingsCurrent() && !takingOver()) {
        captureFrozen(frozenBefore, core.frozen(), 'send');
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
      if (!stillOn()) return { applied: apply(turnedOff) };
      if (!env.settingsCurrent())
        return {
          applied: apply({
            kind: 'refused',
            message: 'Your enforced risk settings are updating. Try again in a moment.',
          }),
        };
      if (takingOver()) return { applied: apply(takeover) };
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
      sync();
      syncTimer = unref(setInterval(sync, SYNC_INTERVAL_MS));
      roundTimer = unref(
        setInterval(() => {
          for (const name of tracked.keys()) scheduleRound(name, 0);
        }, SAFETY_ROUND_MS),
      );
    },
    stop: () => {
      if (!running) return;
      for (const name of [...tracked.keys()]) untrack(name, true);
      running = false;
      clearInterval(syncTimer);
      clearInterval(roundTimer);
      for (const timer of rechecks.values()) clearTimeout(timer);
      rechecks.clear();
      warned.clear();
      retireCore();
    },
    sync,
    status: () => ({
      available: core !== undefined,
      accounts: [...tracked.values()].map((entry) => ({
        account: entry.account.name,
        standing: env.leases.standing(entry.account.name),
        ...(entry.lastAction ? { lastAction: entry.lastAction } : {}),
      })),
    }),
    active,
    tightenThenAdmit,
    idle: async () => {
      for (;;) {
        const current = chain;
        await current;
        if (current === chain) return;
      }
    },
  };
};
