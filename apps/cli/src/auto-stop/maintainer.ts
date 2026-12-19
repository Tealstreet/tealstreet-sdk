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
/**
 * A safety cap only: every crate run ends (each `accountChanged` answer pops a pass). One that has not after this many
 * steps is treated as broken, and the maintainer is rebuilt rather than left holding an open run.
 */
const MAX_RUN_STEPS = 5_000;
/** After a grant, a write the previous holder had in flight gets this long to show before this device plans (web). */
export const TAKEOVER_SETTLE_MS = 2_000;

export interface MaintainedAccount {
  readonly name: string;
  readonly exchange: ExchangeLike;
  readonly accountConfig: ExchangeAccountConfig;
}

/** What the driver reads of the synced settings: the crate's mode, the raw exclusions and the planned stops. */
export interface AutoStopSettingsRead {
  readonly settings: EnforcedRiskModeSettings;
  readonly excluded: unknown;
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
  /** Diagnostics for the log file only. */
  readonly log?: (text: string) => void;
  readonly now?: () => number;
}

interface Tracked {
  readonly account: MaintainedAccount;
  readonly leaseKey: string;
  readonly unsubscribe: () => void;
  lastOrders: unknown;
  lastPositions: unknown;
  debounce?: ReturnType<typeof setTimeout>;
  lastAction?: { text: string; at: number };
  /**
   * Set on every grant (TAKEOVER_SETTLE_MS later): rounds send nothing until a live store frame arrives after it,
   * so a stop the previous holder placed shows before this device plans.
   */
  takeoverAfter?: number;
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
  /** Another saved account trades the same venue account and maintains it; this one never does. */
  readonly duplicateOf?: string;
}

export interface AutoStopTightenRequest {
  readonly exchange: ExchangeLike;
  readonly account: string;
  readonly symbol: string;
  /** The position side the opening adds to. */
  readonly side: AutoStopSide;
  readonly order: CliGateOrder;
  /**
   * The gate's admission input, built when called: once for the tighten's trade and once right after it for the
   * admission, so both read the store as it is then. Nothing awaits between building and admitting.
   */
  readonly buildInput: () => CliAdmitInput;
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
  tightenThenAdmit(request: AutoStopTightenRequest): Promise<CliAdmitOutcome>;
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
  let unavailableWarned = false;
  let chain: Promise<void> = Promise.resolve();
  let syncTimer: ReturnType<typeof setInterval> | undefined;
  let roundTimer: ReturnType<typeof setInterval> | undefined;
  let running = false;
  let plannedStops: EnforcedRiskPlannedStops | undefined;
  /** Saved accounts that share a lease key with an earlier one, by name: the account that maintains it. */
  let duplicates = new Map<string, string>();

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

  const ensureCore = (read: AutoStopSettingsRead): AutoStopCore | undefined => {
    const settings: AutoStopCoreSettings = { mode: read.settings, owned: null, frozen: null, excluded: read.excluded };
    const key = JSON.stringify(settings);
    if (core) {
      if (key !== coreSettingsKey) core.setSettings(settings);
      coreSettingsKey = key;
      return core;
    }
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

  /** A run that never ended: rebuild the maintainer from the current settings rather than keep a stuck run. */
  const rebuildCore = (why: string): void => {
    env.log?.(`auto stop loss: rebuilding the maintainer (${why})`);
    try {
      core?.free();
    } catch {
      // already freed
    }
    core = undefined;
    coreSettingsKey = '';
    const read = autoStopOn();
    if (read) ensureCore(read);
  };

  const enqueue = <T>(work: () => Promise<T>): Promise<T> => {
    const run = chain.then(work);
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
    entry.takeoverAfter === undefined &&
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

  /** A round's target: the tracked account, writable only while this process holds a live grant. */
  const roundTarget = (entry: Tracked): WriteTarget => ({
    name: entry.account.name,
    exchange: entry.account.exchange,
    current: () => running && tracked.get(entry.account.name) === entry && env.sessionCurrent(),
    mayWrite: () => writable(entry),
    noteAction: (text) => (entry.lastAction = { text, at: now() }),
  });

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
  const drive = async (target: WriteTarget, first: AutoStopStep, extra: readonly string[]): Promise<FinishedStep> => {
    const { name, exchange } = target;
    const driven = core;
    let step = first;
    let stopped = false;
    for (let steps = 0; !('finished' in step); steps++) {
      drainEvents();
      if (!core || core !== driven) return { finished: true };
      if (steps > MAX_RUN_STEPS) {
        rebuildCore(`a run on ${name} did not end after ${MAX_RUN_STEPS} steps`);
        return { finished: true };
      }
      let result: AutoStopSendResult;
      if (stopped || (!isWait(step) && !target.mayWrite())) {
        // once stopped, every later step is answered without a write or a wait, until the crate ends the run
        stopped = true;
        result = { kind: 'accountChanged' };
      } else if (isWait(step)) {
        await sleep(step.wait);
        result = { kind: 'poll' };
      } else {
        result = await execute(target, (step as SendStep).send);
        if (result.kind === 'accountChanged') stopped = true;
      }
      if (!core || core !== driven) return { finished: true };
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
    let first: AutoStopStep;
    try {
      first = core.beginRound({
        account: name,
        owner: env.owner(),
        lifetime: env.lifetime(),
        view: storeViewOf(name, entry.account.exchange, plannedStops),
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

  /** `release: 'keep'` leaves the lease contender in place for another account name to take over. */
  const untrack = (name: string, release: boolean | 'keep'): void => {
    const entry = tracked.get(name);
    if (!entry) return;
    tracked.delete(name);
    clearTimeout(entry.debounce);
    entry.unsubscribe();
    if (release !== 'keep') env.leases.leave(name, release);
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
      const live = env.leases.noteFrame(account.name, store.socketHealth as PrivateSocketHealth | undefined);
      if (entry.takeoverAfter !== undefined) {
        // the first live frame after the settle is the one this device plans from
        if (live && now() >= entry.takeoverAfter) {
          entry.takeoverAfter = undefined;
          entry.lastOrders = store.orders;
          entry.lastPositions = store.positions;
          scheduleRound(account.name, 0);
        }
        return;
      }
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
    };
    tracked.set(account.name, entry);
    contendFor(entry);
  };

  /** Every grant is a takeover: another device may have written just before it lapsed or released. */
  const contendFor = (entry: Tracked): void =>
    env.leases.contend(entry.account.name, entry.leaseKey, {
      onGranted: () => {
        entry.takeoverAfter = now() + TAKEOVER_SETTLE_MS;
      },
      onLost: () => {
        entry.takeoverAfter = undefined;
      },
    });

  const sync = (): void => {
    if (!running) return;
    const read = autoStopOn();
    if (!read) {
      for (const name of [...tracked.keys()]) untrack(name, true);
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
    // one maintainer per venue account: two saved accounts on one key would place two stops
    const byKey = new Map<string, MaintainedAccount>();
    const nextDuplicates = new Map<string, string>();
    for (const account of [...accounts].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))) {
      const leaseKey = autoStopLeaseKey(account.accountConfig);
      if (!leaseKey) continue;
      const first = byKey.get(leaseKey);
      if (first) nextDuplicates.set(account.name, first.name);
      else byKey.set(leaseKey, account);
    }
    for (const [name, of] of nextDuplicates)
      if (duplicates.get(name) !== of)
        env.warn(`Auto stop loss: ${name} trades the same venue account as ${of}, so only ${of} maintains it.`);
    duplicates = nextDuplicates;
    const live = new Set([...byKey.values()].map((account) => account.name));
    for (const [leaseKey, account] of byKey) {
      // the key moved to another saved account: hand the lease over without a release another device could take
      const previous = [...tracked.values()].find(
        (entry) => entry.leaseKey === leaseKey && entry.account.name !== account.name && !live.has(entry.account.name),
      );
      if (previous && !tracked.has(account.name)) {
        untrack(previous.account.name, 'keep');
        env.leases.rename(previous.account.name, account.name);
      }
      track(account, leaseKey);
    }
    for (const name of [...tracked.keys()]) if (!live.has(name)) untrack(name, true);
    // the host cannot write on out-of-date settings: hand the lease to a device that can, and claim again once current
    const canWrite = env.settingsCurrent() && env.sessionCurrent();
    for (const name of tracked.keys()) {
      if (canWrite) env.leases.resume(name);
      else env.leases.pause(name);
    }
  };

  const active: AutoStopDriver['active'] = (exchange, account, symbol, side) => {
    if (!running || !core || !env.sessionCurrent()) return false;
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (!market) return false;
    try {
      return core.active({ account, market, exchangeName: exchange.name, side });
    } catch {
      return false;
    }
  };

  const tightenThenAdmit: AutoStopDriver['tightenThenAdmit'] = async ({
    exchange,
    account,
    symbol,
    order,
    buildInput,
  }) => {
    if (!running || !core) throw new Error('auto stop loss is not running in this CLI session');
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
      // the sending device tightens whatever its lease standing, never on out-of-date settings
      mayWrite: () => running && epochCurrent() && env.settingsCurrent(),
      noteAction: (text) => {
        const entry = tracked.get(account);
        if (entry) entry.lastAction = { text, at: now() };
      },
    };
    const work = enqueue(async (): Promise<CliAdmitOutcome | undefined> => {
      if (state === 'gaveUp') return undefined;
      state = 'started';
      clearTimeout(timer);
      if (!core) throw new Error('auto stop loss is not running in this CLI session');
      const first = core.beginTighten({
        account,
        owner: env.owner(),
        lifetime: env.lifetime(),
        order,
        trade: buildInput().trade,
        view: storeViewOf(account, exchange, plannedStops, [symbol]),
        now: now(),
        settingsCurrent: env.settingsCurrent(),
        settingsBehindPush: env.settingsBehindPush?.() === true,
      });
      const last = await drive(target, first, [symbol]);
      if (last.refused) return { kind: 'refused', message: last.refused.text };
      if (last.retired || !target.current())
        throw new Error('your login changed while auto stop loss was moving the stop');
      if (!core) throw new Error('auto stop loss stopped while this order waited');
      // built and admitted with nothing awaited between: the gate applies the outcome at once
      return core.admitOrder({ ...buildInput(), at: now() });
    });
    const outcome = await Promise.race([work, timeout]);
    return outcome ?? (await timeout);
  };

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
      duplicates = new Map();
      try {
        core?.free();
      } catch {
        // already freed
      }
      core = undefined;
      coreSettingsKey = '';
    },
    sync,
    status: () => ({
      available: core !== undefined,
      accounts: [
        ...[...tracked.values()].map((entry) => ({
          account: entry.account.name,
          standing: env.leases.standing(entry.account.name),
          ...(entry.lastAction ? { lastAction: entry.lastAction } : {}),
        })),
        ...[...duplicates].map(([account, of]) => ({ account, standing: 'pending' as const, duplicateOf: of })),
      ],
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
