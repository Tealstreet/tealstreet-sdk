import type { InternalAxiosRequestConfig } from 'axios';
import type { HyperliquidInfoBudget, InfoBudgetStorage } from './hyperliquidInfoBudget';

import { setImmediate } from 'node:timers';

import { AxiosHeaders } from 'axios';
import { forceCloseDatabase, IDBDatabase, IDBFactory, IDBObjectStore } from 'fake-indexeddb';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { nativeTransport } from '@tealstreet/safe-cex-wasm/host';
import { hyperliquidInfoBudgetKey, hyperliquidInfoWeight } from './hyperliquidInfoBudget';

const ORIGIN = 'https://api.hyperliquid.xyz';
const ORDERS = JSON.stringify({ type: 'frontendOpenOrders', user: 'local-only' });
const signal = () => new AbortController().signal;
const flushDatabase = async () => {
  for (let i = 0; i < 32; i++) await new Promise<void>((resolve) => setImmediate(resolve));
};
let factory: IDBFactory;
let budgetModule: typeof import('./hyperliquidInfoBudget');
const client = () => new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(factory));
const admit = async (
  budget: HyperliquidInfoBudget,
  origin: string,
  body: string | undefined,
  deadline: number,
  signal: AbortSignal,
) => {
  // These existing controls exercise the full aggregate bucket; normal/bulk reserves have dedicated controls.
  const grant = await budget.wait(origin, body, deadline, signal, 'critical');
  return budget.admitDispatch(origin, grant, deadline, signal, () => 0);
};
const spend = async (budget: HyperliquidInfoBudget, weight = 1000) => {
  while (weight > 0) {
    const cost = weight >= 20 ? 20 : 2;
    await admit(
      budget,
      ORIGIN,
      cost === 20 ? ORDERS : JSON.stringify({ type: 'clearinghouseState' }),
      Date.now() + 20_000,
      signal(),
    );
    weight -= cost;
  }
};

beforeEach(async () => {
  vi.resetModules();
  factory = new IDBFactory();
  vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
  vi.setSystemTime(1_000_000);
  budgetModule = await import('./hyperliquidInfoBudget');
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('background issuance before HTTP context creation', () => {
  const failStagingWrites = () => {
    const original = IDBObjectStore.prototype.put;
    return vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, value, key) {
      if (key === ORIGIN) expect(Object.hasOwn(value, 'issuance')).toBe(false);
      if (typeof key === 'string' && key.startsWith('background-issuance:'))
        throw new DOMException('fixture quota', 'QuotaExceededError');
      return original.call(this, value, key!);
    });
  };

  it('issues through a per-realm pool when staging storage fails, isolated from physical admission', async () => {
    vi.stubGlobal('indexedDB', factory);
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
    const owner = new budgetModule.HyperliquidInfoBudget(storage);
    const put = failStagingWrites();
    try {
      const slot = await owner.backgroundIssuance(ORIGIN, 20, true, signal());
      expect(slot.remainingMs()).toBeGreaterThan(20_000);
      const admission = await storage.update(ORIGIN, (_state, shared) => shared);
      expect(admission).toBe(true);
      await expect(admit(owner, ORIGIN, ORDERS, Date.now() + 1000, signal())).resolves.toBe(0);
      await slot.release();
    } finally {
      put.mockRestore();
      await flushDatabase();
    }
  });

  it('bounds the per-realm fallback pool to the same twelve slots and headroom', async () => {
    vi.stubGlobal('indexedDB', factory);
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const owner = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(factory));
    const put = failStagingWrites();
    const controller = new AbortController();
    const slots: Array<Awaited<ReturnType<HyperliquidInfoBudget['backgroundIssuance']>>> = [];
    const waiting = Array.from({ length: 13 }, () =>
      owner
        .backgroundIssuance(ORIGIN, 2, false, controller.signal)
        .then((slot) => {
          slots.push(slot);
        })
        .catch((error) => {
          if (!controller.signal.aborted) throw error;
        }),
    );
    try {
      for (let i = 0; i < 30 && slots.length < 12; i++) await flushDatabase();
      expect(slots).toHaveLength(12);
      await vi.advanceTimersByTimeAsync(1000);
      await flushDatabase();
      expect(slots).toHaveLength(12);
      await slots[0].release();
      for (let i = 0; i < 5 && slots.length < 13; i++) {
        await vi.advanceTimersByTimeAsync(1000);
        await flushDatabase();
      }
      expect(slots).toHaveLength(13);
    } finally {
      controller.abort();
      await Promise.all(waiting);
      await Promise.all(slots.map((slot) => slot.release()));
      put.mockRestore();
      await flushDatabase();
    }
  });

  it('withholds fallback issuance while the last shared clock leaves no headroom', async () => {
    vi.stubGlobal('indexedDB', factory);
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
    const owner = new budgetModule.HyperliquidInfoBudget(storage);
    await spend(owner, 780);
    const put = failStagingWrites();
    const controller = new AbortController();
    let acquired = false;
    const pending = owner.backgroundIssuance(ORIGIN, 2, false, controller.signal).then((slot) => {
      acquired = true;
      return slot;
    });
    try {
      await flushDatabase();
      await vi.advanceTimersByTimeAsync(500);
      await flushDatabase();
      expect(acquired).toBe(false);
      await vi.advanceTimersByTimeAsync(4000);
      await flushDatabase();
      const slot = await pending;
      expect(acquired).toBe(true);
      await slot.release();
    } finally {
      controller.abort();
      await pending.catch(() => undefined);
      put.mockRestore();
      await flushDatabase();
    }
  });

  it('bounds shared slots, releases capacity, and leaves critical dispatch independent', async () => {
    vi.stubGlobal('indexedDB', factory);
    const controller = new AbortController();
    const clients = Array.from({ length: 13 }, client);
    const slots: Array<Awaited<ReturnType<HyperliquidInfoBudget['backgroundIssuance']>>> = [];
    let waiting: Promise<void>[] = [];
    let acquired = 0;
    try {
      waiting = clients.map((peer) =>
        peer
          .backgroundIssuance(ORIGIN, 2, false, controller.signal)
          .then((slot) => {
            slots.push(slot);
            acquired++;
          })
          .catch((error) => {
            if (!controller.signal.aborted) throw error;
          }),
      );
      for (let i = 0; i < 30 && acquired < 12; i++) await flushDatabase();
      expect(acquired).toBe(12);
      await clients[0].response(ORIGIN, 200, '');
      vi.setSystemTime(Date.now() + 86_400_000);
      await vi.advanceTimersByTimeAsync(100);
      await flushDatabase();
      expect(acquired).toBe(12);
      await expect(admit(clients[12], ORIGIN, ORDERS, Date.now() + 1000, signal())).resolves.toBe(0);
      await slots.shift()!.release();
      await vi.advanceTimersByTimeAsync(100);
      await flushDatabase();
      await Promise.all(waiting);
      expect(acquired).toBe(13);
    } finally {
      controller.abort();
      await Promise.all(waiting);
      await Promise.all(slots.map((slot) => slot.release()));
    }
  });

  it('waits for shared headroom without spending admission debt or another egress slot', async () => {
    vi.stubGlobal('indexedDB', factory);
    const owner = client();
    await spend(owner, 780);
    const controller = new AbortController();
    let acquired = false;
    const pending = client()
      .backgroundIssuance(ORIGIN, 2, false, controller.signal)
      .then((slot) => {
        acquired = true;
        return slot;
      });
    await flushDatabase();
    expect(acquired).toBe(false);
    const other = await client().backgroundIssuance('https://other.example', 2, false, signal());
    await other.release();
    await vi.advanceTimersByTimeAsync(1000);
    await flushDatabase();
    const slot = await pending;
    expect(acquired).toBe(true);
    await slot.release();
  });
});

describe('unavailable shared storage', () => {
  // Supersedes d732927cb30's established-store refusal: the maintainer now prioritizes
  // chart availability with half-rate local admission after shared storage fails.
  it.each([false, true])('allows conservative local dispatch after storage failure: opened=%s', async (opened) => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    if (opened) await client().response(ORIGIN, 200, '');
    const unavailable = {
      open: () => {
        throw new DOMException('storage disabled', 'SecurityError');
      },
    } as unknown as IDBFactory;
    const a = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(unavailable));
    if (opened) {
      const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
      const send = vi.fn();
      const result = Promise.allSettled([a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send)]);
      await vi.advanceTimersByTimeAsync(0);
      expect(send).toHaveBeenCalledOnce();
      expect(await result).toMatchObject([{ status: 'fulfilled' }]);
    } else {
      await spend(a);
      let sent = false;
      const next = admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
        sent = true;
      });
      await vi.advanceTimersByTimeAsync(1199);
      expect(sent).toBe(false);
      await vi.advanceTimersByTimeAsync(1);
      await next;
    }
  });

  it('admits a startup metadata burst within the read window when storage never opened', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const unavailable = {
      open: () => {
        throw new DOMException('storage disabled', 'SecurityError');
      },
    } as unknown as IDBFactory;
    const a = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(unavailable));
    const reads = Promise.allSettled(
      Array.from({ length: 16 }, () =>
        admit(a, ORIGIN, JSON.stringify({ type: 'metaAndAssetCtxs' }), Date.now() + 20_000, signal()),
      ),
    );
    await vi.advanceTimersByTimeAsync(20_000);
    expect((await reads).every((result) => result.status === 'fulfilled')).toBe(true);
  });

  it('recovers a denied IndexedDB global accessor after the cooldown', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const opened = vi.spyOn(factory, 'open');
    let allowed = false;
    vi.stubGlobal('indexedDB', factory);
    Object.defineProperty(globalThis, 'indexedDB', {
      configurable: true,
      get: () => {
        if (!allowed) throw new DOMException('storage disabled', 'SecurityError');
        return factory;
      },
    });
    const a = new budgetModule.HyperliquidInfoBudget();
    await admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
    expect(opened).not.toHaveBeenCalled();
    allowed = true;
    await vi.advanceTimersByTimeAsync(30_000);
    await a.response(ORIGIN, 200, '');
    expect(opened.mock.calls.filter(([name]) => name === 'safe-cex-hyperliquid-info-budget')).toHaveLength(1);
  });

  const stalledTransaction = () =>
    ({ objectStore: () => ({ get: () => ({}) }), abort: vi.fn() }) as unknown as IDBTransaction;

  it('retries one transaction timeout without splitting into the local budget', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const a = client();
    await a.response(ORIGIN, 200, '');
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementationOnce(stalledTransaction);
    const waiting = admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    await waiting;
    expect(warn).not.toHaveBeenCalled();
  });

  it('max-merges a local 429 pause when established storage recovers', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const a = client();
    const b = client();
    await spend(b, 20);
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementationOnce(() => {
      throw new DOMException('disabled', 'InvalidStateError');
    });
    await a.response(ORIGIN, 429, 'Retry-After: 60');
    await vi.advanceTimersByTimeAsync(30_000);
    await a.response(ORIGIN, 200, '');
    await expect(admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
  });

  // AGT-299: recovery used to bump the generation, refusing every outstanding grant on the
  // row as an admission expiry although only a 429 can invalidate one.
  it('recovering storage merges local spend without refusing grants waiting elsewhere', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const a = client();
    const b = client();
    await b.response(ORIGIN, 200, '');
    const deadline = Date.now() + 60_000;
    const grant = await b.wait(ORIGIN, ORDERS, deadline, signal(), 'normal');
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementationOnce(() => {
      throw new DOMException('disabled', 'InvalidStateError');
    });
    await admit(a, ORIGIN, ORDERS, deadline, signal());
    await vi.advanceTimersByTimeAsync(30_000);
    await a.response(ORIGIN, 200, '');
    await expect(b.admitDispatch(ORIGIN, grant, deadline, signal(), () => 'sent')).resolves.toBe('sent');
  });

  it('max-merges memory spend from never-opened storage when it becomes available', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    let available = false;
    const unavailable = {
      open: (name: string, version: number) => {
        if (!available) throw new DOMException('disabled', 'SecurityError');
        return factory.open(name, version);
      },
    } as IDBFactory;
    const a = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(unavailable));
    await spend(a);
    available = true;
    await vi.advanceTimersByTimeAsync(30_000);
    await a.response(ORIGIN, 200, '');
    const b = client();
    await spend(b, 500);
    let sent = false;
    const next = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      sent = true;
    });
    await flushDatabase();
    expect(sent).toBe(false);
    await vi.advanceTimersByTimeAsync(1200);
    await next;
  });

  it('bounds aggregate admission while one worker times out twice and recovers during a burst', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const { HyperliquidInfoBudget: Budget, IndexedInfoBudgetStorage: Storage } =
      await import('./hyperliquidInfoBudget');
    const degradedConnections = new WeakSet<IDBDatabase>();
    const unstableFactory = {
      open: (name: string, version: number) => {
        const request = factory.open(name, version);
        request.addEventListener('success', () => degradedConnections.add(request.result));
        return request;
      },
    } as IDBFactory;
    const original = IDBDatabase.prototype.transaction;
    let stalls = 2;
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      if (degradedConnections.has(this) && stalls > 0) {
        stalls -= 1;
        return stalledTransaction();
      }
      return original.apply(this, args);
    });
    const a = new Budget(new Storage(unstableFactory));
    const b = new Budget(new Storage(factory));
    const first = admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
    const firstOutcome = Promise.allSettled([first]);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    for (let step = 0; step < 160; step++) {
      await flushDatabase();
      await vi.advanceTimersByTimeAsync(200);
    }
    // c0705fca9 supersedes d732927cb30's blackout; recovery still restores the shared cap.
    expect(await firstOutcome).toMatchObject([{ status: 'fulfilled' }]);
    await admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
    const end = Date.now() + 60_000;
    const sends: number[] = [];
    const burst = async (budget: InstanceType<typeof Budget>) => {
      while (Date.now() < end) {
        try {
          await admit(budget, ORIGIN, ORDERS, end, signal());
          if (Date.now() < end) sends.push(Date.now());
        } catch (error) {
          expect(error).toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
          return;
        }
      }
    };
    const bursting = Promise.all([burst(a), burst(b)]);
    for (let step = 0; step < 300; step++) {
      await flushDatabase();
      await vi.advanceTimersByTimeAsync(200);
    }
    await flushDatabase();
    await bursting;
    expect(stalls).toBe(0);
    // After the cooldown, merged local debt shares the original aggregate bucket.
    expect(sends.length * 20).toBeLessThanOrEqual(2000);
    expect(sends.length * 20).toBeGreaterThanOrEqual(1500);
  });

  it('keeps a known 429 pause when an established database transaction fails', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const a = client();
    await a.response(ORIGIN, 429, 'Retry-After: 60');
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementationOnce(() => {
      throw new DOMException('disabled', 'InvalidStateError');
    });
    await expect(admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    await vi.advanceTimersByTimeAsync(30_000);
    await a.response(ORIGIN, 200, '');
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    expect(warn).toHaveBeenCalledOnce();
  });

  // d732927cb30's storage-fault matrix now requires the same degraded admission above.
  it.each([
    'throw',
    'error',
    'blocked',
    'stalled',
    'transactionThrow',
    'transactionError',
    'quota',
    'transactionStalled',
  ])('bounds storage failure %s and degrades admission without leaking details', async (failure) => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const openRequest: any = {};
    const readRequest: any = {};
    const transaction: any = {
      objectStore: () => ({
        get: () => readRequest,
        put: () => {
          throw new DOMException('private details', 'QuotaExceededError');
        },
      }),
      abort: vi.fn(),
    };
    const database = {
      transaction: () => {
        if (failure === 'transactionThrow') throw new DOMException('private details', 'InvalidStateError');
        return transaction;
      },
      close: vi.fn(),
    };
    const open = vi.fn(() => {
      if (failure === 'throw') throw new DOMException('private details', 'SecurityError');
      return openRequest;
    });
    vi.stubGlobal('indexedDB', { open });
    const { HyperliquidInfoBudget: Budget } = await import('./hyperliquidInfoBudget');
    const first = Promise.allSettled([admit(new Budget(), ORIGIN, ORDERS, Date.now() + 20_000, signal())]);
    await flushDatabase();
    if (failure === 'error') openRequest.onerror();
    if (failure === 'blocked') openRequest.onblocked();
    if (failure.startsWith('transaction') || failure === 'quota') {
      openRequest.result = database;
      openRequest.onsuccess();
      await flushDatabase();
      if (failure === 'transactionError') transaction.onerror();
      if (failure === 'quota') readRequest.onsuccess();
    }
    await vi.advanceTimersByTimeAsync(3000);
    await flushDatabase();
    const established = failure.startsWith('transaction') || failure === 'quota';
    if (established) await vi.advanceTimersByTimeAsync(17_000);
    expect((await first)[0].status).toBe('fulfilled');
    const next = Promise.allSettled([admit(new Budget(), ORIGIN, ORDERS, Date.now() + 20_000, signal())]);
    await vi.advanceTimersByTimeAsync(20_000);
    expect((await next)[0].status).toBe('fulfilled');
    expect(open).toHaveBeenCalled();
    expect(warn).toHaveBeenCalledTimes(1);
    expect(warn.mock.calls.flat().join(' ')).not.toContain('private details');
    if (failure === 'stalled' || failure === 'blocked') {
      openRequest.result = database;
      openRequest.onsuccess();
      expect(database.close).toHaveBeenCalledOnce();
    }
  });

  it('bounds a persisted pause and reservation after a clock step backwards', async () => {
    const a = client();
    await a.response(ORIGIN, 429, 'Retry-After: 3600');
    vi.setSystemTime(1000);
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 300_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    await vi.advanceTimersByTimeAsync(300_000);
    const waiting = admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal());
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1200);
    await waiting;
  });
});

describe('cross-worker Hyperliquid info admission', () => {
  it('refills to one full bucket after idle without accumulating extra capacity', async () => {
    const a = client();
    await spend(a);
    await vi.advanceTimersByTimeAsync(120_000);
    await spend(a);
    let admitted = false;
    const next = admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      admitted = true;
    });
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1199);
    expect(admitted).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await next;
    expect(admitted).toBe(true);
  });

  it('shares admission within a realm when IndexedDB is unavailable', async () => {
    vi.stubGlobal('indexedDB', undefined);
    const { HyperliquidInfoBudget: Budget } = await import('./hyperliquidInfoBudget');
    await spend(new Budget());
    let admitted = false;
    const next = admit(new Budget(), ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      admitted = true;
    });
    await vi.advanceTimersByTimeAsync(1199);
    expect(admitted).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await next;
    expect(admitted).toBe(true);
  });

  it('shares weighted admission across independent worker database connections', async () => {
    const a = client();
    const b = client();
    await spend(a);
    let admitted = false;
    const next = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      admitted = true;
    });
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1199);
    expect(admitted).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await next;
    expect(admitted).toBe(true);
  });

  it('does not fuse mainnet and testnet budgets', async () => {
    const a = client();
    await spend(a);
    await admit(a, 'https://api.hyperliquid-testnet.xyz', ORDERS, Date.now() + 20_000, signal());
  });

  it('refuses a reservation beyond its deadline without sending or extending the queue', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const a = client();
    const b = client();
    await spend(a);
    await expect(admit(b, ORIGIN, ORDERS, Date.now() + 1000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    const next = admit(b, ORIGIN, ORDERS, Date.now() + 2000, signal());
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1200);
    await next;
    expect(warn).not.toHaveBeenCalled();
  });

  it('cancels an aborted queued read and never admits it later', async () => {
    const a = client();
    await spend(a);
    const controller = new AbortController();
    const waiting = admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, controller.signal);
    const rejection = expect(waiting).rejects.toThrow('disposed');
    await flushDatabase();
    controller.abort(new Error('disposed'));
    await rejection;
    await vi.advanceTimersByTimeAsync(20_000);
  });

  it('shares Retry-After and re-spaces existing reservations after the pause', async () => {
    const a = client();
    const b = client();
    const sends: number[] = [];
    // Renewing leases performs real IDB I/O; settle it between simulated polling turns.
    const advance = async (ms: number) => {
      for (let left = ms; left > 0; left -= 100) {
        await vi.advanceTimersByTimeAsync(Math.min(left, 100));
        await flushDatabase();
      }
    };
    await spend(a);
    const old = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => sends.push(Date.now()));
    await flushDatabase();
    await a.response(ORIGIN, 429, 'Retry-After: 10\r\n');
    const fresh = admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => sends.push(Date.now()));
    await flushDatabase();
    await advance(1200);
    await flushDatabase();
    expect(sends).toEqual([]);
    await advance(8800);
    await flushDatabase();
    expect(sends).toEqual([]);
    await advance(1200);
    await flushDatabase();
    expect(sends).toEqual([1_011_200]);
    await advance(1200);
    await Promise.all([old, fresh]);
    expect(sends).toEqual([1_011_200, 1_012_400]);
  });

  it('honors a ban longer than the read deadline by refusing rather than dispatching late', async () => {
    const a = client();
    await a.response(ORIGIN, 429, 'retry-after: 30');
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
  });

  it('accepts HTTP-date Retry-After and ignores a successful response header', async () => {
    const a = client();
    await a.response(ORIGIN, 200, 'Retry-After: 60');
    await admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
    await a.response(ORIGIN, 429, 'Retry-After: ' + new Date(Date.now() + 30_000).toUTCString());
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
  });

  it('backs off repeated headerless 429s and caps overflowing header values', async () => {
    const a = client();
    await a.response(ORIGIN, 429, '');
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 4999, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    await vi.advanceTimersByTimeAsync(5000);
    await client().response(ORIGIN, 429, '');
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 9999, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    await a.response(ORIGIN, 429, 'Retry-After: 1e308');
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 299_999, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
  });

  it.each([
    ['clearinghouseState', 2],
    ['userRole', 60],
    ['metaAndAssetCtxs', 20],
    ['frontendOpenOrders', 20],
    ['userFillsByTime', 120],
    // AGT-113: a body with no readable span reserves the 6,000-row maximum (was 104).
    ['candleSnapshot', 120],
  ])('reserves the documented weight for %s including bounded reply surcharges', (type, weight) => {
    expect(hyperliquidInfoWeight(JSON.stringify({ type }))).toBe(weight);
  });

  const candles = (interval: string, startTime: unknown, endTime: unknown) =>
    JSON.stringify({ type: 'candleSnapshot', req: { coin: 'BTC', interval, startTime, endTime } });
  const HOUR = 3_600_000;
  const T = Date.parse('2026-11-20T20:33:08Z');
  it.each([
    // E6Z's sampled first reads: Hyperliquid returned 330, 95 and 0 candles for these.
    ['a 330-bar 1m chart read', candles('1m', T - 329 * 60_000, T), 26],
    ['a 330-bar 4h chart read', candles('4h', T - 329 * 4 * HOUR, T), 26],
    ['a 330-day daily read', candles('1d', T - 330 * 24 * HOUR, T), 26],
    // Both boundary candles return: 10:30..12:00 on 1h is 10:00, 11:00 and 12:00.
    ['a span crossing three hourly opens', candles('1h', 10.5 * HOUR, 12 * HOUR), 21],
    ['a zero-width span', candles('1m', T, T), 21],
    // Hyperliquid returned 5,182 rows for a full 1m reply, so the cap is 6,000 rows.
    ['a span beyond 6,000 candles', candles('1m', 0, T), 120],
    ['a two-month span of 30-day buckets', candles('1M', 0, 60 * 24 * HOUR), 21],
    ['an unknown interval', candles('7m', 0, HOUR), 120],
    ['a reversed span', candles('1m', T, T - HOUR), 120],
    ['a string timestamp', candles('1m', String(T - HOUR), T), 120],
    ['a missing request', JSON.stringify({ type: 'candleSnapshot' }), 120],
  ])('reserves %s by its requested span', (_label, body, weight) => {
    expect(hyperliquidInfoWeight(body)).toBe(weight);
  });

  it("admits a chart's first reads behind a saturated bulk ceiling before their 20 s deadline", async () => {
    // AGT-113: at 104 each, the fourth read needed 25 s of refill and expired at 20 s.
    const budget = client();
    await spend(budget, 800);
    const start = Date.now();
    const body = candles('1m', T - 329 * 60_000, T);
    const sent: number[] = [];
    const reads = [0, 1, 2, 3].map(async () => {
      const deadline = start + 20_000;
      const grant = await budget.wait(ORIGIN, body, deadline, signal(), 'bulk');
      return budget.admitDispatch(ORIGIN, grant, deadline, signal(), () => sent.push(Date.now() - start));
    });
    const settled = Promise.allSettled(reads);
    await vi.advanceTimersByTimeAsync(20_000);
    expect((await settled).map((read) => read.status)).toEqual(Array(4).fill('fulfilled'));
    expect(sent).toHaveLength(4);
    expect(Math.max(...sent)).toBeLessThan(20_000);
  });
});

describe('managed transport admission', () => {
  it.each(['legacy', 'managed'] as const)(
    'dispatches a cold discovery burst without spacing through %s HTTP',
    async (mode) => {
      vi.stubGlobal('indexedDB', factory);
      const { createEngineTransport } = await import('./engine');
      const sends: number[] = [];
      const send = async () => {
        sends.push(Date.now());
        return { status: 200, headers: '', body: new Uint8Array() };
      };
      const transport = createEngineTransport(
        'hyperliquid',
        { key: '', secret: '', publicDataOnly: true },
        {
          ...nativeTransport(),
          request: send,
          prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: send }) }),
        },
      );
      try {
        for (let request = 1; request <= 12; request++) {
          const packet = {
            request,
            method: 'POST' as const,
            url: ORIGIN + '/info',
            headers: {},
            body: JSON.stringify({ type: request === 2 ? 'perpDexs' : 'metaAndAssetCtxs' }),
          };
          if (mode === 'legacy') await transport.request(packet);
          else await (await transport.prepareHttp!({ ...packet, intent: 'public' })).bind(packet).dispatch();
        }
        expect(sends).toEqual(Array(12).fill(1_000_000));
      } finally {
        transport.dispose?.();
      }
    },
  );

  it('does not spend the storage warning on an aborted 429 response', async () => {
    vi.stubGlobal('indexedDB', factory);
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const response = vi
      .spyOn(budgetModule.HyperliquidInfoBudget.prototype, 'response')
      .mockImplementationOnce(() => new Promise(() => undefined))
      .mockRejectedValue(new Error('storage failure'));
    const { createEngineTransport } = await import('./engine');
    const transport = createEngineTransport(
      'hyperliquid',
      { key: '', secret: '', publicDataOnly: true },
      { ...nativeTransport(), request: async () => ({ status: 429, headers: '', body: new Uint8Array() }) },
    );
    const controller = new AbortController();
    const packet = { request: 1, method: 'POST' as const, url: ORIGIN + '/info', headers: {}, body: ORDERS };
    try {
      const first = transport.request({ ...packet, signal: controller.signal });
      for (let i = 0; i < 4 && response.mock.calls.length === 0; i++) await flushDatabase();
      expect(response).toHaveBeenCalledOnce();
      controller.abort();
      expect((await first).status).toBe(429);
      expect(warn).not.toHaveBeenCalled();
      const next = transport.request({ ...packet, request: 2 });
      await flushDatabase();
      await vi.advanceTimersByTimeAsync(1200);
      expect((await next).status).toBe(429);
      expect(warn).toHaveBeenCalledOnce();
    } finally {
      transport.dispose?.();
    }
  });

  it.each(['rejected', 'thrown', 'stalled'])(
    'keeps a successful HTTP answer when response bookkeeping is %s',
    async (failure) => {
      vi.stubGlobal('indexedDB', factory);
      const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
      const budget = await import('./hyperliquidInfoBudget');
      vi.spyOn(budget.HyperliquidInfoBudget.prototype, 'response').mockImplementation(() => {
        if (failure === 'thrown') throw new Error('private details');
        return failure === 'rejected' ? Promise.reject(new Error('private details')) : new Promise(() => undefined);
      });
      const { createEngineTransport } = await import('./engine');
      const transport = createEngineTransport(
        'hyperliquid',
        { key: '', secret: '', publicDataOnly: true },
        { ...nativeTransport(), request: async () => ({ status: 200, headers: '', body: new Uint8Array([42]) }) },
      );
      try {
        for (const request of [1, 2]) {
          const response = transport.request({
            request,
            method: 'POST',
            url: ORIGIN + '/info',
            headers: {},
            body: ORDERS,
          });
          await flushDatabase();
          await vi.advanceTimersByTimeAsync(1200);
          expect(await response).toMatchObject({ status: 200, body: new Uint8Array([42]) });
        }
        expect(warn).toHaveBeenCalledTimes(failure === 'stalled' ? 0 : 1);
        expect(warn.mock.calls.flat().join(' ')).not.toContain('private details');
      } finally {
        transport.dispose?.();
      }
    },
  );

  it.each([
    ['legacy', 'frontendOpenOrders', 20],
    ['managed', 'frontendOpenOrders', 20],
    ['managed', 'metaAndAssetCtxs', 20],
    // AGT-113: a span-less candle body reserves the 6,000-row maximum (was 104).
    ['managed', 'candleSnapshot', 120],
  ] as const)(
    'applies the shared budget to two actual %s transports for %s before dispatch',
    async (mode, type, weight) => {
      vi.stubGlobal('indexedDB', factory);
      const { createEngineTransport } = await import('./engine');
      const sends: number[] = [];
      const base = {
        ...nativeTransport(),
        request: async () => {
          sends.push(Date.now());
          return { status: 200, headers: '', body: new Uint8Array() };
        },
        prepareHttp: () => ({
          bind: () => ({
            ready: () => true,
            dispatch: () => {
              sends.push(Date.now());
              return Promise.resolve({ status: 200, headers: '', body: new Uint8Array() });
            },
          }),
        }),
      };
      const a = createEngineTransport('hyperliquid', { key: '', secret: '', publicDataOnly: true }, base);
      const b = createEngineTransport('hyperliquid', { key: '', secret: '', publicDataOnly: true }, base);
      const packet = {
        request: 1,
        method: 'POST' as const,
        url: ORIGIN + '/info',
        headers: {},
        body: JSON.stringify({ type }),
        timeoutMs: 20_000,
      };
      const execute = async (transport: typeof a, request: typeof packet) => {
        if (mode === 'legacy') return transport.request(request);
        const prepared = await transport.prepareHttp!({ ...request, intent: 'public' });
        return prepared.bind(request).dispatch();
      };
      try {
        const capacity = 800;
        const initial = Math.floor(capacity / weight);
        const delay = ((initial + 1) * weight - capacity) * 60;
        for (let request = 1; request <= initial; request++) await execute(a, { ...packet, request });
        const next = execute(b, { ...packet, request: initial + 1 });
        await flushDatabase();
        expect(sends).toEqual(Array(initial).fill(1_000_000));
        await vi.advanceTimersByTimeAsync(delay);
        await next;
        expect(sends).toEqual([...Array(initial).fill(1_000_000), 1_000_000 + delay]);
      } finally {
        a.dispose?.();
        b.dispose?.();
      }
    },
  );

  it('propagates a transport 429 pause to another engine without dispatching past its deadline', async () => {
    vi.stubGlobal('indexedDB', factory);
    const { createEngineTransport } = await import('./engine');
    const request = vi.fn(async () => ({ status: 429, headers: 'Retry-After: 30', body: new Uint8Array() }));
    const base = { ...nativeTransport(), request };
    const options = { key: '', secret: '', publicDataOnly: true };
    const a = createEngineTransport('hyperliquid', options, base);
    const b = createEngineTransport('hyperliquidspot', options, base);
    const packet = {
      request: 1,
      method: 'POST' as const,
      url: ORIGIN + '/info',
      headers: {},
      body: ORDERS,
      timeoutMs: 20_000,
    };
    try {
      expect((await a.request(packet)).status).toBe(429);
      await expect(b.request({ ...packet, request: 2 })).rejects.toMatchObject({
        code: 'HTTP_PREPARATION_TIMED_OUT',
      });
      expect(request).toHaveBeenCalledTimes(1);
    } finally {
      a.dispose?.();
      b.dispose?.();
    }
  });
});

describe('independent review boundaries', () => {
  it('review: independent module realms share the healthy bucket atomically', async () => {
    const a = client();
    await spend(a);
    vi.resetModules();
    const realm = await import('./hyperliquidInfoBudget');
    const b = new realm.HyperliquidInfoBudget(new realm.IndexedInfoBudgetStorage(factory));
    let admitted = false;
    const waiting = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => (admitted = true));
    await flushDatabase();
    expect(admitted).toBe(false);
    await vi.advanceTimersByTimeAsync(1199);
    expect(admitted).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await waiting;
    expect(admitted).toBe(true);
  });

  it('review: documents cold unavailable storage multiplying the burst across realms', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const unavailable = {
      open: () => {
        throw new DOMException('denied', 'SecurityError');
      },
    } as unknown as IDBFactory;
    const a = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(unavailable));
    await spend(a);
    vi.resetModules();
    const realm = await import('./hyperliquidInfoBudget');
    const b = new realm.HyperliquidInfoBudget(new realm.IndexedInfoBudgetStorage(unavailable));
    await spend(b);
    expect(Date.now()).toBe(1_000_000);
  });

  it.each([
    [false, false],
    [true, false],
    [false, true],
    [true, true],
  ])(
    'prepared unsent read respects a later 429: separate realms=%s, already bound=%s',
    async (separateRealm, alreadyBound) => {
      vi.stubGlobal('indexedDB', factory);
      const { createEngineTransport } = await import('./engine');
      const sends: string[] = [];
      const packet = { request: 1, method: 'POST' as const, url: ORIGIN + '/info', headers: {}, body: ORDERS };
      const a = createEngineTransport(
        'hyperliquid',
        { key: '', secret: '', publicDataOnly: true },
        {
          ...nativeTransport(),
          prepareHttp: () => ({
            bind: () => ({
              ready: () => true,
              dispatch: async () => {
                sends.push('prepared after 429');
                return { status: 200, headers: '', body: new Uint8Array() };
              },
            }),
          }),
        },
      );
      if (separateRealm) vi.resetModules();
      const createOther = separateRealm ? (await import('./engine')).createEngineTransport : createEngineTransport;
      const b = createOther(
        'hyperliquidspot',
        { key: '', secret: '', publicDataOnly: true },
        {
          ...nativeTransport(),
          request: async () => {
            sends.push('429');
            return { status: 429, headers: 'Retry-After: 30', body: new Uint8Array() };
          },
        },
      );
      try {
        const prepared = await a.prepareHttp!({ ...packet, intent: 'public' });
        const bound = alreadyBound ? prepared.bind(packet) : undefined;
        expect(sends).toEqual([]);
        expect((await b.request({ ...packet, request: 2 })).status).toBe(429);
        await expect(b.request({ ...packet, request: 3 })).rejects.toMatchObject({
          code: 'HTTP_PREPARATION_TIMED_OUT',
        });
        await expect(Promise.resolve().then(() => (bound ?? prepared.bind(packet)).dispatch())).rejects.toMatchObject({
          code: 'HTTP_PREPARATION_TIMED_OUT',
        });
        expect(sends).toEqual(['429']);
      } finally {
        a.dispose?.();
        b.dispose?.();
      }
    },
  );
});

it('does not repeat a physical send when its final admission transaction fails after handoff', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  const budget = client();
  const controller = new AbortController();
  const generation = await budget.wait(ORIGIN, ORDERS, Date.now() + 20_000, controller.signal, 'critical');
  const put = IDBObjectStore.prototype.put;
  let clockWrites = 0;
  vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, ...args) {
    if (args[1] === ORIGIN && ++clockWrites === 2) throw new DOMException('full', 'QuotaExceededError');
    return put.apply(this, args);
  });
  const send = vi.fn(() => 42);
  expect(await budget.admitDispatch(ORIGIN, generation, Date.now() + 20_000, controller.signal, send)).toBe(42);
  await flushDatabase();
  expect(send).toHaveBeenCalledOnce();
  expect(warn).toHaveBeenCalledOnce();
  vi.resetModules();
  const realm = await import('./hyperliquidInfoBudget');
  const peerBudget = new realm.HyperliquidInfoBudget(new realm.IndexedInfoBudgetStorage(factory));
  await spend(peerBudget, 980);
  let peerSent = false;
  const peer = admit(peerBudget, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
    peerSent = true;
  });
  await flushDatabase();
  expect(peerSent).toBe(false);
  await vi.advanceTimersByTimeAsync(1200);
  await peer;
});

it.each(['memory', 'indexed'] as const)(
  'does not charge abandoned preparation or queued grants with %s storage',
  async (mode) => {
    if (mode === 'memory') vi.stubGlobal('indexedDB', undefined);
    const a = mode === 'memory' ? new budgetModule.HyperliquidInfoBudget() : client();
    const b = mode === 'memory' ? new budgetModule.HyperliquidInfoBudget() : client();
    await spend(a, 960);
    const controllers = Array.from({ length: 4 }, () => new AbortController());
    const pending = Promise.allSettled(
      controllers.map((controller) => a.wait(ORIGIN, '{"type":"userRole"}', Date.now() + 20_000, controller.signal)),
    );
    await flushDatabase();
    controllers.forEach((controller) => controller.abort());
    await pending;
    let sent = false;
    const peer = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      sent = true;
    });
    await flushDatabase();
    expect(sent).toBe(true);
    await peer;
    await b.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    await admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
  },
);

it('never refunds a request handed to fetch when the caller aborts', async () => {
  const a = client();
  const controller = new AbortController();
  const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, controller.signal, 'critical');
  const send = vi.fn();
  await a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, controller.signal, send);
  controller.abort();
  await spend(a, 980);
  let sent = false;
  const peer = admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
    sent = true;
  });
  await flushDatabase();
  expect(sent).toBe(false);
  await vi.advanceTimersByTimeAsync(1200);
  await peer;
  expect(send).toHaveBeenCalledOnce();
});

it('does not charge a managed claim that waits without dispatching', async () => {
  vi.stubGlobal('indexedDB', factory);
  const { createEngineTransport } = await import('./engine');
  const send = vi.fn(async () => ({ status: 200, headers: '', body: new Uint8Array() }));
  const transport = createEngineTransport(
    'hyperliquid',
    { key: '', secret: '', publicDataOnly: true },
    {
      ...nativeTransport(),
      request: send,
      prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: send }) }),
    },
  );
  const packet = { request: 1, method: 'POST' as const, url: ORIGIN + '/info', headers: {}, body: ORDERS };
  try {
    const bound = (await transport.prepareHttp!({ ...packet, intent: 'public' })).bind(packet);
    await bound.admitDispatch!(() => undefined);
    expect(send).not.toHaveBeenCalled();
    await spend(client());
    let done = false;
    const next = admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      done = true;
    });
    await flushDatabase();
    expect(done).toBe(false);
    await vi.advanceTimersByTimeAsync(1200);
    await next;
  } finally {
    transport.dispose?.();
  }
});

it('atomically charges concurrent dispatches across workers while granting preparations freely', async () => {
  const a = client();
  const b = client();
  const deadline = Date.now() + 20_000;
  const grants = await Promise.all(
    Array.from({ length: 60 }, (_, index) => (index % 2 ? a : b).wait(ORIGIN, ORDERS, deadline, signal(), 'critical')),
  );
  const sends: number[] = [];
  const requests = Promise.all(
    grants.map((grant, index) =>
      (index % 2 ? a : b).admitDispatch(ORIGIN, grant, deadline, signal(), () => {
        sends.push(Date.now());
      }),
    ),
  );
  for (let i = 0; i < 30; i++) await flushDatabase();
  expect(sends).toEqual(Array(50).fill(1_000_000));
  for (let step = 0; step < 120; step++) {
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(100);
  }
  await flushDatabase();
  await requests;
  expect(sends).toHaveLength(60);
  expect(sends.filter((at) => at < 1_001_200)).toHaveLength(50);
});

it.each([false, true])(
  'commits the charge before fetch so a write failure cannot hide spend from a peer (failure=%s)',
  async (failure) => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const a = client();
    await spend(a, 980);
    await flushDatabase();
    const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    if (failure)
      vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementationOnce(() => {
        throw new DOMException('full', 'QuotaExceededError');
      });
    const physical = vi.fn();
    const pending = Promise.allSettled([a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), physical)]);
    await flushDatabase();
    vi.resetModules();
    const realm = await import('./hyperliquidInfoBudget');
    const b = new realm.HyperliquidInfoBudget(new realm.IndexedInfoBudgetStorage(factory));
    let peerSent = false;
    const peer = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      peerSent = true;
    });
    await flushDatabase();
    expect(physical).toHaveBeenCalledTimes(failure ? 0 : 1);
    expect(peerSent).toBe(failure);
    await vi.advanceTimersByTimeAsync(1200);
    await peer;
    await vi.advanceTimersByTimeAsync(20_000);
    await pending;
  },
);

it.each(['cancel', 'pause'] as const)(
  'refunds a durable reservation only before dispatch and within its generation: %s',
  async (cause) => {
    const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
    const a = new budgetModule.HyperliquidInfoBudget(storage);
    const b = client();
    const controller = new AbortController();
    const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, controller.signal, 'critical');
    const update = storage.update.bind(storage);
    vi.spyOn(storage, 'update').mockImplementationOnce(async (...args) => {
      const reserved = await update(...args);
      if (cause === 'cancel') controller.abort(new Error('disposed'));
      else await b.response(ORIGIN, 429, 'Retry-After: 10');
      return reserved;
    });
    const send = vi.fn();
    await expect(a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, controller.signal, send)).rejects.toThrow();
    expect(send).not.toHaveBeenCalled();
    if (cause === 'cancel') await spend(b);
    else await vi.advanceTimersByTimeAsync(10_000);
    let peerSent = false;
    const peer = admit(b, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
      peerSent = true;
    });
    await flushDatabase();
    expect(peerSent).toBe(false);
    await vi.advanceTimersByTimeAsync(1199);
    expect(peerSent).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await peer;
  },
);

it.each(['admission', 'handoff'] as const)(
  'applies a replayed refund once after %s refusal while preserving concurrent spend',
  async (refusal) => {
    const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(storage);
    const peer = client();
    const update = storage.update.bind(storage);
    const startedAt = Date.now();
    const deadline = startedAt + 1;
    const dispatchSignal = signal();
    const grant = await budget.wait(ORIGIN, ORDERS, deadline, dispatchSignal, 'critical');
    const failure = new Error('refused before send');
    const send = vi.fn(() => {
      throw failure;
    });
    const updates = vi.spyOn(storage, 'update');
    updates
      .mockImplementationOnce(async (key, change) => {
        const reservation = await update(key, change);
        if (refusal === 'admission') vi.setSystemTime(deadline);
        return reservation;
      })
      .mockImplementationOnce(update)
      .mockImplementationOnce(async (key, change) => {
        const result = await update(key, change);
        await spend(peer, 20);
        await update(key, change);
        return result;
      });
    await spend(peer, 20);
    await expect(budget.admitDispatch(ORIGIN, grant, deadline, dispatchSignal, send, () => false)).rejects.toThrow();
    expect(send).toHaveBeenCalledTimes(refusal === 'handoff' ? 1 : 0);
    expect(updates).toHaveBeenCalledTimes(3);
    await updates.mock.results[2]?.value;
    expect(await update(ORIGIN, (state) => state.nextAt)).toBe(startedAt + 2400);
  },
);

it('replays a detached refusal refund once and releases its receipt slot exactly once', async () => {
  vi.spyOn(console, 'info').mockImplementation(() => undefined);
  const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
  const budget = new budgetModule.HyperliquidInfoBudget(storage);
  const peer = client();
  const update = storage.update.bind(storage);
  const grants = await Promise.all(Array.from({ length: 3 }, () =>
    budget.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical')));
  const startedAt = Date.now();
  await spend(peer, 20);
  const updates = vi.spyOn(storage, 'update');
  const receipts: string[] = [];
  const send = vi.fn();
  const refuse = async (index: number) => {
    const deadline = Date.now() + 1;
    let release!: () => void;
    let settled = false;
    const held = new Promise<void>((resolve) => { release = resolve; });
    updates
      .mockImplementationOnce(async (key, change) => {
        const value = await update(key, change);
        vi.setSystemTime(deadline);
        return value;
      })
      .mockImplementationOnce(update)
      .mockImplementationOnce(async (key, change) => {
        const value = await update(key, (state, shared) => {
          const result = change(state, shared);
          receipts[index] = [...state.refundReceipts!].sort((a, b) => b[1] - a[1])[0][0];
          return result;
        });
        if (index === 0) {
          await spend(peer, 20);
          const debt = await update(key, (state) => state.nextAt);
          await update(key, change);
          expect(await update(key, (state) => state.nextAt)).toBe(debt);
          expect(debt).toBe(startedAt + 2400);
        }
        await held;
        settled = true;
        return value;
      });
    await expect(budget.admitDispatch(ORIGIN, grants[index], deadline, signal(), send, () => false))
      .rejects.toMatchObject({ cause: 'info_admission' });
    const cleanup = updates.mock.results.at(-1)!.value;
    await flushDatabase();
    expect(settled).toBe(false);
    return { release, cleanup };
  };
  const first = await refuse(0);
  first.release();
  await first.cleanup;
  await flushDatabase();
  const second = await refuse(1);
  const third = await refuse(2);
  expect(receipts[1]).toBe(receipts[0]);
  expect(receipts[2]).not.toBe(receipts[0]);
  expect(new Set(receipts.slice(1)).size).toBe(2);
  second.release();
  third.release();
  await Promise.all([second.cleanup, third.cleanup]);
  await flushDatabase();
  expect(send).not.toHaveBeenCalled();
});

it('does not refund twice when cleanup replays during a second storage outage', async () => {
  const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
  const budget = new budgetModule.HyperliquidInfoBudget(storage);
  const peer = client();
  const update = storage.update.bind(storage);
  const transaction = IDBDatabase.prototype.transaction;
  let available = true;
  vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
    if (!available) throw new DOMException('storage unavailable', 'InvalidStateError');
    return transaction.apply(this, args);
  });
  const deadline = Date.now() + 40_000;
  const dispatchSignal = signal();
  const grant = await budget.wait(ORIGIN, ORDERS, deadline, dispatchSignal, 'critical');
  const updates = vi.spyOn(storage, 'update');
  updates
    .mockImplementationOnce(async (key, change) => {
      available = false;
      const reservation = await update(key, change);
      available = true;
      vi.setSystemTime(Date.now() + 30_001);
      await spend(peer, 60);
      return reservation;
    })
    .mockImplementationOnce(update)
    .mockImplementationOnce(async (key, change) => {
      const result = await update(key, change);
      available = false;
      await update(key, change);
      return result;
    });
  const failure = new Error('refused before send');
  await expect(
    budget.admitDispatch(
      ORIGIN,
      grant,
      deadline,
      dispatchSignal,
      () => {
        throw failure;
      },
      () => false,
    ),
  ).rejects.toThrow(failure);
  expect(await update(ORIGIN, (state) => state.nextAt)).toBe(Date.now() + 1200);
});

it('does not let newer cheap reads overtake an older cross-realm dispatch waiter', async () => {
  const a = client();
  await spend(a);
  const deadline = Date.now() + 20_000;
  const sent: string[] = [];
  const older = a.admitDispatch(ORIGIN, { generation: 0, weight: 20, readClass: 'critical' }, deadline, signal(), () =>
    sent.push('orders'),
  );
  await flushDatabase();
  vi.resetModules();
  const realm = await import('./hyperliquidInfoBudget');
  const b = new realm.HyperliquidInfoBudget(new realm.IndexedInfoBudgetStorage(factory));
  await vi.advanceTimersByTimeAsync(120);
  const newer = b.admitDispatch(ORIGIN, { generation: 0, weight: 2, readClass: 'critical' }, deadline, signal(), () =>
    sent.push('state'),
  );
  await flushDatabase();
  expect(sent).toEqual([]);
  for (let step = 0; step < 15; step++) {
    await vi.advanceTimersByTimeAsync(100);
    await flushDatabase();
  }
  await Promise.all([older, newer]);
  expect(sent).toEqual(['orders', 'state']);
});

it.each(['expired', 'cancelled'] as const)('a %s dispatch waiter cannot block a healthy peer', async (cause) => {
  const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
  const a = new budgetModule.HyperliquidInfoBudget(backend);
  await spend(a);
  const sent: string[] = [];
  const controller = new AbortController();
  const deadline = Date.now() + 20_000;
  let abandoned: Promise<unknown> | undefined;
  if (cause === 'expired')
    await backend.update(ORIGIN, (state) => {
      state.dispatchQueue = [{ id: 'dead-worker', until: Date.now() + 2000, readClass: 'critical' }];
    });
  else {
    abandoned = a
      .admitDispatch(ORIGIN, { generation: 0, weight: 20, readClass: 'critical' }, deadline, controller.signal, () =>
        sent.push('cancelled'),
      )
      .catch(() => undefined);
    await flushDatabase();
    controller.abort();
    await abandoned;
  }
  const peer = client().admitDispatch(
    ORIGIN,
    { generation: 0, weight: 20, readClass: 'critical' },
    deadline,
    signal(),
    () => sent.push('peer'),
  );
  await flushDatabase();
  for (let step = 0; step < 21; step++) {
    await vi.advanceTimersByTimeAsync(100);
    await flushDatabase();
  }
  await peer;
  expect(sent).toEqual(['peer']);
});

it('does not require crypto.randomUUID to schedule ordinary reads', async () => {
  vi.stubGlobal('crypto', {});
  const sent = vi.fn();
  await client().admitDispatch(
    ORIGIN,
    { generation: 0, weight: 20, readClass: 'critical' },
    Date.now() + 20_000,
    signal(),
    sent,
  );
  expect(sent).toHaveBeenCalledOnce();
});

describe('critical order reads', () => {
  it('holds 200 weight for critical reads across workers', async () => {
    const ordinary = client();
    const critical = client();
    const grant = await ordinary.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'normal');
    await spend(ordinary, 800);
    const send = vi.fn();
    const waiting = ordinary.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send);
    await flushDatabase();
    expect(send).not.toHaveBeenCalled();
    const urgent = await critical.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    const sent = vi.fn();
    await critical.admitDispatch(ORIGIN, urgent, Date.now() + 20_000, signal(), sent);
    expect(sent).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(2400);
    await waiting;
  });

  it('a critical read passes an older bulk waiter without minting total budget', async () => {
    const a = client();
    const b = client();
    const abort = new AbortController();
    const bulk = await a.wait(
      ORIGIN,
      JSON.stringify({ type: 'candleSnapshot' }),
      Date.now() + 20_000,
      abort.signal,
      'bulk',
    );
    const urgent = await b.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    await spend(a, 900);
    const bulkSend = vi.fn();
    const waiting = Promise.allSettled([a.admitDispatch(ORIGIN, bulk, Date.now() + 20_000, abort.signal, bulkSend)]);
    await flushDatabase();
    const sent = vi.fn();
    const finish = b.admitDispatch(ORIGIN, urgent, Date.now() + 20_000, signal(), sent);
    await flushDatabase();
    expect(sent).toHaveBeenCalledOnce();
    expect(bulkSend).not.toHaveBeenCalled();
    await finish;
    abort.abort();
    await waiting;
    await spend(b, 80);
    await expect(b.wait(ORIGIN, ORDERS, Date.now() + 1, signal(), 'critical')).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
  });

  it('critical grants cannot bypass a shared 429 pause', async () => {
    const a = client();
    const b = client();
    const grant = await b.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    await a.response(ORIGIN, 429, 'Retry-After: 5');
    const send = vi.fn();
    await expect(b.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send)).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    expect(send).not.toHaveBeenCalled();
  });
});

it('preserves critical FIFO when the older high-weight read starts waiting before Prepare completes', async () => {
  const a = client();
  const b = client();
  const abort = new AbortController();
  await spend(a);
  const sent: string[] = [];
  const older = (async () => {
    const grant = await a.wait(ORIGIN, '{"type":"userRole"}', Date.now() + 20_000, abort.signal, 'critical');
    await a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, abort.signal, () => sent.push('role'));
  })();
  const settled = Promise.allSettled([older]);
  try {
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(120);
    const grant = await b.wait(ORIGIN, '{"type":"clearinghouseState"}', Date.now() + 20_000, abort.signal, 'critical');
    const newer = b.admitDispatch(ORIGIN, grant, Date.now() + 20_000, abort.signal, () => sent.push('state'));
    const joined = Promise.allSettled([newer]);
    await flushDatabase();
    expect(sent).toEqual([]);
    for (let i = 0; i < 40; i++) {
      await vi.advanceTimersByTimeAsync(100);
      await flushDatabase();
    }
    await joined;
    await settled;
    expect(sent).toEqual(['role', 'state']);
  } finally {
    abort.abort();
    await settled;
  }
});

it('the real managed transport admits a critical sizing read while its bulk lookup peer waits', async () => {
  vi.stubGlobal('indexedDB', factory);
  const { createEngineTransport } = await import('./engine');
  await spend(client(), 800);
  const sends: string[] = [];
  const raw = {
    ...nativeTransport(),
    prepareHttp: () => ({
      bind: (packet: { readClass?: string }) => ({
        ready: () => true,
        dispatch: async () => {
          sends.push(packet.readClass ?? 'normal');
          return { status: 200, headers: '', body: new Uint8Array() };
        },
      }),
    }),
  };
  const transport = createEngineTransport('hyperliquid', { key: '', secret: '', publicDataOnly: true }, raw);
  const packet = {
    request: 123,
    method: 'POST' as const,
    intent: 'public' as const,
    url: ORIGIN + '/info',
    headers: {},
    timeoutMs: 20_000,
    body: '{"type":"orderStatus","oid":9,"user":"fixture"}',
    readClass: 'critical' as const,
  };
  try {
    let prepared: Awaited<ReturnType<NonNullable<typeof transport.prepareHttp>>> | undefined;
    const pending = Promise.resolve(transport.prepareHttp!(packet)).then((value) => {
      prepared = value;
    });
    void pending.catch(() => undefined);
    await flushDatabase();
    expect(prepared).toBeDefined();
    await pending;
    await prepared!.bind(packet).dispatch();
    expect(sends).toEqual(['critical']);
    const bulkPacket = { ...packet, request: 124, readClass: 'bulk' as const };
    const bulk = (async () => {
      const ready = await transport.prepareHttp!(bulkPacket);
      await ready.bind(bulkPacket).dispatch();
    })();
    await flushDatabase();
    expect(sends).toEqual(['critical']);
    for (let i = 0; i < 3; i++) {
      await vi.advanceTimersByTimeAsync(100);
      await flushDatabase();
    }
    await bulk;
    expect(sends).toEqual(['critical', 'bulk']);
  } finally {
    transport.dispose?.();
  }
});

it('cancelling a quota-waiting critical preparation cannot retire its peer or spend weight', async () => {
  const a = client();
  const b = client();
  const abort = new AbortController();
  await spend(a);
  const sends: string[] = [];
  const first = (async () => {
    const grant = await a.wait(ORIGIN, '{"type":"userRole"}', Date.now() + 20_000, abort.signal, 'critical');
    await a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, abort.signal, () => sends.push('disposed'));
  })();
  const stopped = Promise.allSettled([first]);
  await flushDatabase();
  const peer = (async () => {
    const grant = await b.wait(ORIGIN, '{"type":"userRole"}', Date.now() + 20_000, signal(), 'critical');
    await b.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => sends.push('peer'));
  })();
  await flushDatabase();
  abort.abort();
  await stopped;
  for (let i = 0; i < 40; i++) {
    await vi.advanceTimersByTimeAsync(100);
    await flushDatabase();
  }
  await peer;
  expect(sends).toEqual(['peer']);
});

it('financial reconciliation shares the critical reserve and never exceeds the total quota', async () => {
  const a = client();
  await spend(a, 800);
  const controller = new AbortController();
  const grant = await a.wait(
    ORIGIN,
    '{"type":"clearinghouseState"}',
    Date.now() + 20_000,
    controller.signal,
    'reconciliation',
  );
  const send = vi.fn();
  await a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, controller.signal, send);
  expect(send).toHaveBeenCalledOnce();
  await spend(a, 198);
  await expect(
    a.wait(ORIGIN, '{"type":"clearinghouseState"}', Date.now() + 1, controller.signal, 'reconciliation'),
  ).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
});

it('financial reconciliation cannot bypass the shared 429 pause', async () => {
  const a = client();
  const controller = new AbortController();
  const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, controller.signal, 'reconciliation');
  await a.response(ORIGIN, 429, 'Retry-After: 5');
  const send = vi.fn();
  await expect(a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, controller.signal, send)).rejects.toMatchObject({
    code: 'HTTP_PREPARATION_TIMED_OUT',
  });
  expect(send).not.toHaveBeenCalled();
});

describe('closed info admission timeout diagnosis', () => {
  it('labels a refused quota reservation without changing its deadline or shared pause', async () => {
    const a = client();
    await a.response(ORIGIN, 429, 'retry-after: 30');
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
      cause: 'info_admission',
      message: 'HTTP admission deadline expired',
    });
    await vi.advanceTimersByTimeAsync(30_000);
    // The pause still owns the same empty-bucket refill; no earlier send is granted.
    await expect(admit(client(), ORIGIN, ORDERS, Date.now() + 1, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
      cause: 'info_admission',
    });
  });

  it('labels a final admission refusal and never calls physical handoff', async () => {
    const a = client();
    const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    await client().response(ORIGIN, 429, 'retry-after: 30');
    const send = vi.fn();
    await expect(a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send)).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
      cause: 'info_admission',
      message: 'HTTP admission deadline expired',
    });
    expect(send).not.toHaveBeenCalled();
  });

  it('labels the original deadline timer only while the budget wait is pending', async () => {
    const { HttpPreparationError } = await import('@tealstreet/safe-cex-wasm/host');
    const a = client();
    await spend(a);
    const abort = new AbortController();
    const waiting = a.wait(ORIGIN, ORDERS, Date.now() + 20_000, abort.signal, 'critical');
    const checked = expect(waiting).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
      cause: 'info_admission',
      message: 'HTTP admission deadline expired',
    });
    await flushDatabase();
    abort.abort(new HttpPreparationError('timedOut'));
    await checked;
  });

  it('preserves cancellation and errors after handoff instead of labelling them admission', async () => {
    const { HttpPreparationError } = await import('@tealstreet/safe-cex-wasm/host');
    const a = client();
    const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    const error = new HttpPreparationError('timedOut');
    const send = vi.fn(() => {
      throw error;
    });
    await expect(a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send)).rejects.toBe(error);
    expect(send).toHaveBeenCalledOnce();
    expect(error.cause).toBeUndefined();
    const abort = new AbortController();
    const cancelled = new Error('disposed');
    abort.abort(cancelled);
    await expect(a.wait(ORIGIN, ORDERS, Date.now() + 20_000, abort.signal)).rejects.toBe(cancelled);
  });
});

it.each(['wait', 'dispatch'] as const)(
  'does not relabel a timeout already aborted before %s admission starts',
  async (stage) => {
    const { HttpPreparationError } = await import('@tealstreet/safe-cex-wasm/host');
    const a = client();
    const grant = await a.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    const abort = new AbortController();
    const error = new HttpPreparationError('timedOut');
    abort.abort(error);
    const send = vi.fn();
    const work =
      stage === 'wait'
        ? a.wait(ORIGIN, ORDERS, Date.now() + 20_000, abort.signal)
        : a.admitDispatch(ORIGIN, grant, Date.now() + 20_000, abort.signal, send);
    await expect(work).rejects.toBe(error);
    expect(error.cause).toBeUndefined();
    expect(send).not.toHaveBeenCalled();
  },
);

describe('mid-session storage degradation', () => {
  it('serves two candle reads after an established transaction never answers', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const budget = client();
    await budget.response(ORIGIN, 200, '');
    const stalled = { objectStore: () => ({ get: () => ({}) }), abort: vi.fn() };
    const original = IDBDatabase.prototype.transaction;
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      return this.name === 'safe-cex-hyperliquid-info-budget'
        ? (stalled as unknown as IDBTransaction)
        : original.apply(this, args);
    });
    const send = vi.fn(() => 0);
    const pending = Promise.allSettled(
      [0, 1].map(async () => {
        const controller = new AbortController();
        const body = JSON.stringify({ type: 'candleSnapshot' });
        const deadline = Date.now() + 20_000;
        const grant = await budget.wait(ORIGIN, body, deadline, controller.signal, 'bulk');
        return budget.admitDispatch(ORIGIN, grant, deadline, controller.signal, send);
      }),
    );
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    expect(send).toHaveBeenCalledTimes(2);
    expect(await pending).toMatchObject([{ status: 'fulfilled' }, { status: 'fulfilled' }]);
  });

  it.each(['critical', 'reconciliation', 'normal', 'bulk'] as const)(
    'halves both local burst and refill after prior shared storage: %s',
    async (readClass) => {
      vi.spyOn(console, 'warn').mockImplementation(() => undefined);
      await client().response(ORIGIN, 200, '');
      const unavailable = {
        open: () => {
          throw new Error('unavailable');
        },
      } as unknown as IDBFactory;
      const budget = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(unavailable));
      const run = async () => {
        const controller = new AbortController();
        const deadline = Date.now() + 20_000;
        const grant = await budget.wait(ORIGIN, ORDERS, deadline, controller.signal, readClass);
        return budget.admitDispatch(ORIGIN, grant, deadline, controller.signal, () => 0);
      };
      const burst = readClass === 'critical' || readClass === 'reconciliation' ? 25 : 20;
      let burstCompleted = false;
      const sends = Promise.allSettled([
        (async () => {
          for (let i = 0; i < burst; i++) await run();
          burstCompleted = true;
        })(),
      ]);
      await vi.advanceTimersByTimeAsync(0);
      expect(burstCompleted).toBe(true);
      expect(await sends).toMatchObject([{ status: 'fulfilled' }]);
      let completed = false;
      const waiting = run().then(() => {
        completed = true;
      });
      await vi.advanceTimersByTimeAsync(2399);
      expect(completed).toBe(false);
      await vi.advanceTimersByTimeAsync(1);
      await waiting;
      expect(completed).toBe(true);
    },
  );

  it('rejoins shared storage after cooldown and retains a known 429 pause', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const storage = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(storage);
    await budget.response(ORIGIN, 200, '');
    const original = IDBDatabase.prototype.transaction;
    const unavailable = vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (
      this: IDBDatabase,
      ...args
    ) {
      if (this.name === 'safe-cex-hyperliquid-info-budget') throw new DOMException('closed', 'InvalidStateError');
      return original.apply(this, args);
    });
    let initialSent = false;
    const first = Promise.allSettled([
      admit(budget, ORIGIN, ORDERS, Date.now() + 20_000, signal()).then(() => {
        initialSent = true;
      }),
    ]);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(0);
    expect(initialSent).toBe(true);
    await first;
    await budget.response(ORIGIN, 429, 'Retry-After: 45');
    await expect(admit(budget, ORIGIN, ORDERS, Date.now() + 20_000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    unavailable.mockImplementation(original);
    await vi.advanceTimersByTimeAsync(30_000);
    await expect(admit(budget, ORIGIN, ORDERS, Date.now() + 1000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
    await vi.advanceTimersByTimeAsync(16_200);
    await admit(budget, ORIGIN, ORDERS, Date.now() + 20_000, signal());
    expect(unavailable).toHaveBeenCalled();
  });
});

it('tops up a shared reservation if storage degrades immediately before handoff', async () => {
  await client().response(ORIGIN, 200, '');
  const now = Date.now();
  const state = { nextAt: now + 58_800, pausedUntil: 0, generation: 0, failures: 0 };
  let updates = 0;
  const storage = {
    update: async <T>(_key: string, change: (draft: typeof state, shared: boolean) => T) =>
      change(state, ++updates === 1),
  };
  const budget = new budgetModule.HyperliquidInfoBudget(storage);
  const send = vi.fn(() => 0);
  const result = budget.admitDispatch(
    ORIGIN,
    { generation: 0, weight: 20, readClass: 'critical' },
    now + 20_000,
    signal(),
    send,
  );
  await vi.advanceTimersByTimeAsync(1199);
  expect(send).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  await result;
  expect(send).toHaveBeenCalledOnce();
});

it('keeps public-only candle preparation off private proxy authorization and tunnel readiness', async () => {
  vi.stubGlobal('indexedDB', factory);
  const { createEngineTransport } = await import('./engine');
  const { directTransport } = await import('./direct');
  const privateRoute = vi.fn(() => {
    throw new Error('Private route must not prepare public candles');
  });
  const send = vi.fn(async () => ({ status: 200, headers: '', body: new Uint8Array() }));
  const prepare = vi.fn((_packet: { url: string }) => ({ bind: () => ({ ready: () => true, dispatch: send }) }));
  const transport = createEngineTransport(
    'hyperliquid',
    {
      key: '',
      secret: '',
      publicDataOnly: true,
      tealstreetProxy: true,
      tealstreetTunnel: true,
      transport: { ...directTransport, name: 'route-boundary', rest: privateRoute, restAdapter: privateRoute },
    },
    { ...nativeTransport(), request: send, prepareHttp: prepare },
  );
  const packet = {
    request: 1,
    method: 'POST' as const,
    url: ORIGIN + '/info',
    headers: {},
    body: JSON.stringify({ type: 'candleSnapshot' }),
    timeoutMs: 20_000,
  };
  try {
    await (await transport.prepareHttp!({ ...packet, intent: 'public' })).bind(packet).dispatch();
    expect(send).toHaveBeenCalledOnce();
    expect(prepare.mock.calls[0][0].url).toBe(ORIGIN + '/info');
    expect(privateRoute).not.toHaveBeenCalled();
  } finally {
    transport.dispose?.();
  }
});

it('keeps two actual candle transports available when an established IndexedDB stops responding', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  vi.stubGlobal('indexedDB', factory);
  const { createEngineTransport } = await import('./engine');
  const send = vi.fn(async () => ({ status: 200, headers: '', body: new Uint8Array() }));
  const transport = createEngineTransport(
    'hyperliquid',
    { key: '', secret: '', publicDataOnly: true },
    {
      ...nativeTransport(),
      request: send,
      prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: send }) }),
    },
  );
  const packet = {
    request: 1,
    method: 'POST' as const,
    url: ORIGIN + '/info',
    headers: {},
    body: JSON.stringify({ type: 'candleSnapshot' }),
    timeoutMs: 20_000,
  };
  const run = async (request: number) =>
    (await transport.prepareHttp!({ ...packet, request, intent: 'public' })).bind({ ...packet, request }).dispatch();
  try {
    await run(1);
    const stalled = { objectStore: () => ({ get: () => ({}) }), abort: vi.fn() };
    const original = IDBDatabase.prototype.transaction;
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      return this.name === 'safe-cex-hyperliquid-info-budget'
        ? (stalled as unknown as IDBTransaction)
        : original.apply(this, args);
    });
    const pending = Promise.allSettled([run(2), run(3)]);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    expect(send).toHaveBeenCalledTimes(3);
    expect(await pending).toMatchObject([{ status: 'fulfilled' }, { status: 'fulfilled' }]);
  } finally {
    transport.dispose?.();
  }
});

describe('resolved Hyperliquid egress admission', () => {
  const setup = async () => {
    vi.stubGlobal('indexedDB', factory);
    const { createEngineTransport } = await import('./engine');
    const { directTransport } = await import('./direct');
    const tunnel = await import('@tealstreet/http-over-websocket/src/tunnelEndpoints');
    tunnel.resetTunnelLane(true);
    const directSend = vi.fn(async () => ({ status: 200, headers: '', body: new Uint8Array() }));
    const fleetSend = vi.fn(async (config: InternalAxiosRequestConfig = { headers: new AxiosHeaders() }) => ({
      status: 200,
      statusText: 'OK',
      headers: {},
      data: '[]',
      config,
    }));
    const adapter = Object.assign(fleetSend, {
      prepare: async () => ({ bind: () => ({ ready: () => true, dispatch: fleetSend }) }),
    });
    const provider = {
      ...directTransport,
      name: 'egress-budget-fixture',
      publicCorsProxy: () => 'https://fsjnpy143pbz-tyo.tealstreet.io/api/public_proxy',
      rest: ({ options }: { options: { overrideProxyUrl?: string; tealstreetProxy?: boolean } }) => {
        const prefix =
          options.overrideProxyUrl ||
          (options.tealstreetProxy ? 'https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy' : '');
        return { baseURL: prefix ? `${prefix}/${ORIGIN}` : ORIGIN, proxied: Boolean(prefix) };
      },
      restAdapter: ({ options }: { options: { tealstreetTunnel?: boolean } }) =>
        options.tealstreetTunnel === false ? undefined : adapter,
      wsRouting: (_exchange: unknown, options: { proxyRegion?: string }) => ({
        restProxyHost: '',
        howEgress: options.proxyRegion === 'SG' ? ('sg' as const) : ('jp' as const),
        wsPublic: { tunnelled: false },
        wsPrivate: { tunnelled: false },
        wsBusiness: { tunnelled: false },
      }),
    };
    const raw = {
      ...nativeTransport(),
      request: directSend,
      prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: directSend }) }),
    };
    const create = (
      publicDataOnly: boolean,
      options: { proxyRegion?: string; tealstreetTunnel?: boolean; overrideProxyUrl?: string } = {},
    ) =>
      createEngineTransport(
        'hyperliquid',
        {
          key: '',
          secret: '',
          publicDataOnly,
          transport: provider,
          ...options,
        },
        raw,
      );
    const run = async (
      transport: ReturnType<typeof create>,
      publicRead: boolean,
      timeoutMs = 20_000,
      signal?: AbortSignal,
      route?: 'publicCors',
    ) => {
      const packet = {
        request: 1,
        method: 'POST' as const,
        url: ORIGIN + '/info',
        headers: {},
        body: JSON.stringify({ type: publicRead ? 'candleSnapshot' : 'frontendOpenOrders' }),
        timeoutMs,
        readClass: publicRead ? ('bulk' as const) : ('reconciliation' as const),
        signal,
        route,
      };
      const prepared = await transport.prepareHttp!({ ...packet, intent: publicRead ? 'public' : 'primary' });
      return prepared.bind(packet).dispatch();
    };
    return { create, run, directSend, fleetSend, tunnel };
  };

  it('admits direct public candles immediately after the account fleet exhausts its bucket', async () => {
    const { create, run, directSend, fleetSend, tunnel } = await setup();
    const account = create(false);
    const chart = create(true);
    try {
      for (let i = 0; i < 50; i++) await run(account, false);
      expect(fleetSend).toHaveBeenCalledTimes(50);
      let completed = false;
      const candles = Promise.allSettled([run(chart, true, 1000), run(chart, true, 1000)]).then((rows) => {
        completed = rows.every((row) => row.status === 'fulfilled');
      });
      await flushDatabase();
      await vi.advanceTimersByTimeAsync(0);
      await flushDatabase();
      expect(completed).toBe(true);
      expect(directSend).toHaveBeenCalledTimes(2);
      await candles;
    } finally {
      account.dispose?.();
      chart.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('keeps separate account instances on the same resolved fleet coordinated', async () => {
    const { create, run, fleetSend, tunnel } = await setup();
    const a = create(false);
    const b = create(false, { proxyRegion: 'SG' });
    try {
      for (let i = 0; i < 50; i++) await run(a, false);
      await expect(run(b, false, 1000)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
      expect(fleetSend).toHaveBeenCalledTimes(50);
    } finally {
      a.dispose?.();
      b.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('recovers shared legacy pauses after provisional inheritance during an outage', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const shared = client();
    await shared.response(ORIGIN, 429, 'Retry-After: 300');
    let available = false;
    const unstable = {
      open: (name: string, version?: number) => {
        if (!available) throw new DOMException('storage unavailable', 'SecurityError');
        return factory.open(name, version);
      },
    } as IDBFactory;
    const recovering = new budgetModule.HyperliquidInfoBudget(new budgetModule.IndexedInfoBudgetStorage(unstable));
    const fleet = hyperliquidInfoBudgetKey(ORIGIN, 'wss://fsjnpy143pbz-tyo.tealstreet.io/tunnel', true);
    const send = vi.fn(() => 0);
    const dispatch = async (budget: HyperliquidInfoBudget, key: string) => {
      const deadline = Date.now() + 1000;
      const abort = signal();
      const grant = await budget.wait(key, ORDERS, deadline, abort, 'critical');
      return budget.admitDispatch(key, grant, deadline, abort, send);
    };
    await dispatch(recovering, fleet);
    expect(send).toHaveBeenCalledOnce();
    available = true;
    await vi.advanceTimersByTimeAsync(30_001);
    const freshFleet = hyperliquidInfoBudgetKey(ORIGIN, 'wss://other.example.test/tunnel', true);
    await expect(dispatch(shared, freshFleet)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
    await expect(dispatch(recovering, fleet)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
    expect(send).toHaveBeenCalledOnce();
  });

  it('retries legacy inheritance when the target migration could not commit', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const shared = client();
    await shared.response(ORIGIN, 200, '');
    const fleet = hyperliquidInfoBudgetKey(ORIGIN, 'wss://fsjnpy143pbz-tyo.tealstreet.io/tunnel', true);
    const put = IDBObjectStore.prototype.put;
    let failTarget = true;
    vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, value, key) {
      if (key === fleet && failTarget) {
        failTarget = false;
        throw new DOMException('target migration failed', 'UnknownError');
      }
      return put.call(this, value, key);
    });
    const recovering = client();
    await admit(recovering, fleet, ORDERS, Date.now() + 1000, signal());
    await shared.response(ORIGIN, 429, 'Retry-After: 300');
    await vi.advanceTimersByTimeAsync(30_001);
    await expect(admit(recovering, fleet, ORDERS, Date.now() + 1000, signal())).rejects.toMatchObject({
      code: 'HTTP_PREPARATION_TIMED_OUT',
    });
  });

  it('finishes durable inheritance when storage recovers between migration and admission', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    await client().response(ORIGIN, 429, 'Retry-After: 300');
    const fleet = hyperliquidInfoBudgetKey(ORIGIN, 'wss://fsjnpy143pbz-tyo.tealstreet.io/tunnel', true);
    let available = false;
    const unstable = {
      open: (name: string, version?: number) => {
        if (!available) throw new DOMException('storage unavailable', 'SecurityError');
        return factory.open(name, version);
      },
    } as IDBFactory;
    const backend = new budgetModule.IndexedInfoBudgetStorage(unstable);
    const update = backend.update.bind(backend);
    let recoverAfterMigration = true;
    vi.spyOn(backend, 'update').mockImplementation(async (key, change) => {
      const result = await update(key, change);
      if (key === fleet && recoverAfterMigration) {
        recoverAfterMigration = false;
        available = true;
        vi.setSystemTime(Date.now() + 30_001);
      }
      return result;
    });
    const recovering = new budgetModule.HyperliquidInfoBudget(backend);
    const send = vi.fn(() => 0);
    const deadline = Date.now() + 60_000;
    const dispatched = recovering
      .wait(fleet, ORDERS, deadline, signal(), 'critical')
      .then((grant) => recovering.admitDispatch(fleet, grant, deadline, signal(), send));
    await expect(dispatched).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
    expect(send).not.toHaveBeenCalled();
  });

  it('holds legacy unscoped 429 evidence when introducing a fleet bucket', async () => {
    const { create, run, fleetSend, tunnel } = await setup();
    await client().response(ORIGIN, 429, 'Retry-After: 45');
    const account = create(false);
    try {
      await expect(run(account, false, 1000)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
      expect(fleetSend).not.toHaveBeenCalled();
    } finally {
      account.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('does not spread a fleet 429 pause to direct public candles', async () => {
    const { create, run, directSend, fleetSend, tunnel } = await setup();
    fleetSend.mockResolvedValue({
      status: 429,
      statusText: 'limited',
      headers: { 'retry-after': '45' },
      data: '[]',
      config: { headers: new AxiosHeaders() },
    });
    const account = create(false);
    const chart = create(true);
    try {
      await run(account, false);
      await expect(run(account, false, 1000)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
      await run(chart, true, 1000);
      expect(directSend).toHaveBeenCalledOnce();
      expect(fleetSend).toHaveBeenCalledOnce();
    } finally {
      account.dispose?.();
      chart.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('keeps private HTTP fallback in the exhausted tunnel fleet without a resend', async () => {
    const { create, run, directSend, fleetSend, tunnel } = await setup();
    const account = create(false);
    try {
      for (let i = 0; i < 50; i++) await run(account, false);
      const endpoint = tunnel.tunnelEgressUrl('jp');
      for (let i = 0; i < 4; i++) tunnel.noteTunnelDialFailed(tunnel.tunnelDialUrl(endpoint));
      expect(tunnel.tunnelOutage()).toBeDefined();
      await expect(run(account, false, 1000)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
      expect(fleetSend).toHaveBeenCalledTimes(50);
      expect(directSend).not.toHaveBeenCalled();
    } finally {
      account.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('keeps distinct resolved tunnel endpoints in independent fleet buckets', async () => {
    const { create, run, fleetSend, tunnel } = await setup();
    const endpoints = { jp: tunnel.tunnelEgressUrl('jp'), sg: tunnel.tunnelEgressUrl('sg') };
    tunnel.setTunnelEgressUrls({ jp: 'wss://tokyo.example.test/tunnel', sg: 'wss://singapore.example.test/tunnel' });
    const a = create(false);
    const b = create(false, { proxyRegion: 'SG' });
    try {
      for (let i = 0; i < 50; i++) await run(a, false);
      await run(b, false, 1000);
      expect(fleetSend).toHaveBeenCalledTimes(51);
    } finally {
      a.dispose?.();
      b.dispose?.();
      tunnel.setTunnelEgressUrls(endpoints);
      tunnel.resetTunnelLane();
    }
  });

  it('inherits old unscoped debt without copying it repeatedly or weakening later pauses', async () => {
    const { create, run, fleetSend, tunnel } = await setup();
    await spend(client(), 1000);
    const account = create(false);
    try {
      await expect(run(account, false, 1000)).rejects.toMatchObject({ code: 'HTTP_PREPARATION_TIMED_OUT' });
      expect(fleetSend).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(1200);
      await run(account, false, 1000);
      expect(fleetSend).toHaveBeenCalledOnce();
    } finally {
      account.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('keeps a public CORS candle on its own egress after the private fleet is exhausted', async () => {
    const { create, run, directSend, tunnel } = await setup();
    const account = create(false);
    const chart = create(true);
    try {
      for (let i = 0; i < 50; i++) await run(account, false);
      await run(chart, true, 1000, undefined, 'publicCors');
      expect(directSend).toHaveBeenCalledOnce();
    } finally {
      account.dispose?.();
      chart.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('cancels an unsent fleet waiter without a later resend or renewed deadline', async () => {
    const { create, run, fleetSend, tunnel } = await setup();
    const account = create(false);
    try {
      for (let i = 0; i < 50; i++) await run(account, false);
      const controller = new AbortController();
      const pending = Promise.allSettled([run(account, false, 20_000, controller.signal)]);
      await flushDatabase();
      controller.abort(new Error('cancelled'));
      await pending;
      await vi.advanceTimersByTimeAsync(60_000);
      await flushDatabase();
      expect(fleetSend).toHaveBeenCalledTimes(50);
      await expect(run(account, false, 1, controller.signal)).rejects.toThrow('cancelled');
      expect(fleetSend).toHaveBeenCalledTimes(50);
    } finally {
      account.dispose?.();
      tunnel.resetTunnelLane();
    }
  });

  it('does not re-import later direct debt when a new account joins an existing fleet bucket', async () => {
    const { create, run, fleetSend, tunnel } = await setup();
    const first = create(false);
    const peer = create(false);
    try {
      await run(first, false);
      await client().response(ORIGIN, 429, 'Retry-After: 45');
      await run(peer, false, 1000);
      expect(fleetSend).toHaveBeenCalledTimes(2);
    } finally {
      first.dispose?.();
      peer.dispose?.();
      tunnel.resetTunnelLane();
    }
  });
});

it('keys resolved routes without account, credential, query or lane-port identity', () => {
  const direct = hyperliquidInfoBudgetKey(ORIGIN);
  expect(direct).toBe(ORIGIN);
  const privateFleet = hyperliquidInfoBudgetKey(ORIGIN, 'wss://fsjnpy143pbz-tyo.tealstreet.io/tunnel', true);
  expect(hyperliquidInfoBudgetKey(ORIGIN, 'wss://fsjnpy143pbz-tyo.tealstreet.io:8443/tunnel-staging', true)).toBe(
    privateFleet,
  );
  expect(hyperliquidInfoBudgetKey(ORIGIN, 'https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy/')).toBe(
    privateFleet,
  );
  expect(hyperliquidInfoBudgetKey(ORIGIN, 'https://fsjnpy143pbz-tyo.tealstreet.io/api/public_proxy')).not.toBe(
    privateFleet,
  );
  const custom = hyperliquidInfoBudgetKey(
    ORIGIN,
    'https://PRIVATE_USER:PRIVATE_PASS@proxy.example.test/path?credential=PRIVATE_QUERY',
  );
  expect(custom).toBe(hyperliquidInfoBudgetKey(ORIGIN, 'https://proxy.example.test/another-path'));
  expect(custom).not.toContain('PRIVATE');
  expect(custom).not.toBe(direct);
});

// Keep fake time fixed until the scheduler's storage updates (including follow-up updates) finish.
const scheduledClient = () => {
  const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
  const pending = new Set<Promise<unknown>>();
  const storage: InfoBudgetStorage = {
    update(key, change) {
      const operation = backend.update(key, change);
      pending.add(operation);
      void operation.then(
        () => pending.delete(operation),
        () => pending.delete(operation),
      );
      return operation;
    },
  };
  const idle = async () => {
    do {
      await Promise.allSettled([...pending]);
      // Let promise continuations start their next storage update before checking for idle.
      await new Promise<void>((resolve) => setImmediate(resolve));
    } while (pending.size);
  };
  const advance = async (ms: number) => {
    await idle();
    for (let left = ms; left > 0; left -= 100) {
      await vi.advanceTimersByTimeAsync(Math.min(left, 100));
      await idle();
    }
  };
  return { budget: new budgetModule.HyperliquidInfoBudget(storage), idle, advance };
};

// AGT-299: every new public engine discovers perpDexs, 11 perp-dex catalogues and spot (13 x 20 weight),
// all queued at once. Explicit transaction stalls exceed the 1.5 s storage bound, so
// the realm falls back and recovers during the queued work. Normal discovery ranks ahead of a bulk
// chart read until it has queued 5 s; then the chart read ranks ahead of normal work.
describe('repeated public discovery on the direct row', () => {
  const DISCOVERY = [
    JSON.stringify({ type: 'perpDexs' }),
    ...Array.from({ length: 11 }, (_, dex) => JSON.stringify({ type: 'metaAndAssetCtxs', dex: dex ? `d${dex}` : '' })),
    JSON.stringify({ type: 'spotMetaAndAssetCtxs' }),
  ];
  const read = async (budget: HyperliquidInfoBudget, body: string, budgetMs: number) => {
    const deadline = Date.now() + budgetMs;
    const grant = await budget.wait(ORIGIN, body, deadline, signal(), 'normal');
    return budget.admitDispatch(ORIGIN, grant, deadline, signal(), () => grant);
  };
  const discover = (budget: HyperliquidInfoBudget) => DISCOVERY.map((body) => read(budget, body, 60_000));
  // A 330-bar 1m chart read: 26 weight, bulk, inside the page candle command's 20 s bound.
  const chartRead = (budget: HyperliquidInfoBudget) => {
    const end = Date.now();
    const body = JSON.stringify({
      type: 'candleSnapshot',
      req: { coin: 'BTC', interval: '1m', startTime: end - 329 * 60_000, endTime: end },
    });
    return read(budget, body, 20_000);
  };
  const outcome = async (scheduler: ReturnType<typeof scheduledClient>, pending: Promise<unknown>) => {
    let finished = false;
    const settled = pending
      .then(
        (grant) => ({ grant }),
        (error: unknown) => ({ error }),
      )
      .finally(() => {
        finished = true;
      });
    for (let elapsed = 0; !finished && elapsed < 60_000; elapsed += 100) await scheduler.advance(100);
    expect(finished).toBe(true);
    return settled;
  };
  const startEngines = async (scheduler: ReturnType<typeof scheduledClient>, engines: number) => {
    const reads = Array.from({ length: engines }, () => discover(scheduler.budget)).flat();
    await scheduler.idle();
    return reads;
  };

  it('one fresh engine leaves the chart read room within its bound', async () => {
    const scheduler = scheduledClient();
    await spend(scheduler.budget, 600);
    const discovery = await startEngines(scheduler, 1);
    expect(await outcome(scheduler, chartRead(scheduler.budget))).toMatchObject({
      grant: { weight: 26, readClass: 'bulk' },
    });
    expect(await outcome(scheduler, Promise.all(discovery))).toHaveProperty('grant');
  });

  // Inverted from #3810, where three engines' 780 weight of queued discovery starved the chart read.
  it('three fresh engines no longer starve the chart read behind their queued discovery', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const scheduler = scheduledClient();
    await spend(scheduler.budget, 600);
    const discoveryCount = 3 * DISCOVERY.length;
    let attempts = 0;
    let started!: () => void;
    const nextAttempt = () =>
      new Promise<void>((resolve) => {
        started = resolve;
      });
    let transactions = nextAttempt();
    const stalled = vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(() => {
      attempts++;
      if (attempts % discoveryCount === 0) started();
      return { objectStore: () => ({ get: () => ({}) }), abort: vi.fn() } as unknown as IDBTransaction;
    });
    const discovery = Array.from({ length: 3 }, () => discover(scheduler.budget)).flat();
    await transactions;
    transactions = nextAttempt();
    await vi.advanceTimersByTimeAsync(1500);
    await transactions;
    await vi.advanceTimersByTimeAsync(1500);
    await scheduler.idle();
    expect(attempts).toBeGreaterThanOrEqual(2 * discoveryCount);
    expect(warn).toHaveBeenCalledOnce();
    stalled.mockRestore();
    const recoveryAt = Date.now() + 30_000;
    expect(await outcome(scheduler, chartRead(scheduler.budget))).toMatchObject({
      grant: { weight: 26, readClass: 'bulk' },
    });
    await scheduler.advance(recoveryAt - Date.now());
    await scheduler.budget.response(ORIGIN, 200, '');
    expect(info.mock.calls.flat().join(' ')).toContain('storage recovered');
    await outcome(scheduler, Promise.allSettled(discovery));
  });
});

// AGT-299: a queued chart read ages ahead of normal work; Orders and critical reads keep their rank and FIFO.
describe('chart read aging', () => {
  const CHART = JSON.stringify({
    type: 'candleSnapshot',
    req: { coin: 'BTC', interval: '1h', startTime: 0, endTime: 0 },
  });
  const DISCOVERY = JSON.stringify({ type: 'metaAndAssetCtxs' });
  const queue =
    (budget: HyperliquidInfoBudget, sent: string[]) =>
    (label: string, body: string, readClass: 'reconciliation' | 'normal' | 'bulk') => {
      const deadline = Date.now() + 60_000;
      return budget
        .wait(ORIGIN, body, deadline, signal(), readClass)
        .then((grant) => budget.admitDispatch(ORIGIN, grant, deadline, signal(), () => sent.push(label)));
    };
  it('an aged chart read passes queued normal reads but never Orders, and both keep FIFO', async () => {
    const scheduler = scheduledClient();
    const a = scheduler.budget;
    await spend(a);
    const sent: string[] = [];
    const read = queue(a, sent);
    const reads = [read('orders-1', ORDERS, 'reconciliation')];
    await scheduler.idle();
    reads.push(read('normal-1', DISCOVERY, 'normal'));
    await scheduler.idle();
    reads.push(read('chart', CHART, 'bulk'));
    await scheduler.idle();
    reads.push(read('normal-2', DISCOVERY, 'normal'));
    await scheduler.advance(5000);
    reads.push(read('orders-2', ORDERS, 'reconciliation'));
    await scheduler.advance(20_000);
    await Promise.all(reads);
    expect(sent).toEqual(['orders-1', 'orders-2', 'chart', 'normal-1', 'normal-2']);
  });

  it('a chart read queued under 5 s still ranks behind normal work', async () => {
    const scheduler = scheduledClient();
    const a = scheduler.budget;
    await spend(a, 800);
    const sent: string[] = [];
    const read = queue(a, sent);
    const reads = [read('chart', CHART, 'bulk')];
    await scheduler.idle();
    reads.push(read('normal', DISCOVERY, 'normal'));
    await scheduler.advance(4000);
    await Promise.all(reads);
    expect(sent).toEqual(['normal', 'chart']);
  });
});

describe('storage recovery and refusal diagnostics', () => {
  const storedState = async () => {
    const database = await new Promise<IDBDatabase>((resolve, reject) => {
      const open = factory.open('safe-cex-hyperliquid-info-budget', 1);
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    try {
      return await new Promise<{ nextAt: number; generation: number }>((resolve, reject) => {
        const read = database.transaction('budgets', 'readonly').objectStore('budgets').get(ORIGIN);
        read.onsuccess = () => resolve(read.result);
        read.onerror = () => reject(read.error);
      });
    } finally {
      database.close();
    }
  };
  const failNextTransaction = () =>
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementationOnce(() => {
      throw new DOMException('disabled', 'InvalidStateError');
    });

  // Review B on #3810: a fallback 429 and a shared 429 could share one generation number, so a grant
  // charged locally and refused at handoff refunded its cost from the shared post-429 debt.
  it('a fallback 429 the shared row never saw retires locally charged grants on recovery', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const a = client();
    const b = client();
    await a.response(ORIGIN, 200, '');
    failNextTransaction();
    await a.response(ORIGIN, 429, 'Retry-After: 1');
    await b.response(ORIGIN, 429, 'Retry-After: 30');
    const shared = await storedState();
    expect(shared.generation).toBe(1);
    const deadline = Date.now() + 60_000;
    const pending = a.wait(ORIGIN, ORDERS, deadline, signal(), 'critical');
    await vi.advanceTimersByTimeAsync(4000);
    const grant = await pending;
    expect(grant.generation).toBe(1);
    // The claim fails after the cooldown, so its refund is the first write to reach shared storage.
    const claim = a.admitDispatch(
      ORIGIN,
      grant,
      deadline,
      signal(),
      () => {
        vi.setSystemTime(Date.now() + 30_000);
        throw new Error('claim failed');
      },
      () => false,
    );
    await expect(claim).rejects.toThrow('claim failed');
    const recovered = await storedState();
    expect(recovered.generation).toBe(2);
    expect(recovered.nextAt).toBeGreaterThanOrEqual(shared.nextAt);
    expect(info).toHaveBeenCalledWith('Hyperliquid /info budget storage recovered', { local_429: true });
  });

  it('breadcrumbs each fallback and recovery with closed labels only', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const a = client();
    await a.response(ORIGIN, 200, '');
    for (let round = 0; round < 2; round++) {
      failNextTransaction();
      await admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal());
      await vi.advanceTimersByTimeAsync(30_000);
      await a.response(ORIGIN, 200, '');
    }
    expect(info.mock.calls).toEqual([
      ['Hyperliquid /info budget storage fell back to local admission', { storage_failure: 'error' }],
      ['Hyperliquid /info budget storage recovered', { local_429: false }],
      ['Hyperliquid /info budget storage fell back to local admission', { storage_failure: 'error' }],
      ['Hyperliquid /info budget storage recovered', { local_429: false }],
    ]);
    expect(JSON.stringify(info.mock.calls)).not.toContain(ORIGIN);
  });

  it('attaches the queue and budget state to an admission refusal', async () => {
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const a = client();
    await a.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await admit(a, ORIGIN, ORDERS, Date.now() + 20_000, signal()).catch((error: unknown) => error);
    const facts = {
      info_weight: 20,
      info_read_class: 'critical',
      info_admission_stage: 'prepare',
      info_queue_depth: 0,
      info_queue_ahead: 0,
      info_debt_ms: 90_000,
      info_pause_ms: 30_000,
      info_generation_changed: false,
      info_storage: 'shared',
      info_spend_window_ms: 60_000,
      info_spend_truncated: false,
    };
    expect(refusal).toMatchObject({ cause: 'info_admission', admission: facts });
    expect(info).toHaveBeenCalledWith('Hyperliquid /info admission refused', facts);
    expect(JSON.stringify(info.mock.calls)).not.toContain('local-only');
  });
  it.each(['prepare', 'dispatch'] as const)(
    'reports the top three mixed-class spenders at %s refusal across engines',
    async (stage) => {
      const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
      const backend = () => new budgetModule.IndexedInfoBudgetStorage(factory);
      const account = new budgetModule.HyperliquidInfoBudget(backend(), 'account-worker');
      const peer = new budgetModule.HyperliquidInfoBudget(backend(), 'account-worker');
      const candle = new budgetModule.HyperliquidInfoBudget(backend(), 'page-candle-source');
      const writer = new budgetModule.HyperliquidInfoBudget(backend(), 'page-frame-fed-writer');
      const reader = client();
      const deadline = Date.now() + 20_000;
      const prepared = await reader.wait(ORIGIN, '{}', deadline, signal());
      const charge = async (
        budget: HyperliquidInfoBudget,
        readClass: 'normal' | 'bulk' | 'critical' | 'reconciliation',
        count: number,
      ) => {
        for (let i = 0; i < count; i++) {
          const grant = await budget.wait(ORIGIN, ORDERS, deadline, signal(), readClass);
          await budget.admitDispatch(ORIGIN, grant, deadline, signal(), () => 0);
        }
      };
      await charge(candle, 'bulk', 3);
      await charge(writer, 'normal', 2);
      await charge(account, 'reconciliation', 20);
      await charge(peer, 'reconciliation', 5);
      await charge(writer, 'critical', 20);
      const send = vi.fn();
      const refusal = await (
        stage === 'prepare'
          ? reader.wait(ORIGIN, '{}', Date.now() + 1000, signal())
          : reader.admitDispatch(ORIGIN, prepared, Date.now() + 1000, signal(), send)
      ).catch((error: unknown) => error);
      const facts = {
        info_admission_stage: stage,
        info_debt_ms: 60_000,
        info_spend_window_ms: 60_000,
        info_spend_truncated: false,
        info_spend_1_owner: 'account-worker',
        info_spend_1_class: 'reconciliation',
        info_spend_1_count: 25,
        info_spend_1_weight: 500,
        info_spend_1_ms: 30_000,
        info_spend_1_engines: 2,
        info_spend_2_owner: 'page-frame-fed-writer',
        info_spend_2_class: 'critical',
        info_spend_2_count: 20,
        info_spend_2_weight: 400,
        info_spend_2_ms: 24_000,
        info_spend_2_engines: 1,
        info_spend_3_owner: 'page-candle-source',
        info_spend_3_class: 'bulk',
        info_spend_3_count: 3,
        info_spend_3_weight: 60,
        info_spend_3_ms: 3600,
        info_spend_3_engines: 1,
      };
      expect(refusal).toMatchObject({ cause: 'info_admission', admission: facts });
      expect(info).toHaveBeenCalledWith('Hyperliquid /info admission refused', expect.objectContaining(facts));
      expect(send).not.toHaveBeenCalled();
      expect(JSON.stringify(info.mock.calls)).not.toContain('local-only');
      expect(Object.keys((refusal as { admission: object }).admission)).not.toContain('info_spend_4_owner');
      await vi.advanceTimersByTimeAsync(60_000);
      await account.response(ORIGIN, 429, 'Retry-After: 30');
      const expired = await reader.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
      expect((expired as { admission: object }).admission).not.toHaveProperty('info_spend_1_owner');
    },
  );

  it('bounds engine churn and marks truncated spend without disclosing engine identities', async () => {
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const deadline = Date.now() + 20_000;
    for (let i = 0; i < 130; i++) {
      const budget = new budgetModule.HyperliquidInfoBudget(backend, 'account-worker');
      const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', deadline, signal());
      await budget.admitDispatch(ORIGIN, grant, deadline, signal(), () => 0);
    }
    expect(await backend.update(ORIGIN, (state) => state.spend?.length)).toBe(128);
    const reader = client();
    await reader.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await reader.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({
      admission: {
        info_spend_truncated: true,
        info_spend_1_count: 128,
        info_spend_1_engines: 128,
        info_spend_1_owner: 'account-worker',
        info_spend_1_class: 'normal',
        info_spend_1_ms: 15_360,
      },
    });
    expect(JSON.stringify(info.mock.calls)).not.toMatch(/"engine"|spendState|dispatchRealm/);
  });
  it('does not attribute refunded reservations that never physically sent', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const deadline = Date.now() + 20_000;
    const grant = await budget.wait(ORIGIN, ORDERS, deadline, signal());
    await expect(
      budget.admitDispatch(
        ORIGIN,
        grant,
        deadline,
        signal(),
        () => {
          throw new Error('not sent');
        },
        () => false,
      ),
    ).rejects.toThrow('not sent');
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, ORDERS, Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect((refusal as { admission: object }).admission).not.toHaveProperty('info_spend_1_owner');
  });
  it('preserves cached spend after its debt drains and storage fails', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    vi.setSystemTime(Date.now() + 1000);
    failNextTransaction();
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_spend_1_count: 1, info_spend_1_ms: 120 } });
  });

  it('keeps eviction markers through backward clock steps and out-of-order evictions', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.update(ORIGIN, (state) => {
      state.spendTruncatedUntil = Date.now() + 60_000;
      state.spend = Array.from({ length: 128 }, (_, i) => ({
        id: `fixture:${i}`,
        at: Date.now() - 1000,
        owner: 'account-worker',
        readClass: 'normal',
        engine: `fixture:${i}`,
        count: 1,
        weight: 2,
        ms: 120,
      }));
    });
    vi.setSystemTime(Date.now() - 1000);
    await backend.update(ORIGIN, (state) => {
      state.pausedUntil = 0;
    });
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    vi.setSystemTime(1_059_500);
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_spend_truncated: true } });
  });

  it('inherits admission clocks across egresses without importing spender history', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    await spend(budget);
    const fleet = hyperliquidInfoBudgetKey(ORIGIN, 'https://proxy.example');
    const refusal = await budget.wait(fleet, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_debt_ms: 60_000 } });
    expect((refusal as { admission: object }).admission).not.toHaveProperty('info_spend_1_owner');
  });

  it('retains physical spend when the final transaction cannot persist it', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const grant = await budget.wait(ORIGIN, ORDERS, Date.now() + 20_000, signal(), 'critical');
    const put = IDBObjectStore.prototype.put;
    vi.spyOn(IDBObjectStore.prototype, 'put')
      .mockImplementationOnce(function (this: IDBObjectStore, ...args) {
        return put.apply(this, args);
      })
      .mockImplementationOnce(() => {
        throw new DOMException('full', 'QuotaExceededError');
      });
    const send = vi.fn(() => 42);
    expect(await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send)).toBe(42);
    await flushDatabase();
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, ORDERS, Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(send).toHaveBeenCalledOnce();
    expect(refusal).toMatchObject({
      admission: { info_spend_1_class: 'critical', info_spend_1_count: 1, info_spend_1_ms: 1200 },
    });
  });
  it('preserves sole live spend through recovery and a second outage after clocks tie', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    await budget.response(ORIGIN, 200, '');
    failNextTransaction();
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    vi.setSystemTime(Date.now() + 30_000);
    await budget.response(ORIGIN, 200, '');
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refused = () => budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(await refused()).toMatchObject({ admission: { info_spend_1_count: 1 } });
    failNextTransaction();
    expect(await refused()).toMatchObject({ admission: { info_spend_1_count: 1 } });
  });

  it.each([0, 2000])(
    'replays a committed diagnostic snapshot once with original handoff time (delay=%s)',
    async (delay) => {
      vi.spyOn(console, 'info').mockImplementation(() => undefined);
      const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
      let replay = false;
      const budget = new budgetModule.HyperliquidInfoBudget({
        async update(key, change) {
          const value = await backend.update(key, change);
          if (replay) {
            replay = false;
            vi.setSystemTime(Date.now() + delay);
            await backend.update(key, change);
          }
          return value;
        },
      });
      const start = Date.now();
      const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', start + 20_000, signal());
      const send = vi.fn(() => {
        replay = true;
        return 42;
      });
      expect(await budget.admitDispatch(ORIGIN, grant, start + 20_000, signal(), send)).toBe(42);
      await flushDatabase();
      await budget.response(ORIGIN, 429, 'Retry-After: 30');
      const refused = () => budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
      expect(await refused()).toMatchObject({ admission: { info_spend_1_count: 1, info_spend_1_ms: 120 } });
      vi.setSystemTime(start + 60_001);
      await budget.response(ORIGIN, 429, 'Retry-After: 30');
      expect(((await refused()) as { admission: object }).admission).not.toHaveProperty('info_spend_1_owner');
      expect(send).toHaveBeenCalledOnce();
    },
  );

  it('keeps sparse diagnostics harmless at prepare and dispatch refusal', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await backend.update(ORIGIN, (state) => {
      state.spend = Array(10);
    });
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    await expect(budget.wait(ORIGIN, '{}', Date.now() + 1000, signal())).rejects.toMatchObject({
      cause: 'info_admission',
    });
    await expect(budget.admitDispatch(ORIGIN, grant, Date.now() + 1000, signal(), vi.fn())).rejects.toMatchObject({
      cause: 'info_admission',
    });
  });

  it('ledger quota failures do not degrade admission and old clock writes do not erase spend', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const database = await new Promise<IDBDatabase>((resolve) => {
      const open = factory.open('safe-cex-hyperliquid-info-budget', 1);
      open.onsuccess = () => resolve(open.result);
    });
    await new Promise<void>((resolve) => {
      const tx = database.transaction('budgets', 'readwrite');
      tx.objectStore('budgets').put({ nextAt: Date.now(), pausedUntil: 0, generation: 0, failures: 0 }, ORIGIN);
      tx.oncomplete = () => resolve();
    });
    database.close();
    expect((await backend.readSpend(ORIGIN)).spend?.[0]?.count).toBe(1);
    const put = IDBObjectStore.prototype.put;
    vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, ...args) {
      if (this.name === 'spend') throw new DOMException('quota', 'QuotaExceededError');
      return put.apply(this, args);
    });
    await spend(budget, 800);
    expect(await backend.update(ORIGIN, (state, shared) => ({ shared, debt: state.nextAt - Date.now() }))).toEqual({
      shared: true,
      debt: 48_000,
    });
  });
  it('counts one send when enforcement commits before its completion callback times out', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal(), 'critical');
    const put = IDBObjectStore.prototype.put;
    let clocks = 0;
    vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, ...args) {
      if (args[1] === ORIGIN && ++clocks === 2) {
        const tx = this.transaction;
        const complete = tx.oncomplete!;
        tx.oncomplete = (event) => {
          setTimeout(() => complete.call(tx, event), 1700);
        };
      }
      return put.apply(this, args);
    });
    const send = vi.fn(() => 42);
    expect(await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), send)).toBe(42);
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(1800);
    await flushDatabase();
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_spend_1_count: 1 } });
    expect(send).toHaveBeenCalledOnce();
  });
  it('merges concurrent independent writers in the diagnostic transaction', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const a = client();
    const b = client();
    const deadline = Date.now() + 20_000;
    const grants = await Promise.all([
      a.wait(ORIGIN, '{"type":"allMids"}', deadline, signal(), 'critical'),
      b.wait(ORIGIN, '{"type":"allMids"}', deadline, signal(), 'critical'),
    ]);
    const send = vi.fn();
    await Promise.all([
      a.admitDispatch(ORIGIN, grants[0], deadline, signal(), send),
      b.admitDispatch(ORIGIN, grants[1], deadline, signal(), send),
    ]);
    await flushDatabase();
    const peer = client();
    await peer.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await peer.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(send).toHaveBeenCalledTimes(2);
    expect(refusal).toMatchObject({ admission: { info_spend_1_count: 2, info_spend_1_engines: 2 } });
  });

  it('diagnostic reads cannot trigger admission fallback', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const get = IDBObjectStore.prototype.get;
    vi.spyOn(IDBObjectStore.prototype, 'get').mockImplementation(function (this: IDBObjectStore, ...args) {
      if (this.name === 'spend' || String(args[0]).startsWith('diagnostic-spend:'))
        throw new DOMException('diagnostic read', 'UnknownError');
      return get.apply(this, args);
    });
    await spend(budget, 800);
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_storage: 'shared', info_spend_1_count: 40 } });
  });
  it('a stalled attribution transaction cannot lock admission storage', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.readSpend(ORIGIN);
    const original = IDBDatabase.prototype.transaction;
    let stalled = false;
    const hook = vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (
      this: IDBDatabase,
      ...args
    ) {
      if (this.name === 'safe-cex-hyperliquid-info-spend' && !stalled) {
        stalled = true;
        return { objectStore: () => ({ get: () => ({}) }), abort: vi.fn() } as unknown as IDBTransaction;
      }
      return original.apply(this, args);
    });
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    await spend(budget, 800);
    expect(stalled).toBe(true);
    expect(await backend.update(ORIGIN, (state, shared) => ({ shared, debt: state.nextAt - Date.now() }))).toEqual({
      shared: true,
      debt: 48_000,
    });
    hook.mockRestore();
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
  });
  it('scopes cumulative counters to each resolved egress key', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const budget = client();
    const keys = [ORIGIN, hyperliquidInfoBudgetKey(ORIGIN, 'https://proxy.example')];
    for (const key of keys) {
      const grant = await budget.wait(key, '{"type":"allMids"}', Date.now() + 20_000, signal());
      await budget.admitDispatch(key, grant, Date.now() + 20_000, signal(), () => 0);
      await flushDatabase();
    }
    for (const key of keys) {
      await budget.response(key, 429, 'Retry-After: 30');
      const refusal = await budget.wait(key, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
      expect(refusal).toMatchObject({ admission: { info_spend_1_count: 1, info_spend_1_ms: 120 } });
    }
  });

  it('merges a newer cached cumulative count with an older durable snapshot after quota failure', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const send = async () => {
      const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
      await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
      await flushDatabase();
    };
    await send();
    await backend.readSpend(ORIGIN);
    const put = IDBObjectStore.prototype.put;
    vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, ...args) {
      if (this.name === 'spend') throw new DOMException('quota', 'QuotaExceededError');
      return put.apply(this, args);
    });
    await send();
    await backend.readSpend(ORIGIN);
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 1000, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_spend_1_count: 2, info_spend_1_ms: 240 } });
  });

  it('does not normalize legacy diagnostic arrays while reading enforcement clocks', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const database = await new Promise<IDBDatabase>((resolve) => {
      const open = factory.open('safe-cex-hyperliquid-info-budget', 1);
      open.onupgradeneeded = () => open.result.createObjectStore('budgets');
      open.onsuccess = () => resolve(open.result);
    });
    const spend = Object.assign([], { slice: 0 });
    await new Promise<void>((resolve) => {
      const tx = database.transaction('budgets', 'readwrite');
      tx.objectStore('budgets').put(
        { nextAt: Date.now() + 90_000, pausedUntil: Date.now() + 30_000, generation: 1, failures: 1, spend },
        ORIGIN,
      );
      tx.oncomplete = () => resolve();
    });
    const refusal = await client()
      .wait(ORIGIN, '{}', Date.now() + 90, signal())
      .catch((error: unknown) => error);
    expect(refusal).toMatchObject({
      cause: 'info_admission',
      admission: { info_storage: 'shared', info_pause_ms: 30_000 },
    });
    database.close();
  });

  it('a delayed diagnostic read does not postpone the typed refusal', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    await backend.readSpend(ORIGIN);
    vi.setSystemTime(Date.now() + 101);
    const original = IDBDatabase.prototype.transaction;
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      const tx = original.apply(this, args);
      if (this.name === 'safe-cex-hyperliquid-info-spend' && args[1] === 'readonly') {
        Object.defineProperty(tx, 'oncomplete', {
          configurable: true,
          set(callback) {
            Object.defineProperty(tx, 'oncomplete', {
              configurable: true,
              value: (event: Event) => {
                setTimeout(() => callback(event), 150);
              },
            });
          },
        });
      }
      return tx;
    });
    let refused = false;
    const outcome = budget.wait(ORIGIN, '{}', Date.now() + 90, signal()).catch((error: unknown) => {
      refused = true;
      return error;
    });
    await flushDatabase();
    expect(refused).toBe(true);
    expect(await outcome).toMatchObject({ cause: 'info_admission' });
    await vi.advanceTimersByTimeAsync(150);
  });
  it('retains already cached peer spend when enforcement alone falls back', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const receiver = client();
    await receiver.response(ORIGIN, 200, '');
    const peer = client();
    const grant = await peer.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await peer.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    await receiver.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = () => receiver.wait(ORIGIN, '{}', Date.now() + 90, signal()).catch((error: unknown) => error);
    expect(await refusal()).toMatchObject({
      admission: { info_storage: 'shared', info_spend_1_count: 1, info_spend_1_ms: 120 },
    });
    failNextTransaction();
    expect(await refusal()).toMatchObject({
      admission: { info_storage: 'fallback', info_pause_ms: 30_000, info_spend_1_count: 1, info_spend_1_ms: 120 },
    });
  });

  it('future persisted rows cannot contribute or evict a current physical handoff', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    await backend.update(ORIGIN, (state) => {
      state.spend = Array.from({ length: 128 }, (_, i) => ({
        id: `future:${i}`,
        at: Date.now() + 86_400_000,
        owner: 'account-worker',
        readClass: 'critical',
        engine: `future:${i}`,
        count: 1,
        weight: 2,
        ms: 120,
      }));
    });
    await backend.readSpend(ORIGIN);
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    const stored = await backend.readSpend(ORIGIN);
    expect(stored.spend).toHaveLength(1);
    expect(stored.spend?.[0]).toMatchObject({ at: Date.now(), count: 1, readClass: 'normal' });
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 90, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({
      admission: { info_spend_1_count: 1, info_spend_1_class: 'normal', info_spend_truncated: false },
    });
    expect((refusal as { admission: object }).admission).not.toHaveProperty('info_spend_2_owner');
  });
  it('coalesces handoffs behind one stalled write into one pending snapshot per egress', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.readSpend(ORIGIN);
    const original = IDBDatabase.prototype.transaction;
    let writes = 0;
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      if (this.name === 'safe-cex-hyperliquid-info-spend' && args[1] === 'readwrite' && ++writes === 1) {
        return { objectStore: () => ({ get: () => ({}) }), abort: vi.fn() } as unknown as IDBTransaction;
      }
      return original.apply(this, args);
    });
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    for (let i = 0; i < 12; i++) {
      const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
      await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    }
    await flushDatabase();
    expect(writes).toBe(1);
    await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    expect(writes).toBe(2);
    expect((await backend.readSpend(ORIGIN)).spend?.reduce((sum, row) => sum + row.count, 0)).toBe(12);
  });
  it('persists a write queued after the drain sees no work but before its promise settles', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const snapshot = (count: number) => ({
      spend: [
        {
          id: `race:${count}`,
          at: Date.now(),
          owner: 'account-worker' as const,
          readClass: 'normal' as const,
          engine: 'race:1',
          count: 1,
          weight: 2,
          ms: 120,
        },
      ],
    });
    type Snapshot = ReturnType<typeof snapshot>;
    const diagnostics = (
      backend as unknown as {
        diagnostics: {
          write(key: string, value: Snapshot): void;
          transact(key: string, value?: Snapshot): Promise<Snapshot>;
        };
      }
    ).diagnostics;
    let complete!: () => void;
    const transaction = vi
      .spyOn(diagnostics, 'transact')
      .mockImplementationOnce(
        () =>
          new Promise<Snapshot>((resolve) => {
            complete = () => resolve(snapshot(1));
          }),
      )
      .mockImplementation(async (_key, incoming) => incoming ?? snapshot(0));
    diagnostics.write(ORIGIN, snapshot(1));
    await Promise.resolve();
    complete();
    queueMicrotask(() => diagnostics.write(ORIGIN, snapshot(2)));
    for (let i = 0; i < 8; i++) await Promise.resolve();
    expect(transaction).toHaveBeenCalledTimes(2);
    expect(transaction.mock.calls[1][1]).toEqual(snapshot(2));
  });
  it('normalizes an unchecked JavaScript owner before persistence and diagnostics', async () => {
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend, 'private-owner-do-not-retain' as never);
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    expect(await backend.update(ORIGIN, (state) => state.spend?.[0]?.owner)).toBe('public-only');
    expect((await backend.readSpend(ORIGIN)).spend?.[0]?.owner).toBe('public-only');
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refusal = await budget.wait(ORIGIN, '{}', Date.now() + 90, signal()).catch((error: unknown) => error);
    expect(refusal).toMatchObject({ admission: { info_spend_1_owner: 'public-only' } });
    expect(JSON.stringify(info.mock.calls)).not.toContain('private-owner-do-not-retain');
  });
  it('retains one underlying diagnostic open through caller timeouts during a blocked deletion', async () => {
    const blocker = await new Promise<IDBDatabase>((resolve) => {
      const request = factory.open('safe-cex-hyperliquid-info-spend', 1);
      request.onupgradeneeded = () => request.result.createObjectStore('spend');
      request.onsuccess = () => resolve(request.result);
    });
    const deletion = factory.deleteDatabase('safe-cex-hyperliquid-info-spend');
    await flushDatabase();
    const opened = vi.spyOn(factory, 'open');
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    try {
      for (let i = 0; i < 4; i++) {
        const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
        await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
        await flushDatabase();
        await vi.advanceTimersByTimeAsync(1500);
        await flushDatabase();
      }
      expect(opened.mock.calls.filter(([name]) => name === 'safe-cex-hyperliquid-info-spend')).toHaveLength(1);
      expect(await backend.update(ORIGIN, (_state, shared) => shared)).toBe(true);
    } finally {
      blocker.close();
      await new Promise<void>((resolve, reject) => {
        deletion.onsuccess = () => resolve();
        deletion.onerror = () => reject(deletion.error);
      });
      await flushDatabase();
    }
    expect((await backend.readSpend(ORIGIN)).spend?.reduce((sum, row) => sum + row.count, 0)).toBe(4);
  });
  it('keeps each handoff for exactly 60000 ms without second-bucket rounding', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    vi.setSystemTime(1_000_999);
    const budget = client();
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    vi.setSystemTime(1_060_998);
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const refused = () => budget.wait(ORIGIN, '{}', Date.now() + 90, signal()).catch((error: unknown) => error);
    expect(await refused()).toMatchObject({ admission: { info_spend_1_count: 1 } });
    vi.setSystemTime(1_060_999);
    expect(((await refused()) as { admission: object }).admission).not.toHaveProperty('info_spend_1_owner');
  });

  it('normalizes a mutable JavaScript grant class before retaining diagnostic data', async () => {
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    grant.readClass = 'private-class-do-not-retain' as never;
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await flushDatabase();
    expect((await backend.readSpend(ORIGIN)).spend?.[0]?.readClass).toBe('normal');
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    await expect(budget.admitDispatch(ORIGIN, grant, Date.now() + 90, signal(), vi.fn())).rejects.toMatchObject({
      admission: { info_read_class: 'normal' },
    });
    expect(JSON.stringify(info.mock.calls)).not.toContain('private-class-do-not-retain');
  });

  it('delivers a proven refusal before cleanup finishes and still performs the cleanup', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const source = new budgetModule.IndexedInfoBudgetStorage(factory);
    let hold = false;
    let release!: () => void;
    let cleaned = false;
    const budget = new budgetModule.HyperliquidInfoBudget({
      async update(key, change) {
        if (hold) {
          await new Promise<void>((resolve) => {
            release = resolve;
          });
          cleaned = true;
        }
        try {
          return await source.update(key, change);
        } catch (error) {
          hold = true;
          throw error;
        }
      },
    });
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await source.update(ORIGIN, (state) => {
      state.nextAt = Date.now() + 60_000;
    });
    let refused = false;
    const outcome = budget.admitDispatch(ORIGIN, grant, Date.now() + 90, signal(), vi.fn()).catch((error: unknown) => {
      refused = true;
      return error;
    });
    await flushDatabase();
    expect(refused).toBe(true);
    expect(await outcome).toMatchObject({ cause: 'info_admission' });
    expect(cleaned).toBe(false);
    release();
    await flushDatabase();
    expect(cleaned).toBe(true);
  });

  it('removes timed-out open waiters while retaining one blocked native open', async () => {
    const blocker = await new Promise<IDBDatabase>((resolve) => {
      const request = factory.open('safe-cex-hyperliquid-info-spend', 1);
      request.onupgradeneeded = () => request.result.createObjectStore('spend');
      request.onsuccess = () => resolve(request.result);
    });
    const deletion = factory.deleteDatabase('safe-cex-hyperliquid-info-spend');
    await flushDatabase();
    const opened = vi.spyOn(factory, 'open');
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const diag = (backend as unknown as { diagnostics: { open(): Promise<IDBDatabase>; openWaiters: Set<unknown> } })
      .diagnostics;
    try {
      for (let i = 0; i < 4; i++) {
        const waiting = diag.open().catch(() => undefined);
        await flushDatabase();
        await vi.advanceTimersByTimeAsync(1500);
        await waiting;
        expect(diag.openWaiters.size).toBe(0);
      }
      expect(opened.mock.calls.filter(([name]) => name === 'safe-cex-hyperliquid-info-spend')).toHaveLength(1);
    } finally {
      blocker.close();
      await new Promise<void>((resolve) => {
        deletion.onsuccess = () => resolve();
      });
      await flushDatabase();
    }
  });

  it('bounds inactive diagnostic keys in caches, prefetch state and durable storage', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    for (let i = 0; i < 70; i++) {
      const key = `https://venue-${i}.example`;
      const grant = await budget.wait(key, '{}', Date.now() + 20_000, signal());
      await budget.admitDispatch(key, grant, Date.now() + 20_000, signal(), () => 0);
      await backend.readSpend(key);
    }
    const diag = (
      backend as unknown as { diagnostics: { cache: Map<string, unknown>; refreshedAt: Map<string, number> } }
    ).diagnostics;
    expect(diag.cache.size).toBeLessThanOrEqual(64);
    expect(diag.refreshedAt.size).toBeLessThanOrEqual(64);
    const clocks = (backend as unknown as { snapshots: Map<string, { spend?: unknown }> }).snapshots;
    expect([...clocks.values()].every((state) => state.spend === undefined)).toBe(true);
    const db = await new Promise<IDBDatabase>((resolve) => {
      const open = factory.open('safe-cex-hyperliquid-info-spend', 1);
      open.onsuccess = () => resolve(open.result);
    });
    const count = () =>
      new Promise<number>((resolve) => {
        const read = db.transaction('spend').objectStore('spend').count();
        read.onsuccess = () => resolve(read.result);
      });
    expect(await count()).toBeLessThanOrEqual(64);
    vi.setSystemTime(Date.now() + 60_001);
    const grant = await budget.wait('https://fresh.example', '{}', Date.now() + 20_000, signal());
    await budget.admitDispatch('https://fresh.example', grant, Date.now() + 20_000, signal(), () => 0);
    await backend.readSpend('https://fresh.example');
    expect(diag.cache.size).toBe(1);
    expect(await count()).toBe(1);
    db.close();
  });
  it('bounds fallback diagnostic keys while retaining their enforcement pauses', async () => {
    await client().response(ORIGIN, 200, '');
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage({
      open() {
        throw new DOMException('storage disabled', 'SecurityError');
      },
    } as unknown as IDBFactory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    for (let i = 0; i < 70; i++) {
      const key = `https://fallback-${i}.example`;
      const grant = await budget.wait(key, '{}', Date.now() + 20_000, signal());
      await budget.admitDispatch(key, grant, Date.now() + 20_000, signal(), () => 0);
      if (i === 0) await budget.response(key, 429, 'Retry-After: 30');
    }
    expect(await backend.update('https://fallback-0.example', (state) => state.spend)).toBeUndefined();
    await expect(budget.wait('https://fallback-0.example', '{}', Date.now() + 90, signal())).rejects.toMatchObject({
      cause: 'info_admission',
      admission: { info_storage: 'fallback', info_pause_ms: 30_000 },
    });
  });

  it('timestamps attribution at the adapter handoff after preparation and claim', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    let actualAt = 0;
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => {
      vi.setSystemTime(Date.now() + 2000);
      actualAt = Date.now();
      vi.setSystemTime(Date.now() + 50);
    }, () => true, () => true, () => actualAt);
    await flushDatabase();
    expect((await backend.readSpend(ORIGIN)).spend?.[0]?.at).toBe(actualAt);
  });

  it('delivers the decision refusal before its clock transaction completion callback', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const original = IDBDatabase.prototype.transaction;
    const hook = vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      const tx = original.apply(this, args);
      if (args[0] === 'budgets') Object.defineProperty(tx, 'oncomplete', {
        configurable: true,
        set(callback) {
          Object.defineProperty(tx, 'oncomplete', { configurable: true, value: (event: Event) => setTimeout(() => callback(event), 150) });
        },
      });
      return tx;
    });
    let refusal: unknown;
    const send = vi.fn();
    try {
      const work = budget.admitDispatch(ORIGIN, grant, Date.now() + 90, signal(), send).catch((error: unknown) => { refusal = error; });
      await flushDatabase();
      expect(refusal).toMatchObject({ cause: 'info_admission', admission: { info_storage: 'shared', info_pause_ms: 30_000 } });
      expect(send).not.toHaveBeenCalled();
      await work;
      await vi.advanceTimersByTimeAsync(150);
      await flushDatabase();
    } finally { hook.mockRestore(); }
  });

  it('rejects multi-send rows and keeps duplicate handoffs immutable', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const diag = (backend as unknown as { diagnostics: { write(key: string, value: unknown): void } }).diagnostics;
    const row = { id: 'immutable:1', at: Date.now(), owner: 'public-only', readClass: 'normal', engine: 'immutable:1', count: 1, weight: 2, ms: 120 };
    diag.write(ORIGIN, { spend: [row] });
    await backend.readSpend(ORIGIN);
    vi.setSystemTime(Date.now() + 50);
    diag.write(ORIGIN, { spend: [{ ...row, at: Date.now(), count: 99 }, { ...row, at: Date.now() }] });
    expect((await backend.readSpend(ORIGIN)).spend).toEqual([row]);
  });

  it('evicts future and invalid durable keys and reopens after unexpected close', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.readSpend(ORIGIN);
    const diag = (backend as unknown as { diagnostics: { database?: IDBDatabase } }).diagnostics;
    const db = diag.database!;
    const tx = db.transaction('spend', 'readwrite');
    for (let i = 0; i < 64; i++) tx.objectStore('spend').put({
      touchedAt: Date.now() + (i % 2 ? 86_400_000 : 0),
      spend: [{ id: `invalid:${i}`, at: Date.now() + (i % 2 ? 86_400_000 : 0), owner: 'public-only', readClass: 'normal', engine: 'invalid:1', count: i % 2 ? 1 : 99, weight: 2, ms: 120 }],
    }, `old-${i}`);
    await new Promise<void>((resolve) => { tx.oncomplete = () => resolve(); });
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await backend.readSpend(ORIGIN);
    const count = db.transaction('spend').objectStore('spend').count();
    expect(await new Promise<number>((resolve) => { count.onsuccess = () => resolve(count.result); })).toBe(1);
    // fake-indexeddb declares the constructor where its implementation accepts an instance.
    forceCloseDatabase(db as unknown as Parameters<typeof forceCloseDatabase>[0]);
    await flushDatabase();
    expect(diag.database).toBeUndefined();
    const opened = vi.spyOn(factory, 'open');
    await backend.readSpend(ORIGIN);
    expect(opened).toHaveBeenCalledWith('safe-cex-hyperliquid-info-spend', 1);
    expect(diag.database).not.toBe(db);
  });

  it('closes a mutable grant class before persisting its dispatch lease', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    grant.readClass = 'private-class' as never;
    await backend.update(ORIGIN, (state) => { state.nextAt = Date.now() + 48_000; });
    const controller = new AbortController();
    const waiting = budget.admitDispatch(ORIGIN, grant, Date.now() + 5000, controller.signal, vi.fn()).catch(() => undefined);
    await flushDatabase();
    const queue = await backend.update(ORIGIN, (state) => state.dispatchQueue);
    expect(queue).toMatchObject([{ readClass: 'normal' }]);
    expect(JSON.stringify(queue)).not.toContain('private-class');
    controller.abort();
    await waiting;
  });

  it.each(['abort', 'error', 'timeout'] as const)('reports clock %s after already delivering its refusal', async (mode) => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    const info = vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await budget.response(ORIGIN, 429, 'Retry-After: 30');
    const original = IDBDatabase.prototype.transaction;
    let target: IDBTransaction | undefined;
    vi.spyOn(IDBDatabase.prototype, 'transaction').mockImplementation(function (this: IDBDatabase, ...args) {
      const tx = original.apply(this, args);
      if (!target && args[0] === 'budgets') {
        target = tx;
        if (mode === 'timeout') Object.defineProperty(tx, 'oncomplete', { configurable: true, set() {} });
      }
      return tx;
    });
    const put = IDBObjectStore.prototype.put;
    vi.spyOn(IDBObjectStore.prototype, 'put').mockImplementation(function (this: IDBObjectStore, ...args) {
      const request = put.apply(this, args);
      if (this.transaction === target) {
        if (mode === 'abort') queueMicrotask(() => this.transaction.abort());
        if (mode === 'error') queueMicrotask(() => target!.onerror?.call(target!, new Event('error')));
      }
      return request;
    });
    let refusal: unknown;
    const outcome = budget.admitDispatch(ORIGIN, grant, Date.now() + 90, signal(), vi.fn()).catch((error: unknown) => { refusal = error; });
    await flushDatabase();
    expect(refusal).toMatchObject({ cause: 'info_admission', admission: { info_storage: 'shared' } });
    await outcome;
    if (mode === 'timeout') await vi.advanceTimersByTimeAsync(1500);
    await flushDatabase();
    expect(info).toHaveBeenCalledWith('Hyperliquid /info budget storage fell back to local admission', expect.objectContaining({ storage_failure: mode === 'timeout' ? 'timeout' : 'error' }));
    expect(await backend.update(ORIGIN, (_state, shared) => shared)).toBe(false);
  });

  it('normalizes null durable diagnostics and rejects a far-future truncation marker', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.readSpend(ORIGIN);
    const db = (backend as unknown as { diagnostics: { database: IDBDatabase } }).diagnostics.database;
    const tx = db.transaction('spend', 'readwrite');
    tx.objectStore('spend').put(null, ORIGIN);
    tx.objectStore('spend').put(null, 'null-peer');
    tx.objectStore('spend').put({ touchedAt: Date.now(), spendTruncatedUntil: Date.now() + 86_400_000 }, 'future-marker');
    await new Promise<void>((resolve) => { tx.oncomplete = () => resolve(); });
    expect((await backend.readSpend(ORIGIN)).spend).toBeUndefined();
    expect((await backend.readSpend('future-marker')).spendTruncatedUntil).toBeUndefined();
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    expect((await backend.readSpend(ORIGIN)).spend).toHaveLength(1);
    const count = db.transaction('spend').objectStore('spend').count();
    expect(await new Promise<number>((resolve) => { count.onsuccess = () => resolve(count.result); })).toBe(1);
  });

  it('retains another egress truncation marker independently of its future touchedAt after rollback', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.readSpend(ORIGIN);
    const db = (backend as unknown as { diagnostics: { database: IDBDatabase } }).diagnostics.database;
    const at = Date.now();
    const peer = 'https://peer.example';
    const tx = db.transaction('spend', 'readwrite');
    tx.objectStore('spend').put({ touchedAt: at, spendTruncatedUntil: at + 60_000, spend: [{ id: 'peer:1', engine: 'peer:1', owner: 'public-only', readClass: 'normal', count: 1, weight: 2, ms: 120, at }] }, peer);
    await new Promise<void>((resolve) => { tx.oncomplete = () => resolve(); });
    vi.setSystemTime(at - 1000);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
    await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await backend.readSpend(ORIGIN);
    expect(await backend.readSpend(peer)).toMatchObject({ spend: [], spendTruncatedUntil: at + 60_000 });
    vi.setSystemTime(at + 59_999);
    expect((await backend.readSpend(peer)).spendTruncatedUntil).toBe(at + 60_000);
    vi.setSystemTime(at + 60_000);
    expect((await backend.readSpend(peer)).spendTruncatedUntil).toBeUndefined();
  });

  it('invalidates cached markers when a later rollback exceeds their bound', async () => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const expiry = Date.now() + 60_000;
    const diagnostics = (backend as unknown as { diagnostics: { write(key: string, value: unknown): void } }).diagnostics;
    diagnostics.write(ORIGIN, { spendTruncatedUntil: expiry });
    await backend.readSpend(ORIGIN);
    vi.setSystemTime(Date.now() - 300_000);
    expect(backend.spendSnapshot(ORIGIN).spendTruncatedUntil).toBe(expiry);
    vi.setSystemTime(Date.now() - 1);
    expect(backend.spendSnapshot(ORIGIN).spendTruncatedUntil).toBeUndefined();
    expect((await backend.readSpend(ORIGIN)).spendTruncatedUntil).toBeUndefined();
  });

  it('rechecks marker bounds when formatting an observation captured before a clock rollback', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const source = new budgetModule.IndexedInfoBudgetStorage(factory);
    await source.update(ORIGIN, (state) => { state.spendTruncatedUntil = Date.now() + 60_000; });
    await source.readSpend(ORIGIN);
    await new budgetModule.HyperliquidInfoBudget(source).response(ORIGIN, 429, 'Retry-After: 30');
    const budget = new budgetModule.HyperliquidInfoBudget({ async update(key, change) {
      try { return await source.update(key, change); }
      catch (error) { vi.setSystemTime(Date.now() - 300_001); throw error; }
    } });
    await expect(budget.wait(ORIGIN, '{}', Date.now() + 90, signal())).rejects.toMatchObject({ admission: { info_spend_truncated: false } });
  });

  it.each([false, true])('ranks a rolled-back peer by its newest live handoff independently of marker expiry: marker=%s', async (withMarker) => {
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    await backend.readSpend(ORIGIN);
    const db = (backend as unknown as { diagnostics: { database: IDBDatabase } }).diagnostics.database;
    const at = Date.now();
    const peer = 'https://mixed-peer.example';
    const row = (id: number, timestamp: number) => ({ id: `peer:${id}`, engine: 'peer:1', owner: 'public-only', readClass: 'normal', count: 1, weight: 2, ms: 120, at: timestamp });
    const live = row(1, at - 1000);
    const future = row(2, at);
    const marker = withMarker ? at + 10_000 : undefined;
    const tx = db.transaction('spend', 'readwrite');
    tx.objectStore('spend').put({ touchedAt: at, spendTruncatedUntil: marker, spend: [live, future] }, peer);
    await new Promise<void>((resolve) => { tx.oncomplete = () => resolve(); });
    vi.setSystemTime(at - 500);
    const budget = new budgetModule.HyperliquidInfoBudget(backend);
    const sweep = async () => {
      const grant = await budget.wait(ORIGIN, '{}', Date.now() + 20_000, signal());
      await budget.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
      await backend.readSpend(ORIGIN);
      const read = db.transaction('spend').objectStore('spend').get(peer);
      return new Promise<{ spend: object[]; touchedAt: number; spendTruncatedUntil?: number }>((resolve) => { read.onsuccess = () => resolve(read.result); });
    };
    expect(await sweep()).toMatchObject({ spend: [live], touchedAt: live.at });
    vi.setSystemTime(at + 10_000);
    expect(await sweep()).toMatchObject({ spend: [live], touchedAt: live.at });
    vi.setSystemTime(live.at + 59_999);
    expect(await sweep()).toMatchObject({ spend: [live], touchedAt: live.at });
    vi.setSystemTime(live.at + 60_000);
    expect(await sweep()).toBeUndefined();
  });

  it('refreshes peer spend after rollback in a refusal-only realm with a future refresh timestamp', async () => {
    vi.spyOn(console, 'info').mockImplementation(() => undefined);
    const backend = new budgetModule.IndexedInfoBudgetStorage(factory);
    const reader = new budgetModule.HyperliquidInfoBudget(backend, 'page-candle-source');
    await reader.response(ORIGIN, 200, '');
    await flushDatabase();
    expect(backend.spendSnapshot(ORIGIN).spend).toBeUndefined();
    vi.resetModules();
    const peerModule = await import('./hyperliquidInfoBudget');
    const peerBackend = new peerModule.IndexedInfoBudgetStorage(factory);
    const peer = new peerModule.HyperliquidInfoBudget(peerBackend, 'account-worker');
    vi.setSystemTime(Date.now() - 1000);
    await peerBackend.update(ORIGIN, (state) => { state.pausedUntil = 0; });
    const grant = await peer.wait(ORIGIN, '{"type":"allMids"}', Date.now() + 20_000, signal());
    await peer.admitDispatch(ORIGIN, grant, Date.now() + 20_000, signal(), () => 0);
    await peerBackend.readSpend(ORIGIN);
    await peer.response(ORIGIN, 429, 'Retry-After: 30');
    const refused = () => reader.wait(ORIGIN, '{}', Date.now() + 90, signal()).catch((error: unknown) => error);
    await refused();
    await flushDatabase();
    expect(await refused()).toMatchObject({ admission: {
      info_storage: 'shared', info_spend_1_owner: 'account-worker', info_spend_1_count: 1,
    } });
    expect(backend.spendSnapshot(ORIGIN).spend).toHaveLength(1);
  });

});
