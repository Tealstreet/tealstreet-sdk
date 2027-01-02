// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
import type { WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';
import type { ExchangeName, ExchangeOptions, Order } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderStatus, OrderType } from '../../types';
import { consumerFrame } from '../cutover/consumerFrame';
import { engineCapabilities } from '../fixtures/engineCapabilities';

const placed: Order = {
  id: 'existing',
  symbol: 'BTCUSDT',
  type: OrderType.Limit,
  side: OrderSide.Buy,
  price: 100,
  amount: 2,
  filled: 0,
  remaining: 2,
  reduceOnly: false,
  status: OrderStatus.Open,
  lastUpdate: 1,
};

const fakeModule = (venue: ExchangeName, supported: boolean | undefined, constructionFrameFed = true) => {
  const commands: string[] = [];
  const constructed = vi.fn();
  const idle = () => '[]';
  const frame = () =>
    new Uint8Array(
      consumerFrame({
        markets: [],
        tickers: [],
        loaded: { markets: true, tickers: true, balance: true, orders: true, positions: true },
      }),
    );
  const engine: WasmEngineLike = {
    syncHostTime: () => true,
    capabilities: () => engineCapabilities(venue),
    construction: () => JSON.stringify({ frameFed: constructionFrameFed, canSign: true, publicDataOnly: false }),
    start: idle,
    wsOpen: idle,
    wsMessage: idle,
    wsClose: idle,
    wsRouteExhausted: idle,
    httpStart: idle,
    httpChunk: idle,
    httpEnd: idle,
    httpFailed: idle,
    timer: idle,
    httpCommandOwner: () => undefined,
    applyFrame: idle,
    snapshotFrame: frame,
    takeFrame: frame,
    command: (json) => {
      const command: { op: string; command?: number } = JSON.parse(json);
      commands.push(command.op);
      return command.command === undefined
        ? '[]'
        : JSON.stringify([
            {
              op: 'done',
              command: command.command,
              result: JSON.stringify(
                ['placeOrders', 'amendOrder', 'amendOrderWithSymbol'].includes(command.op) ? ['native'] : null,
              ),
            },
          ]);
    },
  };
  const construct = function () {
    constructed();
    return engine;
  };
  const module: WasmEngineModule = {
    WasmEngine: Object.assign(
      construct,
      supported === undefined ? {} : { frameFedSupported: () => supported },
    ) as unknown as WasmEngineModule['WasmEngine'],
  };
  return { module, commands, constructed };
};

describe('Worker-mirror manual writes without a frame-fed implementation', () => {
  const exchanges: RustEngineExchange[] = [];
  afterEach(() => {
    exchanges.forEach((exchange) => exchange.dispose());
    exchanges.length = 0;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const mirror = (venue: ExchangeName, options: Partial<ExchangeOptions> = {}, sourceId = 'hosted') => {
    const exchange = new RustEngineExchange(
      venue,
      {
        key: 'synthetic-key',
        secret: '11'.repeat(32),
        workerMirror: true,
        signingMode: 'cosigned',
        publicDataOnly: false,
        ...options,
      },
      new FrameStore(),
    );
    exchanges.push(exchange);
    exchange.setWorkerOwner(() => ({ ownerId: 'synthetic-owner', generation: 1 }));
    const calls: Array<{ method: string; args: unknown[] }> = [];
    const bridge = (event: { requestId: string; method: string; args: unknown[] }) => {
      calls.push({ method: event.method, args: event.args });
      const result =
        event.method === 'updateOrder'
          ? { orderIds: [sourceId], clientOrderId: 'replacement' }
          : event.method.startsWith('place')
            ? [sourceId]
            : null;
      exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: true, result });
    };
    exchange.on('callMethod', bridge);
    return { exchange, calls, bridge };
  };

  const sources: Array<{ venue: ExchangeName; signingMode: ExchangeOptions['signingMode']; sourceId: string }> = [
    { venue: 'grvt', signingMode: 'cosigned', sourceId: 'hosted' },
    { venue: 'mexc', signingMode: 'cosigned', sourceId: 'hosted' },
    { venue: 'kraken', signingMode: 'local', sourceId: 'worker' },
    { venue: 'kraken', signingMode: undefined, sourceId: 'worker' },
    { venue: 'bitunix', signingMode: 'local', sourceId: 'worker' },
    { venue: 'bitunix', signingMode: undefined, sourceId: 'worker' },
    { venue: 'asterdex', signingMode: 'local', sourceId: 'worker' },
    { venue: 'asterdex', signingMode: undefined, sourceId: 'worker' },
  ];
  for (const { venue, signingMode, sourceId } of sources) {
    for (const method of [
      'placeOrder',
      'updateOrder',
      'cancelOrders',
      'stopLoss',
      'takeProfit',
      'callMethodInWorker',
    ] as const) {
      it(`${venue} ${signingMode ?? 'legacy-local'} sends ${method} once through its existing ${sourceId} method`, async () => {
        const fake = fakeModule(venue, false);
        setWasmEngineLoader(async () => fake.module);
        const { exchange, calls } = mirror(venue, { signingMode }, sourceId);
        const protective = {
          ...placed,
          reduceOnly: true,
          type: method === 'stopLoss' ? OrderType.StopLoss : OrderType.TakeProfit,
        };
        const args =
          method === 'updateOrder'
            ? { order: placed, update: { price: 101 } }
            : { order: protective, update: { price: 101 } };
        if (method === 'placeOrder') await expect(exchange.placeOrder(placed)).resolves.toEqual([sourceId]);
        else if (method === 'cancelOrders') await exchange.cancelOrders([placed]);
        else if (method === 'callMethodInWorker')
          await expect(exchange.callMethodInWorker('placeOrder', placed)).resolves.toEqual([sourceId]);
        else {
          const ids = await exchange.updateOrder(args);
          expect(Array.from(ids)).toEqual([sourceId]);
          expect(ids).toHaveProperty('clientOrderId', 'replacement');
        }
        const wireMethod = ['stopLoss', 'takeProfit'].includes(method)
          ? 'updateOrder'
          : method === 'callMethodInWorker'
            ? 'placeOrder'
            : method;
        const wireArgs = method === 'cancelOrders' ? [[placed]] : wireMethod === 'updateOrder' ? [args] : [placed];
        expect(calls).toEqual([{ method: wireMethod, args: wireArgs }]);
        expect(fake.constructed).not.toHaveBeenCalled();
        expect(fake.commands).toEqual([]);
      });
    }
  }

  it.each(['local', 'cosigned', undefined] as const)(
    'keeps Bybit %s manual writes on the page, never on the source RPC',
    async (signingMode) => {
      const fake = fakeModule('bybit', true);
      setWasmEngineLoader(async () => fake.module);
      const { exchange, calls } = mirror('bybit', { signingMode });
      await expect(exchange.frameFedReady).resolves.toBe(true);
      await expect(exchange.placeOrder(placed)).resolves.toEqual(['native']);
      await exchange.updateOrder({ order: placed, update: { price: 101 } });
      await exchange.cancelOrders([placed]);
      await exchange.callMethodInWorker('placeOrder', placed);
      expect(fake.commands).toEqual(['placeOrders', 'amendOrder', 'cancelOrders', 'placeOrders']);
      expect(calls).toEqual([]);
    },
  );

  // SDK #3517's LOCAL refusal rows move to the positive worker-source matrix above.
  // DELEGATED retains the refusal; a mirror alone must never grant that write route.
  it.each(['kraken', 'bitunix', 'asterdex', 'mexc'] as const)(
    'keeps %s DELEGATED off the source writer',
    async (venue) => {
      const fake = fakeModule(venue, false);
      setWasmEngineLoader(async () => fake.module);
      const { exchange, calls } = mirror(venue, { signingMode: 'delegated' });
      await expect(exchange.placeOrder(placed)).rejects.toMatchObject({ outcome: 'notSent' });
      await expect(exchange.updateOrder({ order: placed, update: { price: 101 } })).rejects.toMatchObject({
        outcome: 'notSent',
      });
      await expect(exchange.cancelOrders([placed])).rejects.toMatchObject({ outcome: 'notSent' });
      expect(calls).toEqual([]);
      expect(fake.constructed).not.toHaveBeenCalled();
    },
  );

  it('reads the current mode when a kept mirror switches LOCAL/COSIGNED/DELEGATED', async () => {
    const fake = fakeModule('mexc', false);
    setWasmEngineLoader(async () => fake.module);
    const { exchange, calls } = mirror('mexc', { signingMode: 'local' }, 'source');
    await expect(exchange.placeOrder(placed)).resolves.toEqual(['source']);
    exchange.options = { ...exchange.options, signingMode: 'cosigned' };
    await expect(exchange.placeOrder(placed)).resolves.toEqual(['source']);
    exchange.options = { ...exchange.options, signingMode: 'delegated' };
    await expect(exchange.placeOrder(placed)).rejects.toMatchObject({ outcome: 'notSent' });
    exchange.options = { ...exchange.options, signingMode: undefined };
    await expect(exchange.placeOrder(placed)).resolves.toEqual(['source']);
    expect(calls).toEqual(Array.from({ length: 3 }, () => ({ method: 'placeOrder', args: [placed] })));
    expect(fake.constructed).not.toHaveBeenCalled();
  });

  for (const signingMode of ['local', 'cosigned', undefined] as const) {
    it.each(['missing capability', 'failed supported construction', 'failed module load'])(
      `never uses source RPC in ${signingMode ?? 'legacy-local'} after %s`,
      async (failure) => {
        const fake = fakeModule('bybit', failure === 'missing capability' ? undefined : true, false);
        setWasmEngineLoader(async () => {
          if (failure === 'failed module load') throw new Error('synthetic module failure');
          return fake.module;
        });
        const { exchange, calls } = mirror('bybit', { signingMode });
        const reason =
          failure === 'failed supported construction'
            ? "the account couldn’t get ready to make changes."
            : "this page could not load or verify the venue's frame-fed manual-write support.";
        await expect(exchange.placeOrder(placed)).rejects.toMatchObject({
          message: `bybit placeOrder was not sent: ${reason}`,
          kind: 'unsupported',
          outcome: 'notSent',
        });
        await expect(exchange.updateOrder({ order: placed, update: { price: 101 } })).rejects.toMatchObject({
          message: `bybit updateOrder was not sent: ${reason}`,
          kind: 'unsupported',
          outcome: 'notSent',
        });
        await expect(exchange.cancelOrders([placed])).rejects.toMatchObject({
          message: `bybit cancelOrders was not sent: ${reason}`,
          kind: 'unsupported',
          outcome: 'notSent',
        });
        expect(calls).toEqual([]);
        expect(fake.commands).toEqual([]);
      },
    );

    it.each([
      ['a failed module load', 'PAGE_ENGINE_LOAD_FAILED', 'synthetic module failure'],
      ['a failed setup', 'PAGE_ENGINE_SETUP_FAILED', 'synthetic setup failure'],
      ['an engine built for another use', 'PAGE_ENGINE_SETUP_FAILED', 'it could not be set up'],
    ])(`names why no page engine runs in ${signingMode ?? 'legacy-local'}: %s`, async (failure, causeCode, reason) => {
      const fake = fakeModule('bybit', true, failure !== 'an engine built for another use');
      if (failure === 'a failed setup')
        fake.constructed.mockImplementation(() => {
          throw new Error('synthetic setup failure');
        });
      setWasmEngineLoader(async () => {
        if (failure === 'a failed module load') throw new Error('synthetic module failure');
        return fake.module;
      });
      const { exchange } = mirror('bybit', { signingMode });
      expect(exchange.pageEngineFailure).toBeUndefined();
      await expect(exchange.frameFedReady).resolves.toBe(false);
      expect(exchange.pageEngineFailure).toEqual({ causeCode, reason });
      await expect(exchange.placeOrder(placed)).rejects.toMatchObject({
        kind: 'unsupported',
        outcome: 'notSent',
        causeCode,
      });
    });

    it(`lets a new account object trade after a failed setup in ${signingMode ?? 'legacy-local'}`, async () => {
      const fake = fakeModule('bybit', true);
      fake.constructed.mockImplementationOnce(() => {
        throw new Error('synthetic setup failure');
      });
      setWasmEngineLoader(async () => fake.module);
      const first = mirror('bybit', { signingMode }).exchange;
      await expect(first.frameFedReady).resolves.toBe(false);
      first.dispose();
      const { exchange } = mirror('bybit', { signingMode });
      await expect(exchange.frameFedReady).resolves.toBe(true);
      expect(exchange.pageEngineFailure).toBeUndefined();
    });
  }

  it('leaves a failed question about filled parts to its caller, and still reports a refused stop (FRW)', async () => {
    setWasmEngineLoader(async () => {
      throw new Error('synthetic module failure');
    });
    const { exchange, calls } = mirror('bybit', { signingMode: 'local' });
    const errors: unknown[] = [];
    exchange.on('error', (error: unknown) => errors.push(error));
    await expect(exchange.filledPartsDue()).rejects.toMatchObject({ kind: 'unsupported', outcome: 'notSent' });
    expect(errors).toEqual([]);
    await expect(exchange.coverFilledPart('1')).rejects.toMatchObject({ kind: 'unsupported', outcome: 'notSent' });
    expect(errors).toHaveLength(1);
    expect(calls).toEqual([]);
  });

  it.each(['local', 'cosigned', undefined] as const)(
    'explains unsupported frame-fed %s operations without suggesting a mode change',
    async (signingMode) => {
      const fake = fakeModule('hyperliquid', false);
      setWasmEngineLoader(async () => fake.module);
      const { exchange, calls } = mirror('hyperliquid', { signingMode });
      await expect(exchange.scheduleCancel()).rejects.toMatchObject({
        message:
          'hyperliquid scheduleCancel was not sent: this exchange doesn’t support making this change from the current connection.',
        kind: 'unsupported',
        outcome: 'notSent',
      });
      expect(calls).toEqual([]);
      expect(fake.constructed).not.toHaveBeenCalled();
      expect(fake.commands).toEqual([]);
    },
  );

  it('explains DELEGATED server-only execution without suggesting local signing', async () => {
    const fake = fakeModule('mexc', false);
    const loader = vi.fn(async () => fake.module);
    setWasmEngineLoader(loader);
    const { exchange, calls } = mirror('mexc', { signingMode: 'delegated' });
    await expect(exchange.placeOrder(placed)).rejects.toMatchObject({
      message:
        'mexc placeOrder was not sent: this account makes changes through its server connection.',
      kind: 'unsupported',
      outcome: 'notSent',
    });
    expect(loader).not.toHaveBeenCalled();
    expect(fake.constructed).not.toHaveBeenCalled();
    expect(calls).toEqual([]);
    expect(fake.commands).toEqual([]);
  });

  it('retains the initiating owner while the capability module loads', async () => {
    const fake = fakeModule('mexc', false);
    let release: (module: WasmEngineModule) => void = () => {
      throw new Error('uninitialized');
    };
    setWasmEngineLoader(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    const { exchange, calls } = mirror('mexc');
    let generation = 1;
    exchange.setWorkerOwner(() => ({ ownerId: 'synthetic-owner', generation }));
    const pending = exchange.placeOrder(placed);
    const refused = expect(pending).rejects.toMatchObject({ outcome: 'notSent', code: 'WORKER_STOPPED' });
    generation = 2;
    release(fake.module);
    await refused;
    expect(calls).toEqual([]);
  });

  it.each(['owner', 'bridge', 'dispose'] as const)(
    'does not dispatch a queued hosted write after %s retirement',
    async (retirement) => {
      const fake = fakeModule('grvt', false);
      let release: (module: WasmEngineModule) => void = () => {
        throw new Error('uninitialized');
      };
      setWasmEngineLoader(
        () =>
          new Promise((resolve) => {
            release = resolve;
          }),
      );
      const { exchange, calls, bridge } = mirror('grvt');
      const pending = exchange.callMethodInWorker('placeOrder', placed);
      const refused = expect(pending).rejects.toMatchObject({ outcome: 'notSent', code: 'WORKER_STOPPED' });
      if (retirement === 'owner') exchange.setWorkerOwner(() => undefined);
      else if (retirement === 'bridge') {
        exchange.off('callMethod', bridge);
        exchange.on('callMethod', bridge);
      } else exchange.dispose();
      release(fake.module);
      await refused;
      expect(calls).toEqual([]);
    },
  );

  it('does not dispatch after the startup deadline, even when support resolves later', async () => {
    vi.useFakeTimers();
    const fake = fakeModule('mexc', false);
    let release: (module: WasmEngineModule) => void = () => {
      throw new Error('uninitialized');
    };
    setWasmEngineLoader(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    const { exchange, calls } = mirror('mexc', { extra: { rustCommandTimeoutMs: 20 } });
    const pending = exchange.placeOrder(placed);
    const refused = expect(pending).rejects.toMatchObject({ outcome: 'notSent', kind: 'timeout' });
    await vi.advanceTimersByTimeAsync(30);
    await refused;
    release(fake.module);
    await vi.advanceTimersByTimeAsync(50);
    expect(calls).toEqual([]);
  });

  it.each(sources)(
    'preserves Unknown for $venue/$signingMode without another source or page send',
    async ({ venue, signingMode, sourceId }) => {
      const fake = fakeModule(venue, false);
      setWasmEngineLoader(async () => fake.module);
      const { exchange, calls, bridge } = mirror(venue, { signingMode }, sourceId);
      exchange.off('callMethod', bridge);
      exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
        calls.push({ method: event.method, args: event.args });
        exchange.emitter.emit('callMethod:done', {
          requestId: event.requestId,
          success: false,
          result: { message: 'synthetic uncertain response', outcome: 'unknown', kind: 'network' },
        });
      });
      await expect(exchange.placeOrder(placed)).rejects.toMatchObject({ outcome: 'unknown' });
      expect(calls).toEqual([{ method: 'placeOrder', args: [placed] }]);
      expect(fake.constructed).not.toHaveBeenCalled();
    },
  );

  it('keeps the existing single retry for an interrupted public candle read', async () => {
    const fake = fakeModule('bitrue', false);
    setWasmEngineLoader(async () => fake.module);
    const { exchange, calls, bridge } = mirror('bitrue');
    exchange.off('callMethod', bridge);
    exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
      calls.push({ method: event.method, args: event.args });
      exchange.emitter.emit('callMethod:done', {
        requestId: event.requestId,
        success: calls.length > 1,
        result: calls.length > 1 ? [] : { message: 'synthetic retired public read', code: 'WORKER_STOPPED' },
      });
    });
    await expect(exchange.fetchOHLCV({ symbol: 'BTCUSDT', interval: '1m' })).resolves.toEqual([]);
    expect(calls.map(({ method }) => method)).toEqual(['fetchOHLCV', 'fetchOHLCV']);
  });

  it('leaves a placement its source blocked until orders are re-read to the caller', async () => {
    const fake = fakeModule('mexc', false);
    setWasmEngineLoader(async () => fake.module);
    const { exchange, bridge } = mirror('mexc', {});
    const errors: unknown[] = [];
    exchange.on('error', (error: unknown) => errors.push(error));
    exchange.off('callMethod', bridge);
    exchange.on('callMethod', (event: { requestId: string }) => {
      exchange.emitter.emit('callMethod:done', {
        requestId: event.requestId,
        success: false,
        result: { message: 'blocked', outcome: 'notSent', causeCode: 'ORDER_FENCED' },
      });
    });
    await expect(exchange.placeOrder(placed)).rejects.toMatchObject({ causeCode: 'ORDER_FENCED' });
    expect(errors).toEqual([]);
  });

  it.each([false, true])(
    'preserves caller-owned hosted placement error reporting (callerReports=%s)',
    async (callerReportsPlacementFailures) => {
      const fake = fakeModule('mexc', false);
      setWasmEngineLoader(async () => fake.module);
      const { exchange, calls, bridge } = mirror('mexc', { callerReportsPlacementFailures });
      const errors: unknown[] = [];
      exchange.on('error', (error: unknown) => errors.push(error));
      exchange.off('callMethod', bridge);
      exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
        calls.push({ method: event.method, args: event.args });
        exchange.emitter.emit('callMethod:done', {
          requestId: event.requestId,
          success: false,
          result: { message: 'synthetic uncertain placement', outcome: 'unknown' },
        });
      });
      await expect(exchange.placeOrder(placed)).rejects.toMatchObject({ outcome: 'unknown' });
      expect(errors).toHaveLength(callerReportsPlacementFailures ? 0 : 1);
      expect(calls).toEqual([{ method: 'placeOrder', args: [placed] }]);
    },
  );
});
