import { describe, expect, it, vi } from 'vitest';

import type { Store } from '@tealstreet/safe-cex/src/store/store.interface';
import type { Market, PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';

import { createCoreAdapter } from '../adapter/createCoreAdapter';
import type { CoreAdapter } from '../adapter/AdapterContext';
import type { HostBindings, HostExchange, HostWriteEvent } from '../adapter/HostBindings';
import { ScriptBatchOrderError } from '../adapter/ScriptBatchOrderError';
import { ScriptOwnerChangedError } from '../adapter/ScriptOwnerChangedError';
import { CORE_API_VERSION } from '../version';
import { runScript, type ScriptRecord } from './runScript';

const deferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
};

class UnboundAccountError extends Error {}

const fixture = () => {
  const market = {
    symbol: 'BTCUSDT',
    precision: { amount: 0.1, price: 0.5 },
    limits: { amount: { min: 0, max: 0 } },
    isSpot: false,
  } as Market;
  const store = (size: number) =>
    ({
      markets: [market],
      tickers: [],
      orders: [{ id: 'resting', symbol: 'BTCUSDT', status: 'open', side: 'buy', price: 60_000 }],
      positions: [
        { symbol: 'BTCUSDT', side: 'long', contracts: size, notional: 120_000 },
        { symbol: 'BTCUSDT', side: 'short', contracts: size / 2, notional: 60_000 },
      ] as Position[],
    }) as unknown as Store;
  const aWrite = vi.fn(async (_order: PlaceOrderOpts) => ['a-id']);
  const bWrite = vi.fn(async (_order: PlaceOrderOpts) => ['b-id']);
  const a: HostExchange = { name: 'binance', store: store(2), placeOrder: aWrite };
  const b: HostExchange = { name: 'binance', store: store(20), placeOrder: bWrite };
  let current = a;
  const writes: HostWriteEvent[] = [];
  // Like the web host, an account with no live connection throws rather than returning undefined.
  const bound = (account: string) => {
    if (account !== 'main') throw new UnboundAccountError(`Cancelled: account changed (${account})`);
    return current;
  };
  const host: HostBindings = {
    getExchange: bound,
    getStore: (account) => bound(account).store,
    readActiveAccount: () => 'main',
    readActiveSymbol: () => 'BTCUSDT',
    readStreamingAccounts: () => ['main'],
    readAllAccounts: () => [
      { name: 'main', exchange: 'binance' },
      { name: 'spare', exchange: 'binance' },
    ],
    readOrderbook: () => undefined,
    onWrite: (event) => writes.push(event),
  };
  return { host, a, aWrite, bWrite, writes, replace: () => (current = b) };
};

const order = { symbol: 'BTCUSDT', side: 'buy', type: 'market', amount: 1 } as const;
const record: ScriptRecord = {
  id: 'owner-fence',
  name: 'owner-fence',
  targets: ['core'],
  capabilities: {
    accounts: ['main'],
    writes: ['placeOrder'],
    idempotent: false,
    storage: { enabled: false, quotaBytes: 0 },
  },
};

describe('script account-owner continuity', () => {
  for (const phase of ['account lookup', 'transpile', 'body'] as const) {
    it.each([false, true])(`checks owner after deferred ${phase} (replace=%s)`, async (replace) => {
      const f = fixture();
      const adapter = createCoreAdapter(f.host);
      const entered = deferred<void>();
      const resume = deferred<void>();
      const wait = async () => {
        entered.resolve();
        await resume.promise;
      };
      const pending = runScript(
        phase === 'transpile'
          ? { ...record, code: `await api.exchange.placeOrder(${JSON.stringify(order)});` }
          : {
              ...record,
              fn: async (_args, api) => {
                if (phase === 'body') await wait();
                await api.exchange.placeOrder(order);
              },
            },
        '',
        {
          adapter:
            phase === 'account lookup' ? { ...adapter, getActiveAccount: async () => (await wait(), 'main') } : adapter,
          transpile: async (source) => {
            await wait();
            return source;
          },
          runtime: { mountedTargets: ['core'], coreApiVersion: CORE_API_VERSION },
          invokedFrom: 'cli',
        },
      );
      await entered.promise;
      if (replace) f.replace();
      resume.resolve();
      const result = await pending;
      expect(f.bWrite).not.toHaveBeenCalled();
      expect(f.aWrite).toHaveBeenCalledTimes(replace ? 0 : 1);
      expect(result.ok).toBe(!replace);
      if (replace) expect(result.error).toMatch(/owner changed/);
    });
  }

  it.each([false, true])('checks owner between hedge-close legs (replace=%s)', async (replace) => {
    const f = fixture();
    const entered = deferred<void>();
    const first = deferred<string[]>();
    f.aWrite.mockImplementationOnce(() => {
      entered.resolve();
      return first.promise;
    });
    const adapter = createCoreAdapter(f.host);
    const pending = adapter.closePosition({ symbol: 'BTCUSDT' }, 'main');
    await entered.promise;
    if (replace) f.replace();
    first.resolve(['a-first']);
    if (replace) {
      const error = await pending.catch((thrown: unknown) => thrown);
      expect(error).toBeInstanceOf(ScriptOwnerChangedError);
      expect(error).toMatchObject({ partialOrderIds: ['a-first'], message: expect.stringMatching(/after 1 leg/) });
      expect(f.aWrite).toHaveBeenCalledTimes(1);
      expect(f.bWrite).not.toHaveBeenCalled();
      expect(f.writes).toMatchObject([{ method: 'closePosition', ok: false, orderIds: ['a-first'] }]);
      await adapter.closePosition({ symbol: 'BTCUSDT' }, 'main');
      expect(f.bWrite.mock.calls.map(([sent]) => sent.amount)).toEqual([20, 10]);
    } else {
      expect(await pending).toEqual({ orderIds: ['a-first', 'a-id'] });
      expect(f.aWrite.mock.calls.map(([sent]) => sent.amount)).toEqual([2, 1]);
      expect(f.writes).toMatchObject([{ method: 'closePosition', ok: true, orderIds: ['a-first', 'a-id'] }]);
    }
  });

  it('returns every leg when the owner changes during the last one', async () => {
    const f = fixture();
    const last = deferred<string[]>();
    const entered = deferred<void>();
    f.aWrite.mockResolvedValueOnce(['a-first']).mockImplementationOnce(() => {
      entered.resolve();
      return last.promise;
    });
    const pending = createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT' }, 'main');
    await entered.promise;
    f.replace();
    last.resolve(['a-last']);
    expect(await pending).toEqual({ orderIds: ['a-first', 'a-last'] });
    expect(f.bWrite).not.toHaveBeenCalled();
    expect(f.writes).toMatchObject([{ method: 'closePosition', ok: true, orderIds: ['a-first', 'a-last'] }]);
  });

  it('refuses a write to a disconnected account as not connected', async () => {
    const f = fixture();
    const result = await runScript(
      {
        ...record,
        capabilities: { ...record.capabilities, accounts: ['main', 'ghost'] },
        fn: async (_args, api) => {
          await api.exchange.placeOrder({ ...order, account: 'ghost' });
        },
      },
      '',
      {
        adapter: createCoreAdapter({ ...f.host, getExchange: (account) => (account === 'main' ? f.a : undefined) }),
        transpile: async (source) => source,
        runtime: { mountedTargets: ['core'], coreApiVersion: CORE_API_VERSION },
        invokedFrom: 'cli',
      },
    );
    expect(result).toMatchObject({ ok: false, error: "exchange not connected for account 'ghost'" });
  });
});

const ordinaryWrites = {
  placeOrder: (a: CoreAdapter) => a.placeOrder(order, 'main'),
  placeOrders: (a: CoreAdapter) => a.placeOrders([order], 'main'),
  cancelOrder: (a: CoreAdapter) => a.cancelOrder('resting', { account: 'main' }),
  cancelOrders: (a: CoreAdapter) => a.cancelOrders({}, 'main'),
  updateOrder: (a: CoreAdapter) => a.updateOrder('resting', { update: { price: 60_000 } }, 'main'),
  setLeverage: (a: CoreAdapter) => a.setLeverage('BTCUSDT', 3, 'main'),
  setPositionMode: (a: CoreAdapter) => a.setPositionMode('hedged', 'main'),
  setMarginType: (a: CoreAdapter) => a.setMarginType('BTCUSDT', 'cross', 'main'),
  runCommand: (a: CoreAdapter) => a.runCommand('buy 1', { account: 'main', depth: 1 }),
};

describe('accounts without a live connection at run start', () => {
  const run = (host: HostBindings, fn: ScriptRecord['fn']) =>
    runScript(
      {
        ...record,
        capabilities: { ...record.capabilities, accounts: ['main', 'spare'], writes: ['placeOrder', 'placeOrders'] },
        fn,
      },
      '',
      {
        adapter: createCoreAdapter(host),
        transpile: async (source) => source,
        runtime: { mountedTargets: ['core'], coreApiVersion: CORE_API_VERSION },
        invokedFrom: 'cli',
      },
    );

  it.each(['main', ''])(
    'a disconnected account does not block a write to a connected one (active=%j)',
    async (active) => {
      const f = fixture();
      const result = await run({ ...f.host, readActiveAccount: () => active }, async (_args, api) => {
        const placed = await api.exchange.placeOrder({ ...order, account: 'main' });
        api.io.return(placed.orderIds[0]);
      });
      expect(result).toMatchObject({ ok: true, returnValue: 'a-id' });
      expect(f.aWrite).toHaveBeenCalledTimes(1);
    },
  );

  it('a write to the disconnected account gets the host refusal and nothing else is affected', async () => {
    const f = fixture();
    const seen: unknown[] = [];
    const result = await run(f.host, async (_args, api) => {
      seen.push(await api.exchange.placeOrder({ ...order, account: 'spare' }).catch((error: Error) => error));
      seen.push(await api.exchange.placeOrder({ ...order, account: 'main' }));
    });
    expect(seen[0]).toBeInstanceOf(UnboundAccountError);
    expect(seen[1]).toEqual({ orderIds: ['a-id'] });
    expect(result.ok).toBe(true);
  });

  it('an empty batch on a disconnected active account stays a no-op', async () => {
    const f = fixture();
    let placed: unknown;
    const result = await run({ ...f.host, readActiveAccount: () => 'spare' }, async (_args, api) => {
      placed = await api.exchange.placeOrders([]);
    });
    expect(result.ok).toBe(true);
    expect(placed).toEqual({ orderIds: [] });
  });
});

describe('ordinary write publication ownership', () => {
  for (const [method, invoke] of Object.entries(ordinaryWrites)) {
    for (const failed of [false, true]) {
      it.each([false, true])(`${method} completion (failed=${failed}, replace=%s)`, async (replace) => {
        const f = fixture();
        const reply = deferred<unknown>();
        const native = vi.fn(() => reply.promise);
        Object.assign(f.a, {
          placeOrder: native,
          placeOrders: native,
          cancelOrders: native,
          updateOrder: native,
          setLeverage: native,
          changePositionMode: native,
          changeMarginType: native,
        });
        const adapter = createCoreAdapter({ ...f.host, runCommand: native as never });
        const pending = Promise.resolve(invoke(adapter)).then(
          (value) => ({ value, error: undefined }),
          (error: Error) => ({ value: undefined, error }),
        );
        expect(native).toHaveBeenCalledTimes(1);
        if (replace) f.replace();
        if (failed) reply.reject(new Error('original venue failure'));
        else reply.resolve(method === 'runCommand' ? { ok: true, output: [], capturedIds: [] } : ['a-completed']);
        const result = await pending;
        expect(native).toHaveBeenCalledTimes(1);
        expect(f.bWrite).not.toHaveBeenCalled();
        // The venue outcome survives a replacement; only the record is marked.
        expect(result.error?.message).toBe(failed ? 'original venue failure' : undefined);
        if (!failed && ['placeOrder', 'placeOrders', 'cancelOrders', 'runCommand'].includes(method)) {
          expect(result.value).toBeDefined();
        }
        expect(f.writes).toHaveLength(method === 'runCommand' ? 0 : 1);
        if (method !== 'runCommand') expect(f.writes[0]).toMatchObject({ method, ok: !failed });
      });
    }
  }
});

describe('accepted writes across an owner change', () => {
  it('placeOrder returns and records the ids accepted before the change', async () => {
    const f = fixture();
    const reply = deferred<string[]>();
    f.aWrite.mockImplementationOnce(() => reply.promise);
    const pending = createCoreAdapter(f.host).placeOrder(order, 'main');
    f.replace();
    reply.resolve(['a-accepted']);
    expect(await pending).toEqual({ orderIds: ['a-accepted'] });
    expect(f.bWrite).not.toHaveBeenCalled();
    expect(f.writes).toMatchObject([{ method: 'placeOrder', ok: true, orderIds: ['a-accepted'] }]);
  });

  it('placeOrders keeps its typed partial failure', async () => {
    const f = fixture();
    const reply = deferred<string[]>();
    Object.assign(f.a, { placeOrders: vi.fn(() => reply.promise) });
    const pending = createCoreAdapter(f.host)
      .placeOrders([order, order], 'main')
      .catch((thrown: unknown) => thrown);
    f.replace();
    reply.reject(
      Object.assign(new Error('second order rejected'), {
        partialOrderIds: ['a-partial'],
        partialOrderCount: 1,
        totalOrderCount: 2,
      }),
    );
    const error = await pending;
    expect(error).toBeInstanceOf(ScriptBatchOrderError);
    expect(error).toMatchObject({ partialOrderIds: ['a-partial'], partialOrderCount: 1, totalOrderCount: 2 });
    expect(f.writes).toMatchObject([{ method: 'placeOrders', ok: false, partialOrderIds: ['a-partial'] }]);
  });

  const DURING_RUN =
    "account 'main' owner changed during the run; writes already sent were kept and recorded, " +
    'and a later placeOrder was refused before sending. Check the account before running again';

  const acceptThenReplace = (second: (api: Parameters<NonNullable<ScriptRecord['fn']>>[1]) => Promise<unknown>) => {
    const f = fixture();
    const reply = deferred<string[]>();
    const entered = deferred<void>();
    f.aWrite.mockImplementationOnce(() => {
      entered.resolve();
      return reply.promise;
    });
    const seen: unknown[] = [];
    const pending = runScript(
      {
        ...record,
        capabilities: { ...record.capabilities, accounts: ['main', 'spare'] },
        fn: async (_args, api) => {
          seen.push(await api.exchange.placeOrder(order));
          seen.push(await second(api));
        },
      },
      '',
      {
        adapter: createCoreAdapter(f.host),
        transpile: async (source) => source,
        runtime: { mountedTargets: ['core'], coreApiVersion: CORE_API_VERSION },
        invokedFrom: 'cli',
      },
    );
    return (async () => {
      await entered.promise;
      f.replace();
      reply.resolve(['a-accepted']);
      const result = await pending;
      expect(f.aWrite).toHaveBeenCalledTimes(1);
      expect(f.bWrite).not.toHaveBeenCalled();
      expect(f.writes).toMatchObject([{ method: 'placeOrder', orderIds: ['a-accepted'] }]);
      return { result, seen };
    })();
  };

  it('a caught refusal after an accepted write says the write was kept', async () => {
    const { result, seen } = await acceptThenReplace((api) =>
      api.exchange.placeOrder(order).catch((error: Error) => error.message),
    );
    expect(seen).toEqual([{ orderIds: ['a-accepted'] }, DURING_RUN]);
    expect(result).toMatchObject({ ok: false, error: expect.stringMatching(/owner changed during the run/) });
  });

  it('an uncaught refusal after an accepted write fails the run with the kept-and-refused message', async () => {
    const { result, seen } = await acceptThenReplace((api) => api.exchange.placeOrder(order));
    expect(seen).toEqual([{ orderIds: ['a-accepted'] }]);
    expect(result).toEqual({ ok: false, output: [], error: DURING_RUN });
  });

  it('a host refusal for an unbound account after an accepted write keeps its own error', async () => {
    const { result } = await acceptThenReplace((api) => api.exchange.placeOrder({ ...order, account: 'spare' }));
    expect(result).toEqual({ ok: false, output: [], error: 'Cancelled: account changed (spare)' });
  });
});

// Mirrors the web host: a retired binding makes every host read throw.
class RetiredBindingError extends Error {}
const retiringFixture = () => {
  const f = fixture();
  let retired = false;
  const host: HostBindings = {
    ...f.host,
    getExchange: (account) => {
      if (retired) throw new RetiredBindingError('Cancelled: account changed');
      return f.host.getExchange(account);
    },
    getStore: (account) => {
      if (retired) throw new RetiredBindingError('Cancelled: account changed');
      return f.host.getStore(account);
    },
  };
  return { ...f, adapter: createCoreAdapter(host), retire: () => (retired = true) };
};

describe('a host that throws once its binding is retired', () => {
  for (const completion of ['success', 'rejection'] as const) {
    it(`placeOrder keeps its deferred ${completion} and receipt`, async () => {
      const f = retiringFixture();
      const reply = deferred<string[]>();
      const failure = new Error('Synthetic placement refusal');
      f.aWrite.mockImplementationOnce(() => reply.promise);
      const pending = f.adapter.placeOrder(order, 'main').then(
        (value) => ({ value }),
        (error: unknown) => ({ error }),
      );
      f.retire();
      if (completion === 'success') reply.resolve(['a-completed']);
      else reply.reject(failure);
      expect(await pending).toEqual(
        completion === 'success' ? { value: { orderIds: ['a-completed'] } } : { error: failure },
      );
      expect(f.writes).toMatchObject([{ method: 'placeOrder', ok: completion === 'success' }]);
    });
  }

  it('placeOrders keeps its ids and its typed partial failure', async () => {
    const f = retiringFixture();
    const replies = [deferred<string[]>(), deferred<string[]>()];
    const native = vi.fn().mockReturnValueOnce(replies[0]!.promise).mockReturnValueOnce(replies[1]!.promise);
    Object.assign(f.a, { placeOrders: native });
    const accepted = f.adapter.placeOrders([order], 'main');
    const partial = f.adapter.placeOrders([order, order], 'main').catch((thrown: unknown) => thrown);
    f.retire();
    replies[0]!.resolve(['a-batch']);
    replies[1]!.reject(Object.assign(new Error('second order rejected'), { partialOrderIds: ['a-partial'] }));
    expect(await accepted).toEqual({ orderIds: ['a-batch'] });
    expect(await partial).toBeInstanceOf(ScriptBatchOrderError);
    expect(await partial).toMatchObject({ partialOrderIds: ['a-partial'], message: 'second order rejected' });
    expect(f.writes).toMatchObject([
      { method: 'placeOrders', ok: true, orderIds: ['a-batch'] },
      { method: 'placeOrders', ok: false, partialOrderIds: ['a-partial'] },
    ]);
  });

  it.each([[['a-first']], [[]]])('closePosition stops before the next leg with receipt ids %j', async (firstIds) => {
    const f = retiringFixture();
    const first = deferred<string[]>();
    const entered = deferred<void>();
    f.aWrite.mockImplementationOnce(() => {
      entered.resolve();
      return first.promise;
    });
    const pending = f.adapter.closePosition({ symbol: 'BTCUSDT' }, 'main').catch((thrown: unknown) => thrown);
    await entered.promise;
    f.retire();
    first.resolve(firstIds);
    expect(await pending).toBeInstanceOf(RetiredBindingError);
    expect(f.aWrite).toHaveBeenCalledTimes(1);
    expect(f.bWrite).not.toHaveBeenCalled();
    expect(f.writes).toMatchObject([{ method: 'closePosition', ok: false, orderIds: firstIds }]);
  });
});

describe('script result publication ownership', () => {
  for (const phase of ['placement reply', 'after completed placement'] as const) {
    it.each([false, true])(`${phase} (replace=%s)`, async (replace) => {
      const f = fixture();
      const entered = deferred<void>();
      const resume = deferred<void>();
      const print = vi.fn();
      f.host.print = print;
      f.aWrite.mockImplementationOnce(async () => {
        if (phase === 'placement reply') {
          entered.resolve();
          await resume.promise;
        }
        return ['a-completed'];
      });
      const pending = runScript(
        {
          ...record,
          fn: async (_args, api) => {
            const result = await api.exchange.placeOrder(order);
            if (phase === 'after completed placement') {
              entered.resolve();
              await resume.promise;
            }
            api.io.print(result.orderIds[0]);
            api.io.return(result.orderIds[0]);
          },
        },
        '',
        {
          adapter: createCoreAdapter(f.host),
          transpile: async (source) => source,
          runtime: { mountedTargets: ['core'], coreApiVersion: CORE_API_VERSION },
          invokedFrom: 'cli',
        },
      );
      await entered.promise;
      if (replace) f.replace();
      resume.resolve();
      const result = await pending;
      expect(f.aWrite).toHaveBeenCalledTimes(1);
      expect(f.bWrite).not.toHaveBeenCalled();
      if (replace) {
        expect(f.writes).toMatchObject([{ method: 'placeOrder', ok: true, orderIds: ['a-completed'] }]);
        expect(print).not.toHaveBeenCalled();
        expect(result).toMatchObject({
          ok: false,
          output: [],
          error: expect.stringMatching(/owner changed during the run; writes already sent were kept/),
        });
        expect(result.returnValue).toBeUndefined();
      } else {
        expect(print).toHaveBeenCalledWith('a-completed', 'print');
        expect(result).toMatchObject({ ok: true, returnValue: 'a-completed' });
        expect(f.writes).toMatchObject([{ method: 'placeOrder', ok: true, orderIds: ['a-completed'] }]);
      }
    });
  }
});
