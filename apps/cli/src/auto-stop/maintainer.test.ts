import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import { OrderSide, type Order } from '@tealstreet/safe-cex/src/types';
import type { AutoStopAction, AutoStopCore, AutoStopSendResult, AutoStopStep } from './core';
import type { GatewayFrame, GatewayStatus } from './gateway';
import {
  autoStopDeviceId,
  autoStopLeaseKey,
  createAutoStopLeases,
  LEASE_HEARTBEAT_MS,
  type AutoStopLeases,
} from './lease';
import {
  createAutoStopDriver,
  frozenChange,
  type AutoStopDriver,
  type CliAdmitInput,
  type FrozenWriteOutcome,
} from './maintainer';
import {
  noteCliFill,
  resetCliLedgers,
  symbolsWithUnprovenFills,
} from '@tealstreet/cli-core/src/order/enforcedRisk/ledger';
import { setEnforcedRiskPolicy, type CliAdmitOutcome } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';

/** Set, the ledger's fill read fails, as when the crate refuses a step. */
const ledgerFault = vi.hoisted(() => ({ error: undefined as Error | undefined }));
vi.mock('@tealstreet/cli-core/src/order/enforcedRisk/ledger', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tealstreet/cli-core/src/order/enforcedRisk/ledger')>();
  return {
    ...actual,
    unprovenCliFills: (...args: Parameters<typeof actual.unprovenCliFills>) => {
      if (ledgerFault.error) throw ledgerFault.error;
      return actual.unprovenCliFills(...args);
    },
  };
});

/**
 * TEAL-751: the CLI maintains Auto SL only while it holds the account's news-gateway lease, and hands it to a
 * browser the moment one is seen. The gateway below applies the real grant rule (`maintainer_lease.rs`): no live
 * lease, the same device renewing, or a visible claimer taking it from a hidden holder; a lease lapses 8 s after
 * its holder's last claim.
 */

const LEASE_TTL_MS = 8_000;
const LATENCY_MS = 20;
const CLI = 'cli-device';
const BROWSER = 'browser-device';

class FakeNewsGateway {
  holder: { device: string; visible: boolean; lastClaim: number } | null = null;
  /** While false the gateway answers nothing (a stalled pod). */
  answering = true;
  private status: GatewayStatus = 'authed';
  private frameListeners = new Set<(frame: GatewayFrame) => void>();
  private statusListeners = new Set<(status: GatewayStatus) => void>();
  readonly sent: GatewayFrame[] = [];

  /** What the CLI's lease client sees: one authed socket. */
  readonly socket = {
    send: (frame: GatewayFrame) => {
      if (this.status !== 'authed') return false;
      this.sent.push(frame);
      if (frame.type === 'lease.claim')
        this.claim(String(frame.device), frame.visible === true, String(frame.account), true);
      if (frame.type === 'lease.release') this.release(String(frame.device), String(frame.account));
      return true;
    },
    subscribeFrames: (_prefix: string, listener: (frame: GatewayFrame) => void) => {
      this.frameListeners.add(listener);
      return () => this.frameListeners.delete(listener);
    },
    subscribeStatus: (listener: (status: GatewayStatus) => void) => {
      this.statusListeners.add(listener);
      return () => this.statusListeners.delete(listener);
    },
    status: () => this.status,
    restart: () => {
      this.setStatus('closed');
      this.setStatus('authed');
    },
  };

  private live(): boolean {
    return this.holder !== null && Date.now() - this.holder.lastClaim < LEASE_TTL_MS;
  }

  private toCli(frame: GatewayFrame) {
    setTimeout(() => {
      for (const listener of [...this.frameListeners]) listener(frame);
    }, LATENCY_MS);
  }

  claim(device: string, visible: boolean, account: string, fromCli: boolean): void {
    if (!this.answering) return;
    const before = this.live() ? this.holder!.device : null;
    const grant =
      !this.live() || this.holder!.device === device || (visible && !this.holder!.visible && before !== device);
    if (grant) this.holder = { device, visible, lastClaim: Date.now() };
    const holder = this.holder!.device;
    // the claimer's answer names the expiry; a holder change reaches every socket of the user
    if (fromCli)
      this.toCli({
        type: 'lease.state',
        account,
        holder,
        expiresInMs: LEASE_TTL_MS - (Date.now() - this.holder!.lastClaim),
      });
    else if (holder !== before) this.toCli({ type: 'lease.state', account, holder });
  }

  release(device: string, account: string): void {
    if (this.holder?.device !== device) return;
    this.holder = null;
    this.toCli({ type: 'lease.state', account, holder: null });
  }

  setStatus(status: GatewayStatus): void {
    this.status = status;
    for (const listener of [...this.statusListeners]) listener(status);
  }
}

const accountConfig = { exchange: 'bybit', name: 'main', apiKey: 'AbCdEf123', apiSecret: 's' } as ExchangeAccountConfig;
const leaseKey = autoStopLeaseKey(accountConfig)!;

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
}
const deferred = <T>(): Deferred<T> => {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
};

const stopOrder = { id: 'stop-1', symbol: 'BTCUSDT' } as Order;
const admitted = {
  kind: 'admitted',
  amount: 1,
  ledger: { sends: [], journals: [] },
  reserved: false,
} as unknown as CliAdmitOutcome;

/** A store with one open long and live private sockets; `emit` is one store frame. */
const fakeExchange = () => {
  const listeners = new Set<() => void>();
  const store = {
    orders: [] as Order[],
    positions: [{ symbol: 'BTCUSDT', side: 'long', contracts: 1, liquidationPrice: null }],
    markets: [],
    loaded: { orders: true, positions: true, positionsComplete: true, balance: true, markets: true, tickers: true },
    socketHealth: { publicHealthy: true, privateHealthy: true, publicInitialized: true, privateInitialized: true },
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  const placed: Deferred<string[]>[] = [];
  const exchange = {
    name: 'bybit',
    store,
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn(() => {
      const next = deferred<string[]>();
      placed.push(next);
      return next.promise;
    }),
    updateOrder: vi.fn(async () => ['stop-1']),
    cancelOrders: vi.fn(async () => undefined),
  };
  return {
    exchange: exchange as unknown as ExchangeLike & typeof exchange,
    placed,
    emit: () => {
      for (const listener of [...listeners]) listener();
    },
    /** An orders or positions change: a new section identity, as the frame store publishes. */
    change: () => {
      store.positions = [...store.positions];
      for (const listener of [...listeners]) listener();
    },
  };
};

/** The crate stand-in: each round places the side's stop, then moves it. */
const fakeCore = () => {
  const results: AutoStopSendResult[] = [];
  const amend = (price: number): AutoStopStep => ({
    send: { kind: 'amend', order: stopOrder, price },
    symbol: 'BTCUSDT',
    side: 'long',
  });
  const core: AutoStopCore = {
    // as the crate: a `frozen` given replaces the record, one left out keeps it
    setSettings: vi.fn((settings) => {
      if ('frozen' in settings) frozenHeld = structuredClone(settings.frozen);
      excludedHeld = structuredClone(settings.excluded);
    }),
    beginRound: vi.fn((): AutoStopStep => {
      freezeInRun?.();
      return {
        send: {
          kind: 'placeStop',
          symbol: 'BTCUSDT',
          side: OrderSide.Sell,
          price: 59_000,
          amount: 0,
          reduceOnly: true,
        },
        symbol: 'BTCUSDT',
        side: 'long',
      };
    }),
    beginTighten: vi.fn(() => {
      freezeInRun?.();
      return amend(59_500);
    }),
    resolve: vi.fn(({ result }): AutoStopStep => {
      results.push(result);
      if (result.kind !== 'done') return { finished: true };
      return results.length === 1 ? amend(59_100) : { finished: true };
    }),
    noteStore: vi.fn(() => ({ round: false, asks: [] })),
    noteSideAnswer: vi.fn(() => false),
    endMaintenance: vi.fn(),
    active: vi.fn(() => true),
    admitOrder: vi.fn(() => admitted),
    takeEvents: vi.fn(() => []),
    // a fresh copy each call, as the crate returns a parse of its record
    frozen: vi.fn(() => structuredClone(frozenHeld)),
    excluded: vi.fn(() => structuredClone(excludedHeld)),
    takeOwnedRecord: vi.fn(() => {
      const record = ownedRecorded;
      ownedRecorded = undefined;
      return record;
    }),
    free: vi.fn(),
  };
  return { core, results };
};

let gateway: FakeNewsGateway;
let leases: AutoStopLeases;
let driver: AutoStopDriver;
let venue: ReturnType<typeof fakeExchange>;
let crate: ReturnType<typeof fakeCore>;
let settingsCurrent: boolean;
/** TEAL-1054: whether the setting was read just now, and the read a stop waits for when it was not. */
let settingsConfirmed: boolean;
let confirmSettings: () => Promise<void>;
let autoStopLossOn: boolean;
let accounts: () => { name: string; exchange: ExchangeLike; accountConfig: ExchangeAccountConfig }[];
/** The core's frozen max loss record, the stored one, when settings were last read, and what was persisted. */
let frozenHeld: unknown;
/** The core's exclusions, and the stored ones the settings read returns. */
let excludedHeld: unknown;
/** An ownership record the crate made since its last drain, and the ones the driver sent. */
let ownedRecorded: unknown;
let ownedSent: unknown[];
let storedExcluded: Record<string, unknown>;
/** What the crate freezes when a round or tighten begins. */
let freezeInRun: (() => void) | undefined;
let storedFrozen: unknown;
/** Settings requests sent and the number whose answer is installed; `holdReads` keeps new reads from landing. */
let sentSeq: number;
let readSeq: number;
let holdReads: boolean;
let refreshes: number;
let persisted: Record<string, unknown>[];
/** The base each frozen write named, and the server's answers. */
let persistedBases: number[];
let frozenAnswers: FrozenWriteOutcome[];
/** The server's frozen record write counter, and the one the installed settings read carries. */
let frozenCounter: number;
let installedFrozenRevision: number;
/** Sends an ownership change; by default the server takes it. */
let persistOwned: (record: unknown) => Promise<void>;
let warn: ReturnType<typeof vi.fn<(text: string) => void>>;
let info: ReturnType<typeof vi.fn<(text: string) => void>>;
let persistFrozen: (change: Record<string, unknown>, base: number) => Promise<FrozenWriteOutcome | 'refused'>;

/** The sides a `{account: {symbol: {side: record}}}` change names, as `[account, symbol, side]`. */
const sidesOf = (change: Record<string, unknown>): string[][] =>
  Object.entries(change as Record<string, Record<string, Record<string, unknown>>>).flatMap(([account, symbols]) =>
    Object.entries(symbols).flatMap(([symbol, sides]) => Object.keys(sides).map((side) => [account, symbol, side])),
  );

/**
 * The NX route's frozen write: a record that moved since `base` (any write by anyone) takes nothing and names every
 * side; otherwise the sides are stored and the counter moves.
 */
const serverWrite = (change: Record<string, unknown>, base: number): FrozenWriteOutcome => {
  const seq = ++sentSeq;
  if (base !== frozenCounter) return { conflicts: sidesOf(change), frozenRevision: frozenCounter, seq };
  const next = structuredClone(storedFrozen ?? {}) as Record<string, Record<string, Record<string, unknown>>>;
  for (const [account, symbol, side] of sidesOf(change)) {
    const value = (change as Record<string, Record<string, Record<string, unknown>>>)[account][symbol][side];
    next[account] ??= {};
    next[account][symbol] ??= {};
    if (value === null) delete next[account][symbol][side];
    else next[account][symbol][side] = value;
  }
  storedFrozen = next;
  frozenCounter++;
  return { conflicts: [], frozenRevision: frozenCounter, seq };
};

/** Records the write, then answers it as the route does. */
const persistOnServer = async (change: Record<string, unknown>, base: number): Promise<FrozenWriteOutcome> => {
  persisted.push(change);
  persistedBases.push(base);
  const answer = serverWrite(change, base);
  frozenAnswers.push(answer);
  return answer;
};

/** A held write's answer that says only that it was taken. */
const taken = (): FrozenWriteOutcome => ({ conflicts: [], seq: ++sentSeq });

/** The held settings read lands now, carrying the server's counter. */
const landRead = () => {
  holdReads = false;
  readSeq = ++sentSeq;
  installedFrozenRevision = frozenCounter;
};
/** The REPL's simulation flag, the stored critical revision, and the exclusion forgets the driver wrote back. */
let simulating: boolean;
let storedRevision: number | undefined;
let forgets: { sides: readonly (readonly string[])[]; base: number }[];
let persistExcludedForget: (
  sides: readonly (readonly [string, string, string])[],
  base: number,
) => Promise<{ readonly forgotten: readonly (readonly string[])[] } | 'moved' | 'refused'>;

/** Advance in small steps, delivering a store frame each 500 ms, as a live private stream would. */
const run = async (ms: number) => {
  for (let elapsed = 0; elapsed < ms; elapsed += 500) {
    venue.emit();
    await vi.advanceTimersByTimeAsync(Math.min(500, ms - elapsed));
  }
};

/** As `run`, with the visible browser renewing its lease every 2 s. */
const runWhileBrowserRenews = async (ms: number) => {
  for (let elapsed = 0; elapsed < ms; elapsed += LEASE_HEARTBEAT_MS) {
    gateway.claim(BROWSER, true, leaseKey, false);
    await run(LEASE_HEARTBEAT_MS);
  }
};

// as the crate: a new core holds the exclusions it was created with
const createCore = vi.fn((settings: { excluded: unknown }) => {
  excludedHeld = structuredClone(settings.excluded);
  return crate.core;
});

beforeEach(() => {
  createCore.mockClear();
  vi.useFakeTimers();
  gateway = new FakeNewsGateway();
  venue = fakeExchange();
  crate = fakeCore();
  settingsCurrent = true;
  settingsConfirmed = true;
  confirmSettings = async () => undefined;
  autoStopLossOn = true;
  accounts = () => [{ name: 'main', exchange: venue.exchange, accountConfig }];
  frozenHeld = {};
  excludedHeld = {};
  storedExcluded = {};
  ownedRecorded = undefined;
  ownedSent = [];
  persistOwned = async (record) => {
    ownedSent.push(record);
  };
  freezeInRun = undefined;
  storedFrozen = {};
  simulating = false;
  storedRevision = undefined;
  forgets = [];
  persistExcludedForget = async (sides, base) => {
    forgets.push({ sides, base });
    return { forgotten: sides };
  };
  sentSeq = 0;
  readSeq = 0;
  holdReads = false;
  refreshes = 0;
  persisted = [];
  persistedBases = [];
  frozenAnswers = [];
  frozenCounter = 0;
  installedFrozenRevision = 0;
  persistFrozen = persistOnServer;
  warn = vi.fn();
  info = vi.fn();
  leases = createAutoStopLeases({ gateway: gateway.socket, deviceId: () => CLI });
  driver = createAutoStopDriver({
    leases,
    createCore,
    accounts: () => accounts(),
    readSettings: () => ({
      settings: autoStopLossOn ? { enabled: true, autoStopLoss: true } : { enabled: true },
      excluded: storedExcluded,
      owned: { fresh: true },
      frozen: storedFrozen,
      frozenRevision: installedFrozenRevision,
      plannedStops: {},
      revision: storedRevision,
    }),
    settingsReadSeq: () => readSeq,
    // a read lands at once unless a test holds it
    requestSettingsRead: () => {
      refreshes++;
      const target = ++sentSeq;
      if (!holdReads) {
        readSeq = target;
        installedFrozenRevision = frozenCounter;
      }
      return target;
    },
    persistFrozen: (change, base) => persistFrozen(change, base),
    persistOwned: (record) => persistOwned(record),
    persistExcludedForget: (sides, base) => persistExcludedForget(sides, base),
    simulating: () => simulating,
    settingsCurrent: () => settingsCurrent,
    settingsConfirmed: () => settingsConfirmed,
    confirmSettings: () => confirmSettings(),
    settingsProblem: () => 'the server answered 503',
    owner: () => 'user-1',
    lifetime: () => 1,
    sessionCurrent: () => true,
    warn,
    info,
  });
});

afterEach(() => {
  ledgerFault.error = undefined;
  driver.stop();
  leases.dispose();
  vi.useRealTimers();
});

/** A frozen max loss side record, and a crate stand-in step that freezes (or, with null, removes) one side. */
const record = (maxLoss: number) => ({ maxLoss, frozenAt: 1 });
const freeze = (account: string, symbol: string, side: 'long' | 'short', value: unknown) => () => {
  const all = (frozenHeld ?? {}) as Record<string, Record<string, Record<string, unknown>>>;
  all[account] ??= {};
  all[account][symbol] ??= {};
  if (value === null) delete all[account][symbol][side];
  else all[account][symbol][side] = value;
  frozenHeld = all;
};

describe('Auto SL lease key', () => {
  it('is the web autoStopLeaseKey, byte for byte (test vectors from the same formula)', () => {
    expect(autoStopLeaseKey(accountConfig)).toBe('asl:c36d25a7b490f8fdaed7ddf9c19a31039f6d35f4');
    expect(
      autoStopLeaseKey({
        exchange: 'hyperliquid',
        name: 'label is never part of it',
        testnet: true,
        apiKey: '0xabc',
        apiSecret: 'secret is never part of it',
        apiKeyIndex: '3',
        vault: '0xvault',
        subaccount: 'sub1',
        bybitSiteId: 'BRA_BTL',
        hyrotraderDemo: true,
      } as ExchangeAccountConfig),
    ).toBe('asl:b147aacf05225ab655a2d60cc0e48426fc3fd4ca');
    expect(autoStopLeaseKey({ ...accountConfig, apiKey: '' })).toBeUndefined();
  });
});

describe('Auto SL in the CLI (TEAL-751 lease handover)', () => {
  it('claims hidden, every 2 s, under the shared key', async () => {
    driver.start();
    expect(createCore).toHaveBeenCalledWith(expect.objectContaining({ excluded: {}, owned: { fresh: true } }));
    await run(4_100);
    const claims = gateway.sent.filter((f) => f.type === 'lease.claim');
    expect(claims.length).toBeGreaterThanOrEqual(2);
    expect(claims[0]).toEqual({ type: 'lease.claim', account: leaseKey, device: CLI, visible: false });
    expect(leases.standing('main')).toBe('holder');
  });

  it('a holder that sees a browser take the lease sends nothing more, even mid-pass', async () => {
    driver.start();
    await run(3_500);
    expect(leases.standing('main')).toBe('holder');
    venue.change();
    await run(1_000);
    // the round's first send is in flight at the venue
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    // a visible browser claims: the gateway grants it at once and tells the CLI
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    expect(leases.standing('main')).toBe('standby');
    venue.placed[0].resolve(['stop-1']);
    await runWhileBrowserRenews(10_000);
    // the crate learns how the send in flight ended; its next step (the amend) never runs
    expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    expect(crate.results).toEqual([{ kind: 'done', ids: ['stop-1'] }, { kind: 'accountChanged' }]);
    venue.change();
    await runWhileBrowserRenews(30_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    expect(venue.exchange.cancelOrders).not.toHaveBeenCalled();
  });

  it('a send step reached after the grant lapsed is not executed', async () => {
    driver.start();
    await run(3_500);
    venue.change();
    await run(1_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    // the gateway goes silent while the placement hangs; the grant runs out locally
    gateway.answering = false;
    await run(LEASE_TTL_MS);
    expect(leases.standing('main')).toBe('pending');
    venue.placed[0].resolve(['stop-1']);
    await run(1_000);
    expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    expect(crate.results).toEqual([{ kind: 'done', ids: ['stop-1'] }, { kind: 'accountChanged' }]);
    // a new round while still unanswered writes nothing either
    venue.change();
    await run(5_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('takes over within one claim interval of a browser release, and maintains', async () => {
    gateway.claim(BROWSER, true, leaseKey, false);
    driver.start();
    await run(3_000);
    expect(leases.standing('main')).toBe('standby');
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    const releasedAt = Date.now();
    gateway.release(BROWSER, leaseKey);
    await vi.waitFor(
      () => {
        vi.advanceTimersByTime(10);
        expect(leases.standing('main')).toBe('holder');
      },
      { interval: 0, timeout: 5_000 },
    );
    expect(Date.now() - releasedAt).toBeLessThanOrEqual(LEASE_HEARTBEAT_MS);
    // the first stop waits for the previous holder's in-flight write to show: a frame after the settle
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    await run(3_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('takes over within one claim interval of a browser lease lapsing', async () => {
    gateway.claim(BROWSER, true, leaseKey, false);
    driver.start();
    await run(3_500);
    // the browser closes without a release: its lease lapses 8 s after its last claim
    const lapsesAt = gateway.holder!.lastClaim + LEASE_TTL_MS;
    let grantedAt: number | undefined;
    for (let i = 0; i < 2_000 && grantedAt === undefined; i++) {
      venue.emit();
      await vi.advanceTimersByTimeAsync(10);
      if (gateway.holder?.device === CLI) grantedAt = Date.now();
    }
    expect(grantedAt).toBeDefined();
    expect(grantedAt! - lapsesAt).toBeLessThanOrEqual(LEASE_HEARTBEAT_MS);
  });

  it('a device that never holds the lease never writes', async () => {
    gateway.claim(BROWSER, true, leaseKey, false);
    driver.start();
    for (let i = 0; i < 20; i++) {
      // the browser keeps renewing; the CLI sees fills and order changes throughout
      venue.change();
      await runWhileBrowserRenews(LEASE_HEARTBEAT_MS);
    }
    expect(leases.standing('main')).toBe('standby');
    expect(crate.core.beginRound).not.toHaveBeenCalled();
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    expect(venue.exchange.cancelOrders).not.toHaveBeenCalled();
  });

  it('writes nothing while the settings read is not current, even as holder', async () => {
    settingsCurrent = false;
    driver.start();
    await run(4_500);
    expect(leases.standing('main')).toBe('holder');
    venue.change();
    await run(5_000);
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
  });

  describe('the last check before a stop goes out (TEAL-1054)', () => {
    /** The read a stop waits for, answered after `ms` with what `answer` does to this process's settings. */
    const readTakes = (ms: number, answer: () => void) => {
      settingsConfirmed = false;
      confirmSettings = vi.fn(async () => {
        await new Promise((resolve) => setTimeout(resolve, ms));
        answer();
      });
    };

    it('asks again when the setting was not just read, then places the stop', async () => {
      readTakes(150, () => (settingsConfirmed = true));
      driver.start();
      await run(4_500);
      expect(confirmSettings).toHaveBeenCalledTimes(1);
      expect(venue.exchange.placeOrder).toHaveBeenCalled();
    });

    it('places nothing when that read finds Auto SL off', async () => {
      readTakes(150, () => {
        settingsConfirmed = true;
        autoStopLossOn = false;
      });
      driver.start();
      await run(4_500);
      expect(confirmSettings).toHaveBeenCalled();
      expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    });

    it('places nothing when it goes unanswered, says so once, and places once a read lands', async () => {
      readTakes(1_000, () => undefined);
      driver.start();
      await run(12_000);
      expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
      const told = warn.mock.calls.filter(([text]) => /places and moves no stop on main for now/.test(String(text)));
      expect(told).toHaveLength(1);
      settingsConfirmed = true;
      await run(4_000);
      expect(venue.exchange.placeOrder).toHaveBeenCalled();
    });

    /** Another device maintains, so no round of this one is in the opening's way. */
    const standby = async () => {
      gateway.claim(BROWSER, true, leaseKey, false);
      driver.start();
      await run(3_500);
    };
    /** The trader's opening; how long it took, in 50 ms steps, and what came of it. */
    const open = async () => {
      const input = {
        order: { symbol: 'BTCUSDT', side: OrderSide.Buy, type: 'market', amount: 1 },
        trade: { exchangeName: 'bybit' },
      };
      let outcome: unknown;
      void driver
        .tightenThenAdmit({
          exchange: venue.exchange,
          account: 'main',
          inputOf: () => input as never,
          apply: (admit) => admit,
        })
        .then(
          (answer) => (outcome = answer),
          (error: unknown) => (outcome = error),
        );
      let took = 0;
      for (; took < 3_000 && outcome === undefined; took += 50) await vi.advanceTimersByTimeAsync(50);
      return { took, outcome };
    };

    it('an opening that needs a stop moved waits for one read at most, and goes when it is not answered', async () => {
      await standby();
      let answered: Promise<void> | undefined;
      settingsConfirmed = false;
      confirmSettings = vi.fn(() => (answered ??= new Promise((resolve) => setTimeout(resolve, 1_000))));
      vi.mocked(venue.exchange.updateOrder!).mockClear();
      const { took, outcome } = await open();
      expect(outcome).toBe(admitted);
      expect(venue.exchange.updateOrder).toHaveBeenCalled();
      expect(took).toBeLessThanOrEqual(1_050);
      expect(vi.mocked(confirmSettings).mock.invocationCallOrder[0]).toBeLessThan(
        vi.mocked(crate.core.beginTighten).mock.invocationCallOrder[0],
      );
    });

    it('an opening that needs none waits for nothing', async () => {
      await standby();
      vi.mocked(crate.core.beginTighten).mockReturnValue({ finished: true });
      settingsConfirmed = false;
      confirmSettings = vi.fn(() => new Promise<void>(() => undefined));
      const { took, outcome } = await open();
      expect(outcome).toBe(admitted);
      expect(took).toBeLessThanOrEqual(50);
    });

    it('an opening whose read finds Auto SL off moves no stop', async () => {
      await standby();
      vi.mocked(venue.exchange.updateOrder!).mockClear();
      readTakes(150, () => {
        settingsConfirmed = true;
        autoStopLossOn = false;
      });
      const { outcome } = await open();
      expect(outcome).toMatchObject({ kind: 'refused', message: expect.stringMatching(/turned off while this order/) });
      expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    });

    it('a cancel waits for no answer', async () => {
      readTakes(1_000, () => undefined);
      vi.mocked(crate.core.beginRound).mockReturnValue({
        send: { kind: 'cancel', orders: [stopOrder] },
        symbol: 'BTCUSDT',
        side: 'long',
      } as never);
      driver.start();
      await run(4_500);
      expect(venue.exchange.cancelOrders).toHaveBeenCalled();
      expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    });

    it('asks nothing when the setting was just read', async () => {
      confirmSettings = vi.fn(async () => undefined);
      driver.start();
      await run(4_500);
      expect(venue.exchange.placeOrder).toHaveBeenCalled();
      expect(confirmSettings).not.toHaveBeenCalled();
    });
  });

  it('stands down when the socket drops, and releases on stop', async () => {
    driver.start();
    await run(3_500);
    expect(leases.standing('main')).toBe('holder');
    gateway.setStatus('closed');
    expect(leases.standing('main')).toBe('pending');
    gateway.setStatus('authed');
    await run(1_000);
    expect(leases.standing('main')).toBe('holder');
    driver.stop();
    expect(gateway.sent.at(-1)).toEqual({ type: 'lease.release', account: leaseKey, device: CLI });
    expect(gateway.holder).toBeNull();
  });

  it('releases once and stops claiming while the private stream is silent, then claims again on frames', async () => {
    driver.start();
    await run(3_500);
    expect(leases.standing('main')).toBe('holder');
    // no store frames for longer than 10 s
    await vi.advanceTimersByTimeAsync(12_000);
    expect(gateway.holder).toBeNull();
    const claimsWhileStale = gateway.sent.filter((f) => f.type === 'lease.claim').length;
    await vi.advanceTimersByTimeAsync(6_000);
    expect(gateway.sent.filter((f) => f.type === 'lease.claim').length).toBe(claimsWhileStale);
    expect(leases.standing('main')).toBe('pending');
    await run(1_000);
    expect(leases.standing('main')).toBe('holder');
  });

  it('a ledger step that fails in the store listener is warned about and ends nothing', async () => {
    driver.start();
    await run(3_500);
    ledgerFault.error = new Error('cliGate: no such leg');
    expect(() => venue.change()).not.toThrow();
    expect(warn.mock.calls.join('\n')).toContain('could not follow main: cliGate: no such leg');
    ledgerFault.error = undefined;
    await run(1_000);
    // the round that change asked for still ran
    expect(venue.exchange.placeOrder).toHaveBeenCalled();
  });

  it('a pre-entry tighten runs on the sending device while another holds the lease, then admits', async () => {
    gateway.claim(BROWSER, true, leaseKey, false);
    driver.start();
    await run(3_500);
    expect(leases.standing('main')).toBe('standby');
    const input = {
      order: { symbol: 'BTCUSDT', side: OrderSide.Buy, type: 'market', amount: 1 },
      trade: { exchangeName: 'bybit' },
    } as unknown as CliAdmitInput;
    await expect(
      driver.tightenThenAdmit({
        exchange: venue.exchange,
        account: 'main',
        inputOf: () => input as never,
        apply: (outcome) => outcome,
      }),
    ).resolves.toEqual(admitted);
    expect(venue.exchange.updateOrder).toHaveBeenCalledWith({ order: stopOrder, update: { price: 59_500 } });
    expect(crate.core.beginTighten).toHaveBeenCalledWith(
      expect.objectContaining({
        account: 'main',
        owner: 'user-1',
        lifetime: 1,
        order: input.order,
        trade: input.trade,
      }),
    );
    expect(crate.core.admitOrder).toHaveBeenCalledWith(expect.objectContaining({ order: input.order }));
    // background rounds still need the lease: nothing placed
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
  });

  it('a pre-entry tighten waits for current settings, then refuses with why they are not', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(3_500);
    await driver.idle();
    venue.exchange.updateOrder.mockClear();
    settingsCurrent = false;
    const input = { order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {} } as unknown as CliAdmitInput;
    const open = () =>
      driver.tightenThenAdmit({
        exchange: venue.exchange,
        account: 'main',
        inputOf: () => input as never,
        apply: (outcome) => outcome,
      });
    const refused = open();
    await vi.advanceTimersByTimeAsync(5_100);
    await expect(refused).resolves.toEqual({
      kind: 'refused',
      message:
        'Not sent. Auto stop loss could not read your current settings: the server answered 503. Try again in a moment.',
    });
    expect(crate.core.beginTighten).not.toHaveBeenCalled();
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
    expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    // a read that lands meanwhile lets it go
    const waiting = open();
    await vi.advanceTimersByTimeAsync(1_000);
    settingsCurrent = true;
    await vi.advanceTimersByTimeAsync(100);
    await expect(waiting).resolves.toEqual(admitted);
  });

  it('a pre-entry tighten waits for a running round, serialized with it', async () => {
    // the grant's own round is out at the venue
    driver.start();
    await run(3_500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    const input = { order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {} } as unknown as CliAdmitInput;
    let settled = false;
    const pending = driver
      .tightenThenAdmit({
        exchange: venue.exchange,
        account: 'main',
        inputOf: () => input as never,
        apply: (outcome) => outcome,
      })
      .then((outcome) => {
        settled = true;
        return outcome;
      });
    await vi.advanceTimersByTimeAsync(100);
    expect(settled).toBe(false);
    expect(crate.core.beginTighten).not.toHaveBeenCalled();
    venue.placed[0].resolve(['stop-1']);
    await expect(pending).resolves.toEqual(admitted);
    // and one held past the wait refuses without running later
    venue.change();
    await run(1_000);
    const late = driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => input as never,
      apply: (outcome) => outcome,
    });
    await vi.advanceTimersByTimeAsync(5_100);
    await expect(late).resolves.toMatchObject({ kind: 'refused' });
    const tightens = vi.mocked(crate.core.beginTighten).mock.calls.length;
    venue.placed[1].resolve(['stop-2']);
    await driver.idle();
    expect(vi.mocked(crate.core.beginTighten).mock.calls.length).toBe(tightens);
  });

  it('places a stop with the venue-minted client id carrying the crate auto stop tag', async () => {
    setEnforcedRiskPolicy((op, raw) =>
      op === 'tagAutoStopClientOrderId'
        ? JSON.stringify({ ok: `tagged-${JSON.parse(raw).minted}` })
        : JSON.stringify({ error: op }),
    );
    (venue.exchange as unknown as { mintClientOrderId: () => string }).mintClientOrderId = () => 'minted1';
    driver.start();
    await run(3_500);
    venue.change();
    await run(1_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledWith(
      expect.objectContaining({ clientOrderId: 'tagged-minted1', reduceOnly: true, triggerPrice: 59_000 }),
    );
    setEnforcedRiskPolicy(undefined);
  });
});

describe('Auto SL admission and lease hardening (review of #4355)', () => {
  const opening = (held: () => number) => () =>
    ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: held() }) as never;

  it('admits queued openings one at a time, each reading the store after the one before it held', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(3_500);
    await driver.idle();
    let held = 0;
    const seen: number[] = [];
    vi.mocked(crate.core.admitOrder).mockImplementation((input: unknown) => {
      seen.push((input as { held: number }).held);
      return admitted;
    });
    const request = () =>
      driver.tightenThenAdmit({
        exchange: venue.exchange,
        account: 'main',
        inputOf: opening(() => held),
        apply: (outcome) => {
          held += 1;
          return outcome;
        },
      });
    await Promise.all([request(), request()]);
    // the second never admitted against the empty ledger the first had already spent
    expect(seen).toEqual([0, 1]);
  });

  it('retires the maintainer as soon as Auto SL reads off, so no opening is admitted under it', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(3_500);
    await driver.idle();
    autoStopLossOn = false;
    expect(driver.active(venue.exchange, 'main', 'BTCUSDT', 'long')).toBe(false);
    expect(crate.core.free).toHaveBeenCalled();
    await expect(
      driver.tightenThenAdmit({
        exchange: venue.exchange,
        account: 'main',
        inputOf: opening(() => 0),
        apply: (outcome) => outcome,
      }),
    ).rejects.toThrow(/not running/);
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
  });

  it('refuses an opening whose Auto SL was turned off while it waited for its tighten', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(3_500);
    await driver.idle();
    venue.exchange.updateOrder.mockImplementationOnce(async () => {
      autoStopLossOn = false;
      return ['stop-1'];
    });
    await expect(
      driver.tightenThenAdmit({
        exchange: venue.exchange,
        account: 'main',
        inputOf: opening(() => 0),
        apply: (outcome) => outcome,
      }),
    ).resolves.toMatchObject({ kind: 'refused', message: expect.stringMatching(/turned off/) });
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
  });

  it('contends once for a venue account two labels share', async () => {
    accounts = () => [
      { name: 'main', exchange: venue.exchange, accountConfig },
      { name: 'alias', exchange: venue.exchange, accountConfig: { ...accountConfig, name: 'alias' } },
    ];
    driver.start();
    await run(3_500);
    expect(leases.contending()).toEqual(['main']);
  });

  it('ends a round whose grant was lost and taken back while its write was out', async () => {
    driver.start();
    await run(3_500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    // a visible browser takes the lease, then lets it go: the CLI holds a NEW grant
    gateway.claim(BROWSER, true, leaseKey, false);
    await run(500);
    expect(leases.standing('main')).toBe('standby');
    gateway.release(BROWSER, leaseKey);
    await run(LEASE_HEARTBEAT_MS + 500);
    expect(leases.standing('main')).toBe('holder');
    venue.placed[0].resolve(['stop-1']);
    await run(500);
    // the old round's next write (the amend to 59,100) never goes out under the new grant
    expect(venue.exchange.updateOrder).not.toHaveBeenCalledWith(expect.objectContaining({ update: { price: 59_100 } }));
  });

  it('gives every REPL process its own lease device', () => {
    expect(autoStopDeviceId()).not.toBe(autoStopDeviceId());
  });
});

describe('Auto SL lease answers (review of #4355)', () => {
  /** A socket whose answers the test delivers by hand. */
  const manualGateway = () => {
    const frames = new Set<(frame: GatewayFrame) => void>();
    const statuses = new Set<(status: GatewayStatus) => void>();
    let status: GatewayStatus = 'authed';
    const claims: number[] = [];
    const socket = {
      send: (frame: GatewayFrame) => {
        if (status !== 'authed') return false;
        if (frame.type === 'lease.claim') claims.push(Date.now());
        return true;
      },
      subscribeFrames: (_prefix: string, listener: (frame: GatewayFrame) => void) => {
        frames.add(listener);
        return () => frames.delete(listener);
      },
      subscribeStatus: (listener: (status: GatewayStatus) => void) => {
        statuses.add(listener);
        return () => statuses.delete(listener);
      },
      status: () => status,
      restart: vi.fn(() => {
        status = 'closed';
        for (const listener of [...statuses]) listener(status);
        status = 'authed';
        for (const listener of [...statuses]) listener(status);
      }),
    };
    const deliver = (frame: GatewayFrame) => {
      for (const listener of [...frames]) listener(frame);
    };
    return { socket, claims, deliver };
  };

  /** Advance with a live private frame every 500 ms, so the contender keeps claiming. */
  const live = async (lease: AutoStopLeases, ms: number) => {
    for (let elapsed = 0; elapsed < ms; elapsed += 500) {
      lease.noteFrame('main', { privateHealthy: true, privateInitialized: true });
      await vi.advanceTimersByTimeAsync(500);
    }
  };

  it('never credits a delayed answer to a later claim than the one it answered', async () => {
    const gw = manualGateway();
    const lease = createAutoStopLeases({ gateway: gw.socket, deviceId: () => CLI });
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    await live(lease, 12_500);
    expect(gw.claims.length).toBeGreaterThanOrEqual(6);
    // the answers to the first three claims arrive only now: each grant ran out long ago
    for (let i = 0; i < 3; i++) gw.deliver({ type: 'lease.state', account: leaseKey, holder: CLI, expiresInMs: 8_000 });
    expect(lease.standing('main')).not.toBe('holder');
    lease.dispose();
  });

  // review of 71a50e05 (Codex 7): a wall clock set back must not stretch a grant past the gateway's
  it('ends a grant on the monotonic clock even when the wall clock is set back', () => {
    const gw = manualGateway();
    let wall = 1_000_000;
    let mono = 0;
    const lease = createAutoStopLeases({
      gateway: gw.socket,
      deviceId: () => CLI,
      now: () => wall,
      monotonicNow: () => mono,
    });
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    lease.noteFrame('main', { privateHealthy: true, privateInitialized: true });
    gw.deliver({ type: 'lease.state', account: leaseKey, holder: CLI, expiresInMs: 8_000 });
    expect(lease.standing('main')).toBe('holder');
    // 9 s pass, during which the clock was set back 30 s: the gateway's grant is over
    mono += 9_000;
    wall += 9_000 - 30_000;
    expect(lease.standing('main')).not.toBe('holder');
    lease.dispose();
  });

  it("credits a departed contender's answer to its own claim, never to its replacement", async () => {
    const gw = manualGateway();
    const lease = createAutoStopLeases({ gateway: gw.socket, deviceId: () => CLI });
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    await live(lease, 1_500);
    // the account leaves and returns on the same socket while its first claims are unanswered
    await vi.advanceTimersByTimeAsync(6_400);
    lease.leave('main', false);
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    await vi.advanceTimersByTimeAsync(200);
    // the answer to the very first claim arrives: its 8 s grant is already over
    gw.deliver({ type: 'lease.state', account: leaseKey, holder: CLI, expiresInMs: 8_000 });
    expect(lease.standing('main')).not.toBe('holder');
    lease.dispose();
  });

  it("never credits a released contender's answer to its replacement, even while that grant would still run", async () => {
    const gw = manualGateway();
    const lease = createAutoStopLeases({ gateway: gw.socket, deviceId: () => CLI });
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    lease.noteFrame('main', { privateHealthy: true, privateInitialized: true });
    await vi.advanceTimersByTimeAsync(1_000);
    // released and re-added on the same socket; the first claim's answer arrives a second later
    lease.leave('main', true);
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    await vi.advanceTimersByTimeAsync(1_000);
    gw.deliver({ type: 'lease.state', account: leaseKey, holder: CLI, expiresInMs: 8_000 });
    expect(lease.standing('main')).not.toBe('holder');
    // the replacement's own answer is what counts
    gw.deliver({ type: 'lease.state', account: leaseKey, holder: CLI, expiresInMs: 8_000 });
    expect(lease.standing('main')).toBe('holder');
    lease.dispose();
  });

  it('grants nothing for a claim answered after a stale-stream release, and keeps later answers in order', async () => {
    const gw = manualGateway();
    const lease = createAutoStopLeases({ gateway: gw.socket, deviceId: () => CLI });
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    lease.noteFrame('main', { privateHealthy: true, privateInitialized: true });
    const grant = () => gw.deliver({ type: 'lease.state', account: leaseKey, holder: CLI, expiresInMs: 8_000 });
    // claims at 0, 2, 4 and 6 s are answered; the 8 s renewal's answer is delayed
    grant();
    for (let i = 0; i < 3; i++) {
      await vi.advanceTimersByTimeAsync(LEASE_HEARTBEAT_MS);
      grant();
    }
    await vi.advanceTimersByTimeAsync(LEASE_HEARTBEAT_MS);
    expect(gw.claims).toHaveLength(5);
    // 10 s with no private frame: the CLI releases
    await vi.advanceTimersByTimeAsync(LEASE_HEARTBEAT_MS);
    expect(lease.standing('main')).toBe('pending');
    // a frame at 10.1 s resumes the same contender, which claims again
    await vi.advanceTimersByTimeAsync(100);
    lease.noteFrame('main', { privateHealthy: true, privateInitialized: true });
    expect(gw.claims).toHaveLength(6);
    // the old renewal's answer at 10.2 s predates the release
    await vi.advanceTimersByTimeAsync(100);
    grant();
    expect(lease.standing('main')).not.toBe('holder');
    // the answer to the claim at 10.1 s is matched to it, in order
    grant();
    expect(lease.standing('main')).toBe('holder');
    lease.dispose();
  });

  it('restarts the socket when an answer cannot be matched to its claim', async () => {
    const gw = manualGateway();
    const lease = createAutoStopLeases({ gateway: gw.socket, deviceId: () => CLI });
    lease.contend('main', leaseKey, { onGranted: vi.fn(), onLost: vi.fn() });
    await live(lease, 1_000);
    gw.deliver({ type: 'lease.error', code: 'rate_limited' });
    expect(gw.socket.restart).toHaveBeenCalledTimes(1);
    expect(lease.standing('main')).toBe('pending');
    lease.dispose();
  });
});

describe('Auto SL frozen max loss across devices (TEAL-726, review of #4355)', () => {
  const lastFrozenSet = () =>
    vi
      .mocked(crate.core.setSettings)
      .mock.calls.map(([settings]) => settings)
      .filter((settings) => 'frozen' in settings)
      .at(-1)?.frozen;

  it('a new holder writes nothing until a settings read sent after its grant has landed', async () => {
    holdReads = true;
    driver.start();
    await run(3_000);
    expect(leases.standing('main')).toBe('holder');
    expect(refreshes).toBeGreaterThanOrEqual(1);
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    landRead();
    await run(2_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('a device taking the lease prices from the frozen record the previous holder stored', async () => {
    gateway.claim(BROWSER, true, leaseKey, false);
    driver.start();
    await run(3_000);
    expect(leases.standing('main')).toBe('standby');
    // the browser froze a side while it held the lease; this core still holds none
    storedFrozen = { main: { BTCUSDT: { long: record(400) } } };
    gateway.release(BROWSER, leaseKey);
    await run(3_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    expect(lastFrozenSet()).toEqual({ main: { BTCUSDT: { long: record(400) } } });
    const setBeforeWrite = vi.mocked(crate.core.setSettings).mock.invocationCallOrder.at(-1)!;
    expect(setBeforeWrite).toBeLessThan(vi.mocked(crate.core.beginRound).mock.invocationCallOrder.at(-1)!);
  });

  it('stores the side a round froze, and keeps it over a read that predates the write', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    // the read after the write is held: the installed one predates it
    holdReads = true;
    const stale = storedFrozen;
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toEqual([{ main: { BTCUSDT: { long: record(300) } } }]);
    // the installed read still has none; the next run keeps the change rather than reverting to it
    const fresh = storedFrozen;
    storedFrozen = stale;
    freezeInRun = undefined;
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(300) } } });
    // the read sent after the write lands with it, and the change is the stored record from then on
    storedFrozen = fresh;
    landRead();
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(300) } } });
    expect(persisted).toHaveLength(1);
  });

  it("sends only the sides this process changed, so another device's side on the same account stays", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    // another device recorded an ETH short on the same account, then this holder freezes BTC
    storedFrozen = { main: { ETHUSDT: { short: record(200) } } };
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toEqual([{ main: { BTCUSDT: { long: record(300) } } }]);
    expect(frozenHeld).toEqual({ main: { ETHUSDT: { short: record(200) }, BTCUSDT: { long: record(300) } } });
  });

  it('coalesces changes made while a write is out and sends them after it settles', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change) => {
      persisted.push(change);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toHaveLength(1);
    // the side flattens while the first write is out
    freezeInRun = freeze('main', 'BTCUSDT', 'long', null);
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toHaveLength(1);
    // the server stores what it takes, so the read after it shows it
    writes[0].resolve(serverWrite(persisted[0], frozenCounter));
    await vi.advanceTimersByTimeAsync(0);
    expect(persisted).toEqual([{ main: { BTCUSDT: { long: record(300) } } }, { main: { BTCUSDT: { long: null } } }]);
  });

  it("drops a round's change once its grant ended, so the next holder's freeze is never overwritten", async () => {
    // the first round freezes locally and its placement hangs; a browser takes the lease meanwhile
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    driver.start();
    await run(4_500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    expect(leases.standing('main')).toBe('standby');
    venue.placed[0].resolve(['stop-1']);
    await runWhileBrowserRenews(4_000);
    expect(persisted).toEqual([]);
  });

  it('refuses a pre-entry tighten while a takeover has not read the previous freeze', async () => {
    holdReads = true;
    driver.start();
    await run(3_000);
    expect(leases.standing('main')).toBe('holder');
    const refused = driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (outcome) => outcome,
    });
    await run(5_500);
    await expect(refused).resolves.toEqual({ kind: 'refused', message: expect.stringMatching(/taking over/) });
    expect(crate.core.beginTighten).not.toHaveBeenCalled();
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
  });

  it('drops a change the server refused as conflicting, and never sends it again', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    persistFrozen = async (change) => {
      persisted.push(change);
      return { conflicts: [['main', 'BTCUSDT', 'long']], seq: ++sentSeq };
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toEqual([{ main: { BTCUSDT: { long: record(300) } } }]);
    // the next run works from the stored record, not the refused change
    expect(frozenHeld).toEqual({});
  });

  it('splits a change too large for one write across several', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = () => {
      const row: Record<string, unknown> = {};
      for (let index = 0; index < 600; index++) row[`SYMBOL${index}USDT`] = { long: record(100 + index) };
      frozenHeld = { main: row };
    };
    venue.change();
    await run(2_000);
    await driver.idle();
    await vi.advanceTimersByTimeAsync(0);
    expect(persisted.length).toBeGreaterThan(1);
    for (const change of persisted) expect(JSON.stringify(change).length).toBeLessThan(64 * 1024);
    const sent = persisted.flatMap((change) => Object.keys((change as { main: object }).main));
    expect(new Set(sent).size).toBe(600);
  });

  it('tries a failed write again on the next run', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    let attempts = 0;
    persistFrozen = async () => {
      attempts++;
      throw new Error('the server answered 503');
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(attempts).toBe(2);
  });
});

describe('Auto SL exclusions the crate forgot (review of #4355)', () => {
  it('visits an excluded flat symbol, and no later read restores the exclusion the crate forgot', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    storedExcluded = { main: { ETHUSDT: { long: true } } };
    (venue.exchange.store as { markets: unknown[] }).markets = [
      {
        id: 'ETHUSDT',
        symbol: 'ETHUSDT',
        base: 'ETH',
        quote: 'USDT',
        active: true,
        precision: { amount: 0.001, price: 0.01 },
        limits: { amount: { min: 0.001, max: 1_000 }, leverage: { min: 1, max: 100 } },
        contractSize: 1,
        isInverse: false,
      },
    ];
    let views: { trades: Record<string, unknown> }[] = [];
    vi.mocked(crate.core.beginRound).mockImplementation((input: unknown) => {
      views.push((input as { view: { trades: Record<string, unknown> } }).view);
      // the crate sees ETHUSDT flat and forgets its exclusion
      excludedHeld = {};
      return { finished: true };
    });
    driver.start();
    await run(4_500);
    await driver.idle();
    expect(Object.keys(views[0].trades)).toContain('ETHUSDT');
    // a settings change elsewhere re-applies the read: the forgotten side stays forgotten
    vi.mocked(crate.core.setSettings).mockClear();
    autoStopLossOn = true;
    storedFrozen = { main: {} };
    views = [];
    venue.change();
    await run(2_000);
    await driver.idle();
    const applied = vi.mocked(crate.core.setSettings).mock.calls.map(([settings]) => settings.excluded);
    expect(applied.length).toBeGreaterThan(0);
    for (const excluded of applied) expect(excluded).toEqual({});
  });
});

describe('Auto SL handover hardening (review of #4355, ly48tn)', () => {
  it("lets an earlier grant's freeze no longer lie over the stored record once the lease moved", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    // a 500 freeze is sent, and its answer is held while the lease moves
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change) => {
      persisted.push(change);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toHaveLength(1);
    // a browser takes over, stores 250, and lets go; the CLI holds a new grant and its read returns 250
    freezeInRun = undefined;
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    storedFrozen = { main: { BTCUSDT: { long: record(250) } } };
    gateway.release(BROWSER, leaseKey);
    await run(6_000);
    await driver.idle();
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
    writes[0].resolve(taken());
  });

  it("a takeover lost before its read landed no longer refuses this device's openings", async () => {
    holdReads = true;
    driver.start();
    await run(1_000);
    expect(leases.standing('main')).toBe('holder');
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    expect(leases.standing('main')).toBe('standby');
    const outcome = await driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });
    expect(outcome).not.toEqual({ kind: 'refused', message: expect.stringMatching(/taking over/) });
  });

  it('stops renewing the lease while its settings cannot be read current', async () => {
    driver.start();
    await run(3_500);
    expect(leases.standing('main')).toBe('holder');
    settingsCurrent = false;
    await run(12_000);
    expect(gateway.sent.some((frame) => frame.type === 'lease.release')).toBe(true);
    expect(leases.standing('main')).not.toBe('holder');
  });
});

describe('Auto SL ownership record (review of #4355, ly48tn #8)', () => {
  it('sends the record when a round recorded a stop as its own, so the next device knows it', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    freezeInRun = () => {
      ownedRecorded = { ids: { main: { 'stop-1': 1 } } };
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    expect(ownedSent).toEqual([{ ids: { main: { 'stop-1': 1 } } }]);
    // nothing recorded since: nothing more is sent
    freezeInRun = undefined;
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(ownedSent).toHaveLength(1);
  });

  it('keeps a change that failed to send, queues the next behind it, and sends both in turn', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    let failing = true;
    persistOwned = async (record) => {
      if (failing) throw new Error('offline');
      ownedSent.push(record);
    };
    freezeInRun = () => {
      ownedRecorded = { ids: { main: { 'stop-1': 1 } } };
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    expect(ownedSent).toEqual([]);
    // a second change, recorded while the first is still unsent, must not replace it
    freezeInRun = () => {
      ownedRecorded = { ids: { main: { 'stop-2': 2 } } };
    };
    failing = false;
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(ownedSent).toEqual([{ ids: { main: { 'stop-1': 1 } } }, { ids: { main: { 'stop-2': 2 } } }]);
  });
});

describe('Auto SL frozen write size (review of #11883, beotin #5)', () => {
  it('splits a change by its UTF-8 bytes, so no write nears the route limit', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    persisted.length = 0;
    persistedBases.length = 0;
    // 300 sides on symbols of three-byte characters: about twice the batch bound in bytes, under it in characters
    freezeInRun = () => {
      for (let index = 0; index < 300; index++)
        freeze('main', `${'€'.repeat(40)}${index}`, 'long', record(index + 1))();
    };
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    await run(6_000);
    await driver.idle();
    expect(persisted.length).toBeGreaterThan(1);
    const bytes = persisted.map(
      (change, index) =>
        new TextEncoder().encode(
          JSON.stringify({
            enforcedRiskAutoStopFrozen: change,
            enforcedRiskAutoStopFrozenBase: persistedBases[index],
          }),
        ).length,
    );
    expect(Math.max(...bytes)).toBeLessThanOrEqual(32 * 1024);
    // one at a time, each naming the counter the one before it produced
    expect(persistedBases).toEqual(persistedBases.map((_, index) => persistedBases[0] + index));
    expect(frozenAnswers.every((answer) => answer.conflicts.length === 0)).toBe(true);
    const sent = persisted.flatMap((change) => Object.keys((change as Record<string, Record<string, unknown>>).main));
    expect(new Set(sent).size).toBe(300);
  });
});

describe('Auto SL gate hooks (reviews of #4355 at c107c54, S7/A2, S8/A3, A9)', () => {
  it('records an answered own entry in the core and sends the ownership change at once', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    const noteOwnEntry = vi.fn(() => {
      ownedRecorded = { entries: { main: { 'e-1': 1 } } };
    });
    (crate.core as { noteOwnEntry?: unknown }).noteOwnEntry = noteOwnEntry;
    driver.noteOwnEntry(venue.exchange, 'main', {
      symbol: 'BTCUSDT',
      side: 'long',
      trigger: 59_000,
      restless: true,
      entryIds: ['e-1'],
      mayBePlaced: true,
    });
    await driver.idle();
    expect(noteOwnEntry).toHaveBeenCalledWith(expect.objectContaining({ account: 'main', entryIds: ['e-1'] }));
    expect(ownedSent).toContainEqual({ entries: { main: { 'e-1': 1 } } });
  });

  it('refuses an opening algo while the takeover read is out, and asks the core otherwise', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const algoStart = vi.fn(() => ({ kind: 'admit' }) as never);
    (crate.core as { algoStart?: unknown }).algoStart = algoStart;
    holdReads = true;
    driver.start();
    await run(1_000);
    expect(leases.standing('main')).toBe('holder');
    const input = { input: {} as never, sendId: 's-1' } as never;
    expect(driver.algoStart(venue.exchange, 'main', input)).toEqual({
      kind: 'refused',
      message: expect.stringMatching(/taking over/),
    });
    expect(algoStart).not.toHaveBeenCalled();
    holdReads = false;
    readSeq = sentSeq;
    await run(4_000);
    await driver.idle();
    expect(driver.algoStart(venue.exchange, 'main', input)).toEqual({ kind: 'admit' });
    expect(algoStart).toHaveBeenCalledTimes(1);
  });
});

describe('an opening in the first seconds of the REPL (review of #4355)', () => {
  const market = { symbol: 'BTCUSDT' };
  const open = () =>
    driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {} }) as never,
      apply: (outcome) => outcome,
    });
  const active = () => driver.active(venue.exchange, 'main', 'BTCUSDT', 'long');

  beforeEach(() => {
    (venue.exchange.store as { markets: unknown[] }).markets = [market];
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
  });
  afterEach(() => {
    createCore.mockImplementation((settings: { excluded: unknown }) => {
      excludedHeld = structuredClone(settings.excluded);
      return crate.core;
    });
  });

  it('waits for the engine, then tightens and admits as usual', async () => {
    createCore.mockImplementation(() => 'loading' as never);
    driver.start();
    // Auto SL's from the first moment: never priced on the path without it
    expect(active()).toBe(true);
    const opening = open();
    await run(500);
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
    createCore.mockImplementation(() => crate.core);
    await run(500);
    await expect(opening).resolves.toEqual(admitted);
    expect(crate.core.beginTighten).toHaveBeenCalledTimes(1);
  });

  it('refuses with the real cause when the engine does not start in time, or cannot', async () => {
    createCore.mockImplementation(() => 'loading' as never);
    driver.start();
    const late = open();
    expect(driver.algoStart(venue.exchange, 'main', { input: {}, sendId: 's' } as never)).toEqual({
      kind: 'refused',
      message: expect.stringMatching(/still starting/),
    });
    await run(5_500);
    await expect(late).resolves.toEqual({
      kind: 'refused',
      message: expect.stringMatching(/^Not sent\. .*its engine is still loading/),
    });
    createCore.mockImplementation(() => {
      throw new Error('the asset is missing');
    });
    await expect(open()).resolves.toEqual({
      kind: 'refused',
      message: expect.stringMatching(/^Not sent\. .*the asset is missing/),
    });
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
  });

  it('admits a side Auto SL turns out not to govern without a tighten', async () => {
    createCore.mockImplementation(() => 'loading' as never);
    driver.start();
    const opening = open();
    await run(500);
    vi.mocked(crate.core.active).mockReturnValue(false);
    createCore.mockImplementation(() => crate.core);
    settingsCurrent = false;
    await run(500);
    await expect(opening).resolves.toEqual(admitted);
    expect(crate.core.beginTighten).not.toHaveBeenCalled();
  });

  it('is not claimed for Auto SL while simulating, or once the driver stopped', () => {
    simulating = true;
    driver.start();
    expect(active()).toBe(false);
    simulating = false;
    expect(active()).toBe(true);
    driver.stop();
    expect(active()).toBe(false);
  });
});

describe('the driver loops (review of #4355)', () => {
  it('re-arm after each run and leave no timer once stopped', async () => {
    let reads = 0;
    accounts = () => {
      reads++;
      return [];
    };
    driver.start();
    await vi.advanceTimersByTimeAsync(15_100);
    // at start, then every 5 s
    expect(reads).toBe(4);
    driver.stop();
    expect(vi.getTimerCount()).toBe(0);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(reads).toBe(4);
  });
});

describe('Auto SL takeover settle (review of #4355)', () => {
  it('waits for a frame after the settle before the first write, with a bounded fallback', async () => {
    driver.start();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(leases.standing('main')).toBe('holder');
    // frames before the settle, and none after it: nothing is written until the fallback
    venue.emit();
    await vi.advanceTimersByTimeAsync(8_000);
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(2_500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });
});

describe('Auto SL in simulation mode (review of #4355, S1)', () => {
  it('holds no lease and places nothing while simulation is on, and stands down when it is turned on', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    simulating = true;
    driver.start();
    await run(6_000);
    expect(gateway.sent.some((frame) => frame.type === 'lease.claim')).toBe(false);
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    // off: the next sync contends and maintains
    simulating = false;
    await run(9_000);
    await driver.idle();
    expect(leases.standing('main')).toBe('holder');
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    // on again: the lease is released for a device that maintains, and nothing more is sent
    simulating = true;
    await run(6_000);
    expect(gateway.sent.at(-1)).toEqual({ type: 'lease.release', account: leaseKey, device: CLI });
    expect(gateway.holder).toBeNull();
    venue.change();
    await run(6_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    expect(venue.exchange.updateOrder).toHaveBeenCalledTimes(1);
  });

  it('a send queued when simulation turns on never reaches the venue', async () => {
    driver.start();
    await run(3_500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    // switched on while the first send is out, before any sync
    simulating = true;
    venue.placed[0].resolve(['stop-1']);
    await vi.advanceTimersByTimeAsync(10);
    expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
    expect(crate.results).toEqual([{ kind: 'done', ids: ['stop-1'] }, { kind: 'accountChanged' }]);
  });

  it('refuses an opening rather than tighten while simulation is on', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(3_500);
    await driver.idle();
    simulating = true;
    const outcome = await driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });
    expect(outcome).toEqual({ kind: 'refused', message: expect.stringMatching(/Simulation is on/) });
    expect(crate.core.beginTighten).not.toHaveBeenCalled();
    expect(crate.core.admitOrder).not.toHaveBeenCalled();
  });
});

describe('Auto SL takeover settle needs an account observation (review of #4355, S3/A4)', () => {
  it('a ticker on a dead private stream does not end the settle', async () => {
    const health = (venue.exchange.store as { socketHealth: { privateHealthy: boolean } }).socketHealth;
    driver.start();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(leases.standing('main')).toBe('holder');
    health.privateHealthy = false;
    for (let i = 0; i < 6; i++) {
      venue.emit();
      await vi.advanceTimersByTimeAsync(500);
    }
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    // the private stream is back: its next frame ends the settle
    health.privateHealthy = true;
    venue.emit();
    await vi.advanceTimersByTimeAsync(500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('runs no round while orders are not loaded, even past the fallback', async () => {
    const loaded = (venue.exchange.store as { loaded: { orders: boolean } }).loaded;
    loaded.orders = false;
    driver.start();
    await run(12_000);
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    loaded.orders = true;
    await run(2_000);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });
});

describe('Auto SL takeover read against unsent freezes (review of #4355, S4/A6)', () => {
  const tightenOnce = () =>
    driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });

  /** A standby tighten freezes 500 and its PATCH fails; the browser then lets the lease go with `stored` saved. */
  const failedStandbyFreezeThenTakeover = async (stored: unknown) => {
    const save = persistFrozen;
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    gateway.claim(BROWSER, true, leaseKey, false);
    driver.start();
    await run(3_000);
    expect(leases.standing('main')).toBe('standby');
    persistFrozen = async () => {
      throw new Error('the server answered 503');
    };
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    await expect(tightenOnce()).resolves.toEqual(admitted);
    freezeInRun = undefined;
    persistFrozen = save;
    storedFrozen = stored;
    gateway.release(BROWSER, leaseKey);
    await run(6_000);
    await driver.idle();
    expect(crate.core.beginRound).toHaveBeenCalled();
  };

  it('drops it when the adopted side differs from what it was changed from', async () => {
    await failedStandbyFreezeThenTakeover({ main: { BTCUSDT: { long: record(250) } } });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
    expect(persisted).toEqual([]);
  });

  it('keeps it when the adopted side is still the one it was changed from', async () => {
    await failedStandbyFreezeThenTakeover({});
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(500) } } });
    expect(persisted).toEqual([{ main: { BTCUSDT: { long: record(500) } } }]);
    expect(frozenAnswers.at(-1)?.conflicts).toEqual([]);
  });
});

describe('Auto SL failed freeze write against a newer read (review of #4355 at f8d62d42)', () => {
  it('drops it when a newer read shows another device changed the side', async () => {
    const save = persistFrozen;
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    persistFrozen = async () => {
      throw new Error('the server answered 503');
    };
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = save;
    // another device saves a tighter freeze meanwhile, and the next reads carry it
    storedFrozen = { main: { BTCUSDT: { long: record(250) } } };
    frozenCounter++;
    // the CLI's periodic settings read lands with it before the retry
    readSeq = ++sentSeq;
    installedFrozenRevision = frozenCounter;
    venue.change();
    await run(6_000);
    await driver.idle();
    expect(persisted).not.toContainEqual({ main: { BTCUSDT: { long: record(500) } } });
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(250) } } });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });
});

describe('Auto SL freeze queued behind a write that did not land (review of #4355 at eac8974b)', () => {
  it("never overwrites another device's freeze once the write it was built on conflicted", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(writes).toHaveLength(1);
    // another device freezes the side while the write is out, and a second round re-freezes it here
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the first write conflicts; the read it asks for lands with the other device's freeze
    writes[0].resolve(serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0));
    await vi.advanceTimersByTimeAsync(0);
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(999) } } });
  });
});

describe('Auto SL freeze built on a write that landed (review of #4355 at 6a3574af)', () => {
  it('is checked against the read after that write, and never overwrites a freeze another device made since', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    // a second round re-freezes the side while the first write is out
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the first write lands while the settings are behind, so the second waits; another device then freezes the side
    holdReads = true;
    settingsCurrent = false;
    writes[0].resolve(serverWrite({ main: { BTCUSDT: { long: record(300) } } }, frozenCounter));
    await vi.advanceTimersByTimeAsync(0);
    expect(persisted).toHaveLength(1);
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    settingsCurrent = true;
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(999) } } });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(999) } } });
  });
});

describe('Auto SL freeze base after a write lands (review of #4355 at 760cf0bb)', () => {
  it("names the write's own counter until the read after it, so a read answered before it never unlocks an overwrite", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the write lands, another device freezes the side, and a routine read showing that is installed before the
    // write's answer arrives; the read requested after the answer is still out
    const answer = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, frozenCounter);
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    holdReads = true;
    writes[0].resolve(answer);
    await vi.advanceTimersByTimeAsync(0);
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(999) } } });
  });
});

describe('Auto SL freeze write out while a newer read lands (review of #4355 at 760cf0bb)', () => {
  it("prices on another device's freeze once a read's counter has passed the write's base", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    expect(writes).toHaveLength(1);
    // another device freezes the side tighter, and a read carrying it lands while the write is still out
    storedFrozen = { main: { BTCUSDT: { long: record(250) } } };
    frozenCounter++;
    landRead();
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });
});

describe('Auto SL failed follow-up behind a landed write (review of #4355 at f7d2c290)', () => {
  it('never revives a freeze a newer counter superseded, whatever happens to its own sends', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    // the first write lands, another device freezes tighter, and a read showing it is installed before the answer
    const answer = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, frozenCounter);
    storedFrozen = { main: { BTCUSDT: { long: record(250) } } };
    frozenCounter++;
    landRead();
    holdReads = true;
    // the follow-up, if it goes at all, fails in transport
    persistFrozen = async (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      throw new Error('socket closed');
    };
    writes[0].resolve(answer);
    await vi.advanceTimersByTimeAsync(0);
    persistFrozen = persistOnServer;
    // an opening admitted now prices on the installed read (counter 2, 250), not the superseded follow-up
    await driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
    // before any newer read lands, the installed one (counter 2, 250) already decides
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(250) } } });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });
});

describe('Auto SL freeze write answers (review of #4355 at 3d0e823c)', () => {
  const holdWrites = () => {
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    return writes;
  };

  it("never overwrites another device's freeze behind a write taken without its counter", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes = holdWrites();
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the first write lands, but its answer arrives cut short: taken, with no counter
    const { frozenRevision: _unread, ...truncated } = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0);
    // another device then freezes the side, and a read showing it is installed
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    writes[0].resolve(truncated);
    await vi.advanceTimersByTimeAsync(0);
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(999) } } });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(999) } } });
  });

  it('keeps a freeze made over a read that already decided the write still out, when that write conflicts', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes = holdWrites();
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(writes).toHaveLength(1);
    // another device freezes the side, and a read past the write's base is installed while it is out
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    // a round over that read freezes the side afresh
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the old write conflicts; the new freeze, made over the read that showed 999, still goes
    writes[0].resolve(serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0));
    await vi.advanceTimersByTimeAsync(0);
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });
});

describe('Auto SL freezes behind a write a read already shows (review of #4355 at 391ecb25)', () => {
  const holdWrites = () => {
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    return writes;
  };

  it('prices on a freeze queued behind its own write once a read shows that write', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes = holdWrites();
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    // the trade closes and reopens while the write is out: a new freeze is queued behind it
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    // the write lands, and a read showing it is installed before its answer
    const answer = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0);
    landRead();
    holdReads = true;
    await driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });
    expect(frozenHeld).toEqual({ main: { BTCUSDT: { long: record(250) } } });
    persistFrozen = persistOnServer;
    holdReads = false;
    writes[0].resolve(answer);
    await vi.advanceTimersByTimeAsync(0);
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });

  it("holds a freeze made over a read newer than its own write's late answer, and sends it on the next read", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes = holdWrites();
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    // the write lands at 1, another device moves the record to 2, and a read at 2 is installed before the answer
    const answer = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0);
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    // a round over that read freezes the side afresh
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    holdReads = true;
    writes[0].resolve(answer);
    await vi.advanceTimersByTimeAsync(0);
    // the late answer's counter (1) is behind the read the freeze was made over: nothing goes on it
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persistedBases.slice(1)).not.toContain(1);
    landRead();
    venue.change();
    await run(4_000);
    await driver.idle();
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });
});

describe('Auto SL change sent while a round runs (review of #4355 at 391ecb25, Claude)', () => {
  it.each(['during', 'after'] as const)(
    'keeps a freeze built on a change queued when the round began, sent during it and answered %s it',
    async (answered) => {
      venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
      const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
      persistFrozen = (change, base) => {
        persisted.push(change);
        persistedBases.push(base);
        const next = deferred<FrozenWriteOutcome | 'refused'>();
        writes.push(next);
        return next.promise;
      };
      driver.start();
      await run(4_500);
      await driver.idle();
      freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
      venue.change();
      await run(2_000);
      await driver.idle();
      // the short side is frozen while that write is out: it waits, unsent
      freezeInRun = freeze('main', 'BTCUSDT', 'short', record(400));
      venue.change();
      await run(2_000);
      await driver.idle();
      expect(writes).toHaveLength(1);
      // the write lands at 1, another device writes another side (2), and a read at 2 is installed
      const answer = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0);
      storedFrozen = { ...(storedFrozen as object), other: { ETHUSDT: { long: record(999) } } };
      frozenCounter++;
      landRead();
      // the queued change, once sent, is answered by the server at once or held until after the round
      const held: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
      persistFrozen = (change, base) => {
        if (answered === 'during') return persistOnServer(change, base);
        persisted.push(change);
        persistedBases.push(base);
        const next = deferred<FrozenWriteOutcome | 'refused'>();
        held.push(next);
        return next.promise;
      };
      // a round over that read freezes the short side afresh; the write's answer arrives while it runs, so the queued
      // short change goes then, on the answer's counter, and conflicts
      freezeInRun = freeze('main', 'BTCUSDT', 'short', record(250));
      venue.exchange.placeOrder.mockImplementationOnce(async () => {
        holdReads = true;
        writes[0].resolve(answer);
        for (let i = 0; i < 20; i++) await Promise.resolve();
        return ['stop-1'];
      });
      venue.change();
      await run(2_000);
      await driver.idle();
      freezeInRun = undefined;
      persistFrozen = persistOnServer;
      if (answered === 'after') {
        expect(held).toHaveLength(1);
        held[0].resolve(serverWrite({ main: { BTCUSDT: { short: record(400) } } }, persistedBases.at(-1)!));
        await vi.advanceTimersByTimeAsync(0);
      }
      // another device writes again before the read after the conflict lands
      storedFrozen = { ...(storedFrozen as object), other: { ETHUSDT: { short: record(888) } } };
      frozenCounter++;
      landRead();
      venue.change();
      await run(4_000);
      await driver.idle();
      expect((storedFrozen as { main: { BTCUSDT: { short?: unknown } } }).main.BTCUSDT.short).toEqual(record(250));
    },
  );
});

describe('Auto SL third freeze on one side while the first write settles (review of #4355 at b3723974)', () => {
  it.each(['taken without its counter', 'refused as moved'] as const)(
    "never overwrites another device's freeze from a change queued behind a write %s mid-round",
    async (answer) => {
      venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
      const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
      persistFrozen = (change, base) => {
        persisted.push(change);
        persistedBases.push(base);
        const next = deferred<FrozenWriteOutcome | 'refused'>();
        writes.push(next);
        return next.promise;
      };
      driver.start();
      await run(4_500);
      await driver.idle();
      freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
      venue.change();
      await run(2_000);
      await driver.idle();
      freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
      venue.change();
      await run(2_000);
      await driver.idle();
      expect(writes).toHaveLength(1);
      // a third round freezes the side again; the first write's answer (taken, no counter) arrives while it runs, so
      // the queued second change is rebased and waits for the read after it
      const { frozenRevision: _unread, ...truncated } = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0);
      const outcome: FrozenWriteOutcome =
        answer === 'taken without its counter'
          ? truncated
          : { conflicts: [['main', 'BTCUSDT', 'long']], frozenRevision: frozenCounter, seq: ++sentSeq };
      freezeInRun = freeze('main', 'BTCUSDT', 'long', record(200));
      holdReads = true;
      venue.exchange.placeOrder.mockImplementationOnce(async () => {
        writes[0].resolve(outcome);
        for (let i = 0; i < 20; i++) await Promise.resolve();
        return ['stop-1'];
      });
      venue.change();
      await run(2_000);
      await driver.idle();
      freezeInRun = undefined;
      persistFrozen = persistOnServer;
      // another device then freezes the side, and a read showing it lands
      storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
      frozenCounter++;
      landRead();
      venue.change();
      await run(4_000);
      await driver.idle();
      expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(999) } } });
    },
  );
});

describe('Auto SL freeze held by a run after the queue dropped it (review of #4355 at b73a3a56)', () => {
  it("never overwrites another device's freeze when a lease loss drops the change a tighten started over", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    // a second round freezes again: queued behind the write still out
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(writes).toHaveLength(1);
    // a pre-entry tighten freezes 200 and holds at its amend
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(200));
    const amend = deferred<string[]>();
    venue.exchange.updateOrder.mockImplementationOnce(() => amend.promise);
    const tighten = driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });
    await vi.advanceTimersByTimeAsync(0);
    // a browser takes the lease: the queued round's change is dropped
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    expect(leases.standing('main')).toBe('standby');
    persistFrozen = persistOnServer;
    // the first write lands, then the browser stores its own freeze and a read showing it lands
    writes[0].resolve(serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0));
    await vi.advanceTimersByTimeAsync(0);
    storedFrozen = { main: { BTCUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    amend.resolve(['stop-1']);
    await tighten;
    freezeInRun = undefined;
    await vi.advanceTimersByTimeAsync(0);
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(999) } } });
  });
});

describe('Auto SL write base after a late answer (review of #4355 at b73a3a56)', () => {
  it("sends a follow-up on the read's newer counter when another device wrote another side", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the write lands at 1; another device writes another side (2), and a read at 2 lands before the late answer
    const answer = serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0);
    storedFrozen = { ...(storedFrozen as object), other: { ETHUSDT: { long: record(999) } } };
    frozenCounter++;
    landRead();
    holdReads = true;
    writes[0].resolve(answer);
    await vi.advanceTimersByTimeAsync(0);
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persistedBases.at(-1)).toBe(2);
    expect(storedFrozen).toEqual({
      main: { BTCUSDT: { long: record(250) } },
      other: { ETHUSDT: { long: record(999) } },
    });
  });
});

describe('Auto SL write in flight that a lease change dropped (review of #4355 at 43e28285)', () => {
  it('keeps the freeze of a tighten that started over it, once that write lands', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    const writes: Deferred<FrozenWriteOutcome | 'refused'>[] = [];
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      const next = deferred<FrozenWriteOutcome | 'refused'>();
      writes.push(next);
      return next.promise;
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(writes).toHaveLength(1);
    // a pre-entry tighten freezes 200 over that write and holds at its amend
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(200));
    const amend = deferred<string[]>();
    venue.exchange.updateOrder.mockImplementationOnce(() => amend.promise);
    const tighten = driver.tightenThenAdmit({
      exchange: venue.exchange,
      account: 'main',
      inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy }, trade: {}, held: 0 }) as never,
      apply: (result) => result,
    });
    await vi.advanceTimersByTimeAsync(0);
    // a browser takes the lease: the round's write, still out, leaves the queue
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    expect(leases.standing('main')).toBe('standby');
    amend.resolve(['stop-1']);
    await tighten;
    freezeInRun = undefined;
    persistFrozen = persistOnServer;
    // the write lands; the tighten's freeze, built on it, goes next
    writes[0].resolve(serverWrite({ main: { BTCUSDT: { long: record(300) } } }, 0));
    await vi.advanceTimersByTimeAsync(0);
    landRead();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(200) } } });
  });
});

describe('Auto SL replaced account instance (review of #4355, S5)', () => {
  it("never sends or overlays the old instance's freeze on the replacement", async () => {
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(500));
    driver.start();
    await run(3_500);
    expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
    freezeInRun = undefined;
    const old = venue;
    venue = fakeExchange();
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-2']);
    accounts = () => [{ name: 'main', exchange: venue.exchange, accountConfig }];
    driver.sync();
    await run(1_000);
    expect(leases.standing('main')).toBe('holder');
    // the old round's placement resolves only now, under the replacement's grant
    old.placed[0].resolve(['stop-1']);
    await run(6_000);
    await driver.idle();
    expect(persisted).toEqual([]);
    expect(frozenHeld).toEqual({});
  });
});

describe('Auto SL forgotten exclusions are scoped and persisted (review of #4355, S9/A8)', () => {
  const ethMarket = {
    id: 'ETHUSDT',
    symbol: 'ETHUSDT',
    base: 'ETH',
    quote: 'USDT',
    active: true,
    precision: { amount: 0.001, price: 0.01 },
    limits: { amount: { min: 0.001, max: 1_000 }, leverage: { min: 1, max: 100 } },
    contractSize: 1,
    isInverse: false,
  };
  const excluded = { main: { ETHUSDT: { long: true } } };
  const appliedExcluded = () => vi.mocked(crate.core.setSettings).mock.calls.at(-1)?.[0].excluded;

  /** A round sees ETHUSDT long flat at revision 5 and forgets its exclusion; later rounds forget nothing. */
  const forgetAtRevision5 = async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    storedExcluded = excluded;
    storedRevision = 5;
    (venue.exchange.store as { markets: unknown[] }).markets = [ethMarket];
    vi.mocked(crate.core.beginRound).mockImplementationOnce(() => {
      excludedHeld = {};
      return { finished: true };
    });
    vi.mocked(crate.core.beginRound).mockImplementation(() => ({ finished: true }));
    driver.start();
    await run(4_500);
    await driver.idle();
    expect(excludedHeld).toEqual({});
  };

  it('writes the forget back against the revision it was seen at, and a read at another revision drops the mark', async () => {
    await forgetAtRevision5();
    expect(forgets).toEqual([{ sides: [['main', 'ETHUSDT', 'long']], base: 5 }]);
    // the server keeps listing it at 5 (say, not yet read back): the mark holds
    await run(6_000);
    await driver.idle();
    expect(excludedHeld).toEqual({});
    // an off/on cycle excluded a new trade there at 6: the fresh exclusion wins
    storedRevision = 6;
    await run(6_000);
    await driver.idle();
    expect(appliedExcluded()).toEqual(excluded);
    expect(excludedHeld).toEqual(excluded);
  });

  it('drops the marks for a revision the server says moved, so the next read decides', async () => {
    persistExcludedForget = async (sides, base) => {
      forgets.push({ sides, base });
      return 'moved';
    };
    await forgetAtRevision5();
    await run(6_000);
    await driver.idle();
    expect(forgets).toHaveLength(1);
    expect(excludedHeld).toEqual(excluded);
  });

  it('keeps the mark through a failed write and tries again after the next round', async () => {
    let failing = true;
    persistExcludedForget = async (sides, base) => {
      forgets.push({ sides, base });
      if (failing) throw new Error('the server answered 503');
      return { forgotten: sides };
    };
    await forgetAtRevision5();
    expect(forgets).toHaveLength(1);
    expect(excludedHeld).toEqual({});
    failing = false;
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(forgets).toEqual([
      { sides: [['main', 'ETHUSDT', 'long']], base: 5 },
      { sides: [['main', 'ETHUSDT', 'long']], base: 5 },
    ]);
    expect(excludedHeld).toEqual({});
  });
});

describe('Auto SL frozen writes and the server contract (review of #4355, 8pjzhk; NX #11883)', () => {
  it('sends a freeze on an account named constructor', async () => {
    const sent: Record<string, unknown>[] = [];
    persistFrozen = async (change) => {
      sent.push(change);
      return taken();
    };
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    accounts = () => [{ name: 'constructor', exchange: venue.exchange, accountConfig }];
    freezeInRun = () => {
      frozenHeld = { constructor: { BTCUSDT: { long: record(300) } } };
    };
    driver.start();
    await run(4_500);
    await driver.idle();
    expect(sent).toHaveLength(1);
    expect(Object.hasOwn(sent[0], 'constructor')).toBe(true);
    expect(JSON.parse(JSON.stringify(sent[0]))).toEqual({ constructor: { BTCUSDT: { long: record(300) } } });
  });

  it('bases a follow-up queued behind its own write on the counter that write returned, and it lands', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    // reads are held from here: the installed one still carries counter 0
    holdReads = true;
    let release: () => void = () => {};
    persistFrozen = (change, base) => {
      persisted.push(change);
      persistedBases.push(base);
      return new Promise((resolve) => (release = () => resolve(serverWrite(change, base))));
    };
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    // the follow-up is queued while the first write is out
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(250));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toHaveLength(1);
    persistFrozen = persistOnServer;
    release();
    await vi.advanceTimersByTimeAsync(0);
    expect(persistedBases).toEqual([0, 1]);
    expect(frozenAnswers.at(-1)).toMatchObject({ conflicts: [], frozenRevision: 2 });
    expect(storedFrozen).toEqual({ main: { BTCUSDT: { long: record(250) } } });
  });

  it("drops its changes when another device wrote in between, and writes again only on a read's counter", async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    holdReads = true;
    // another device writes the record; this process has not read it
    frozenCounter = 1;
    const refreshesBefore = refreshes;
    freezeInRun = freeze('main', 'BTCUSDT', 'long', record(300));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persistedBases).toEqual([0]);
    expect(frozenAnswers[0]).toEqual({
      conflicts: [['main', 'BTCUSDT', 'long']],
      frozenRevision: 1,
      seq: expect.any(Number),
    });
    expect(refreshes).toBeGreaterThan(refreshesBefore);
    // a change made before the requested read lands waits for it; the returned counter is not adopted
    freezeInRun = freeze('main', 'ETHUSDT', 'short', record(200));
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(persisted).toHaveLength(1);
    // the refused change no longer lies over the record, even before the read lands
    expect(frozenHeld).toEqual({ main: { ETHUSDT: { short: record(200) } } });
    freezeInRun = undefined;
    landRead();
    await run(6_000);
    await driver.idle();
    expect(persisted).toEqual([
      { main: { BTCUSDT: { long: record(300) } } },
      { main: { ETHUSDT: { short: record(200) } } },
    ]);
    expect(persistedBases).toEqual([0, 1]);
    expect(storedFrozen).toEqual({ main: { ETHUSDT: { short: record(200) } } });
  });

  it('refuses a delayed create made at counter 0 when the record is at 2, every side, and never resends it', async () => {
    venue.exchange.placeOrder.mockImplementation(async () => ['stop-1']);
    driver.start();
    await run(4_500);
    await driver.idle();
    holdReads = true;
    // another holder froze a side and cleared it since: the record is at 2, and empty again
    frozenCounter = 2;
    freezeInRun = () => {
      freeze('main', 'BTCUSDT', 'long', record(300))();
      freeze('main', 'ETHUSDT', 'short', record(200))();
    };
    venue.change();
    await run(2_000);
    await driver.idle();
    freezeInRun = undefined;
    expect(persistedBases).toEqual([0]);
    expect(frozenAnswers[0].conflicts).toEqual([
      ['main', 'BTCUSDT', 'long'],
      ['main', 'ETHUSDT', 'short'],
    ]);
    // neither side prices the next round, even before the read lands
    venue.change();
    await run(2_000);
    await driver.idle();
    expect(frozenHeld).toEqual({});
    landRead();
    await run(6_000);
    await driver.idle();
    expect(persisted).toHaveLength(1);
    expect(storedFrozen).toEqual({});
    expect(frozenHeld).toEqual({});
  });
});

describe('Auto SL steps that send nothing (TEAL-1176, TEAL-1150)', () => {
  const step = (send: AutoStopAction) =>
    vi.mocked(crate.core.beginRound).mockImplementation(() => ({ send, symbol: 'BTCUSDT', side: 'long' }));
  type ReadVenue = {
    requestOrdersRead?: (symbols: string[]) => Promise<string>;
    readPositions?: () => Promise<unknown>;
    capabilities?: unknown;
  };
  const reads = () => venue.exchange as unknown as ReadVenue;

  it('waits out a pause, then answers done', async () => {
    step({ kind: 'pause', delayMs: 2_000 });
    driver.start();
    await vi.waitFor(async () => {
      await vi.advanceTimersByTimeAsync(100);
      venue.emit();
      expect(crate.core.beginRound).toHaveBeenCalled();
    });
    await run(1_000);
    expect(crate.results).toEqual([]);
    await run(1_500);
    expect(crate.results[0]).toEqual({ kind: 'done', ids: [] });
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
  });

  it('answers an orders read done only once the store holds a read asked for after it', async () => {
    let covered = false;
    reads().requestOrdersRead = vi.fn(async () => 'token-1');
    Object.assign(venue.exchange.store, {
      hasOrdersReadCover: (symbol: string, token: string) => covered && symbol === 'BTCUSDT' && token === 'token-1',
    });
    step({ kind: 'readOrders', symbol: 'BTCUSDT' });
    driver.start();
    await vi.waitFor(async () => {
      await vi.advanceTimersByTimeAsync(100);
      venue.emit();
      expect(reads().requestOrdersRead).toHaveBeenCalledWith(['BTCUSDT']);
    });
    await run(500);
    expect(crate.results).toEqual([]);
    covered = true;
    await run(500);
    expect(crate.results[0]).toEqual({ kind: 'done', ids: [] });
  });

  it('fails an orders read no answer proved, or a venue cannot give', async () => {
    step({ kind: 'readOrders', symbol: 'BTCUSDT' });
    driver.start();
    await run(6_000);
    expect(crate.results[0]).toMatchObject({ kind: 'failed', mayHaveTakenEffect: false });
  });

  it.each([
    ['done', 'flat', { open: [], skipped: [] }],
    ['failed', 'open', { open: [{ symbol: 'BTCUSDT', side: 'long', contracts: 1 }], skipped: [] }],
    ['failed', 'unlisted', { open: [], skipped: ['BTCUSDT'] }],
    ['failed', 'unreadable', undefined],
  ])('answers a position read %s where the side is %s', async (kind, position, read) => {
    reads().capabilities = { freshPositions: true };
    reads().readPositions = vi.fn(async () => read);
    step({ kind: 'readPosition', symbol: 'BTCUSDT', side: 'long' });
    driver.start();
    await run(6_000);
    expect(crate.results[0]).toMatchObject({ kind });
    // no message where the exchange did answer: Auto SL tells the trader only when it does not
    if (kind === 'failed') expect((crate.results[0] as { message: string }).message === '').toBe(position === 'open');
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
  });

  it.each([
    ['flat', { open: [], skipped: [] }],
    ['open', { open: [{ symbol: 'BTCUSDT', side: 'long', contracts: 1 }], skipped: [] }],
    ['unlisted', { open: [], skipped: ['BTCUSDT'] }],
  ])('answers an asked side %s from a fresh read', async (position, read) => {
    reads().capabilities = { freshPositions: true };
    reads().readPositions = vi.fn(async () => read);
    let asked = false;
    vi.mocked(crate.core.noteStore).mockImplementation(({ canAsk }) => {
      if (!canAsk || asked) return { round: false, asks: [] };
      asked = true;
      return { round: false, asks: [{ symbol: 'BTCUSDT', side: 'long', id: 7 }] };
    });
    driver.start();
    await run(3_000);
    venue.change();
    await run(1_000);
    expect(crate.core.noteSideAnswer).toHaveBeenCalledWith({
      account: 'main',
      symbol: 'BTCUSDT',
      side: 'long',
      id: 7,
      position,
    });
  });

  it('a positions read that failed answers no side', async () => {
    reads().capabilities = { freshPositions: true };
    reads().readPositions = vi.fn(async () => {
      throw new Error('read failed');
    });
    // one ask is enough: the crate paces them
    let left = 1;
    vi.mocked(crate.core.noteStore).mockImplementation(({ canAsk }) => ({
      round: false,
      asks: canAsk && left-- > 0 ? [{ symbol: 'BTCUSDT', side: 'long', id: 7 }] : [],
    }));
    driver.start();
    await run(3_000);
    venue.change();
    await run(1_000);
    expect(reads().readPositions).toHaveBeenCalled();
    expect(crate.core.noteSideAnswer).not.toHaveBeenCalled();
  });

  it('tells the crate maintenance was handed over when a browser takes the lease', async () => {
    driver.start();
    await run(3_500);
    gateway.claim(BROWSER, true, leaseKey, false);
    await vi.advanceTimersByTimeAsync(LATENCY_MS + 1);
    expect(crate.core.endMaintenance).toHaveBeenCalledWith(
      expect.objectContaining({ account: 'main', handedOver: true }),
    );
  });
});

describe('Auto SL waits shown in the CLI', () => {
  const unread = { symbol: 'BTCUSD', side: 'long', reason: 'balanceUnread', stop: 'none' } as const;
  const waiting = () => {
    crate.core.beginRound = vi.fn((): AutoStopStep => ({ finished: true }));
    crate.core.waits = vi.fn(() => [unread]);
    venue.exchange.store.markets = [{ symbol: 'BTCUSD', base: 'BTC', quote: 'USD', isInverse: true }] as never;
  };
  const waitsShown = () => driver.status().accounts.map(({ waits }) => waits);

  it('names the position and its coin once while the wait lasts, sends nothing, and says when it ends', async () => {
    waiting();
    driver.start();
    await run(6_000);
    expect(waitsShown()).toEqual([[{ ...unread, currency: 'BTC', since: expect.any(Number) }]]);
    expect(warn).not.toHaveBeenCalled();
    await run(120_000);
    expect(warn.mock.calls).toEqual([
      [expect.stringContaining('No stop on BTCUSD long (main): the BTC balance has not loaded.')],
    ]);
    expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
    crate.core.waits = vi.fn(() => []);
    await run(31_000);
    expect(info.mock.calls).toEqual([['Auto SL is no longer waiting on BTCUSD long (main).']]);
    expect(waitsShown()).toEqual([[]]);
  });

  it('runs no round of its own to look', async () => {
    const waits = vi.fn((): (typeof unread)[] => []);
    waiting();
    crate.core.waits = waits;
    driver.start();
    await run(30_000);
    const roundsIn = async (ms: number) => {
      const before = vi.mocked(crate.core.beginRound).mock.calls.length;
      await run(ms);
      return vi.mocked(crate.core.beginRound).mock.calls.length - before;
    };
    const rounds = await roundsIn(120_000);
    waits.mockReturnValue([unread]);
    expect(await roundsIn(120_000)).toBe(rounds);
    expect(warn).toHaveBeenCalledTimes(1);
  });

  it('shows no wait once a browser maintains the account, and says so once', async () => {
    waiting();
    driver.start();
    await run(30_000);
    expect(warn).toHaveBeenCalledTimes(1);
    await runWhileBrowserRenews(60_000);
    expect(waitsShown()).toEqual([[]]);
    expect(info.mock.calls).toEqual([['This CLI no longer maintains Auto SL on main. BTCUSD long was still waiting.']]);
    expect(warn).toHaveBeenCalledTimes(1);
  });

  it('says so when the positions and orders never load', async () => {
    waiting();
    venue.exchange.store.loaded.positions = false;
    driver.start();
    await run(60_000);
    expect(warn.mock.calls).toEqual([[expect.stringContaining('No position is checked on main')]]);
    expect(crate.core.beginRound).not.toHaveBeenCalled();
  });

  it('says why it cannot read the waits once per account and cause, and again once it could', async () => {
    waiting();
    let error: Error | undefined = new Error('trades.BTCUSD: invalid type: null');
    crate.core.waits = vi.fn(() => {
      if (error) throw error;
      return [];
    });
    const unread = "it could not read the account's data";
    const crashed = 'its engine stopped working';
    const said = () => warn.mock.calls.map(([text]) => String(text));
    const notice = (cause: string) =>
      `Auto SL can't tell what it is waiting for on main: ${cause}. Check that your positions have a stop.`;
    driver.start();
    await run(60_000);
    expect(said()).toEqual([notice(unread)]);
    error = Object.assign(new Error('unreachable'), { name: 'RuntimeError' });
    await run(60_000);
    error = new Error('another text for the same thing');
    await run(60_000);
    expect(said()).toEqual([notice(unread), notice(crashed)]);
    error = undefined;
    await run(60_000);
    error = new Error('bad view');
    // asking for the status neither says it nor counts as having said it
    expect(driver.status().accounts).toMatchObject([{ waits: [], unknown: 'unreadable' }]);
    expect(said()).toHaveLength(2);
    await run(60_000);
    expect(said()).toEqual([notice(unread), notice(crashed), notice(unread)]);
  });

  describe('reading the status writes nothing', () => {
    /** Every step the ledger took. */
    let steps: string[];
    const hold = (contracts: number) => {
      const { store } = venue.exchange;
      store.positions = [{ ...store.positions[0], contracts }];
    };
    const fill = () => {
      const bought = { symbol: 'BTCUSDT', side: OrderSide.Buy, price: 60_000, amount: 1, orderId: 'v1' };
      noteCliFill('main', venue.exchange, bought as never);
    };
    const unproven = () => symbolsWithUnprovenFills('main', venue.exchange);
    /** Asks for the status, and answers the ledger's steps meanwhile. */
    const stepsOfStatus = () => {
      steps = [];
      vi.mocked(crate.core.waits!).mockClear();
      driver.status();
      expect(crate.core.waits).toHaveBeenCalledTimes(1);
      return steps;
    };

    beforeEach(async () => {
      steps = [];
      // the ledger's own ops, as the crate answers them for a one-way account
      setEnforcedRiskPolicy((op, raw) => {
        const input = JSON.parse(raw) as { op: { op: string }; positions: { contracts: number }[] };
        if (op === 'reservationOp') {
          steps.push(input.op.op);
          return JSON.stringify({ ok: { state: { sends: [], journals: [] } } });
        }
        const net = input.positions.reduce((sum, { contracts }) => sum + contracts, 0);
        return JSON.stringify({ ok: { hedged: false, legs: { net, long: net, short: 0 } } });
      });
      crate.core.beginRound = vi.fn((): AutoStopStep => ({ finished: true }));
      crate.core.waits = vi.fn(() => []);
      venue.exchange.store.markets = [{ symbol: 'BTCUSDT', contractSize: 1, isInverse: false }] as never;
      driver.start();
      await run(6_000);
      await driver.idle();
    });

    afterEach(() => {
      resetCliLedgers();
      setEnforcedRiskPolicy(undefined);
    });

    it('a fill the store proves just then stays for the next run to settle', () => {
      fill();
      hold(2);
      expect(stepsOfStatus()).toEqual([]);
      hold(1);
      expect(unproven()).toEqual(['BTCUSDT']);
    });

    it('a stream gap is neither opened nor settled by it, only by the next look at the store', () => {
      const loaded = venue.exchange.store.loaded as Record<string, boolean>;
      fill();
      // each list state arrives with no store event, so the status is the first to see it
      loaded.positionsStale = true;
      expect(stepsOfStatus()).toEqual([]);
      steps = [];
      venue.emit();
      expect(steps).toContain('positionsGap');
      loaded.positionsStale = false;
      hold(1);
      expect(stepsOfStatus()).toEqual([]);
      steps = [];
      venue.emit();
      expect(steps).toContain('currentList');
    });
  });

  it('no longer says a stop is kept once nothing current shows it', async () => {
    waiting();
    const resting = { ...unread, stop: 'resting' } as const;
    crate.core.waits = vi.fn(() => [resting]);
    driver.start();
    await run(30_000);
    expect(waitsShown()).toMatchObject([[{ stop: 'resting' }]]);
    // the crate judges a side the position list cannot clear
    const { loaded } = venue.exchange.store as { loaded: Record<string, boolean> };
    loaded.positionsStale = true;
    const waits = vi.fn<NonNullable<AutoStopCore['waits']>>(({ kept = [] }) =>
      kept.map((wait) => ({ ...wait, stop: 'unproven' as const })),
    );
    crate.core.waits = waits;
    expect(waitsShown()).toMatchObject([[{ symbol: 'BTCUSD', stop: 'unproven' }]]);
    expect(waits.mock.calls[0][0].kept).toMatchObject([resting]);
    // and without its answer nothing proves the stop
    crate.core.waits = vi.fn(() => {
      throw new Error('bad view');
    });
    expect(waitsShown()).toMatchObject([[{ symbol: 'BTCUSD', stop: 'unproven' }]]);
    warn.mockClear();
    await run(60_000);
    expect(warn).toHaveBeenCalledWith(
      expect.stringMatching(/can't tell whether the stop is still there.*Place your own stop/),
    );
  });

  it('answers unknown while the position list is incomplete or out of date, and ends no wait on it', async () => {
    waiting();
    const { loaded } = venue.exchange.store as { loaded: Record<string, boolean> };
    driver.start();
    await run(30_000);
    expect(driver.status().accounts[0]).not.toHaveProperty('unknown');
    // as the crate: a wait given back is answered again
    crate.core.waits = vi.fn(({ kept = [] }) => [...kept]);
    loaded.positionsComplete = false;
    await run(60_000);
    expect(driver.status().accounts).toMatchObject([{ waits: [{ symbol: 'BTCUSD' }], unknown: 'positions' }]);
    loaded.positionsComplete = true;
    loaded.positionsStale = true;
    expect(driver.status().accounts).toMatchObject([{ waits: [{ symbol: 'BTCUSD' }], unknown: 'positions' }]);
    loaded.positions = false;
    await run(60_000);
    expect(info).not.toHaveBeenCalled();
    // the orders alone not loaded: nothing shows a stop either
    Object.assign(loaded, { positions: true, positionsStale: false, orders: false });
    expect(driver.status().accounts[0].waits).toContainEqual(expect.objectContaining({ symbol: 'BTCUSD' }));
    await run(60_000);
    expect(info).not.toHaveBeenCalled();
    loaded.orders = true;
    loaded.positions = true;
    loaded.positionsStale = false;
    await run(31_000);
    expect(info).toHaveBeenCalledWith('Auto SL is no longer waiting on BTCUSD long (main).');
    expect(driver.status().accounts[0]).not.toHaveProperty('unknown');
  });
});

describe('frozenChange', () => {
  it('names each side that differs, null for one removed', () => {
    expect(
      frozenChange(
        { a: { X: { long: { maxLoss: 1 } }, Y: { short: { maxLoss: 2 } } } },
        { a: { X: { long: { maxLoss: 1 }, short: { maxLoss: 3 } } } },
      ),
    ).toEqual({ a: { X: { short: { maxLoss: 3 } }, Y: { short: null } } });
    expect(frozenChange({ a: {} }, { a: {} })).toBeUndefined();
  });
});
