import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';
import type { ExchangeName } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { createCancelTelemetry, setTelemetrySink } from '../../telemetry';
import { OrderSide, OrderType } from '../../types';
import { diagnosticConsole } from '../../utils/diagnosticRedaction';
import { consumerFrame } from '../cutover/consumerFrame';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { engineCapabilities } from '../fixtures/engineCapabilities';

const order = { symbol: 'BTCUSDT', type: OrderType.Limit, side: OrderSide.Buy, amount: 1, price: 2 };

type Fake = {
  commands: Array<{ op: string; [field: string]: unknown }>;
  applied: Array<{ snapshot: boolean; bytes: number }>;
  started: number;
  constructed: number;
  refuseNext?: boolean;
  commandError?: string;
  cancelError?: string;
  callerReports?: boolean;
  /** The next placement leaves an uncertain write, held as its engine names it. */
  holdOrders?: { symbols: string; liftAfterMs: number };
  offsets: Array<number | undefined>;
  /** Commands already sent at each export of the account's bracket links. */
  exports: number[];
  exportError?: string;
};

let lastModule: WasmEngineModule | undefined;

const fakeEngine = ({ supported = true, frameFed = true, venue = 'bybit' as ExchangeName } = {}): Fake => {
  const fake: Fake = { commands: [], applied: [], started: 0, constructed: 0, offsets: [], exports: [] };
  const idle = () => '[]';
  const frame = () =>
    new Uint8Array(
      consumerFrame({
        markets: [],
        tickers: [],
        loaded: { markets: true, tickers: true, balance: true, orders: true, positions: true },
      }),
    );
  const engine = {
    syncHostTime: () => true,
    capabilities: () => engineCapabilities(venue),
    construction: () => JSON.stringify({ frameFed, canSign: true, publicDataOnly: false }),
    start: () => {
      fake.started += 1;
      return '[]';
    },
    wsOpen: idle,
    wsMessage: idle,
    wsClose: idle,
    wsRouteExhausted: idle,
    httpStart: idle,
    httpChunk: idle,
    httpEnd: idle,
    httpFailed: idle,
    httpCommandOwner: () => undefined,
    timer: idle,
    command: (json: string) => {
      const command = JSON.parse(json) as { op: string; command?: number };
      fake.commands.push(command);
      const result = ['placeOrders', 'amendOrder', 'amendOrderWithSymbol'].includes(command.op) ? ['placed-1'] : null;
      if (command.command === undefined) return '[]';
      if (command.op === 'placeOrders' && fake.commandError)
        return JSON.stringify([{ op: 'done', command: command.command, error: fake.commandError }]);
      if (command.op === 'cancelOrders' && fake.cancelError)
        return JSON.stringify([{ op: 'done', command: command.command, error: fake.cancelError }]);
      const done = { op: 'done', command: command.command, result: JSON.stringify(result) };
      // A confirmed settings write holds it over the source, as a frame-fed venue does.
      const held = {
        op: 'event',
        level: 'info',
        code: 'settings.held',
        message: 'held',
        fields: { symbol: 'BTCUSDT' },
      };
      if (command.op === 'placeOrders' && fake.holdOrders) {
        const orders = { op: 'event', level: 'info', code: 'orders.held', message: 'held', fields: fake.holdOrders };
        return JSON.stringify([orders, done]);
      }
      return JSON.stringify(command.op === 'setPositionMode' ? [held, done] : [done]);
    },
    applyFrame: (bytes: Uint8Array, snapshot: boolean) => {
      if (fake.refuseNext) {
        fake.refuseNext = false;
        throw new Error('frame refused');
      }
      fake.applied.push({ snapshot, bytes: bytes.byteLength });
      return '[]';
    },
    setSourceClockOffset: (offset: number | undefined) => {
      fake.offsets.push(offset);
    },
    snapshotFrame: frame,
    takeFrame: frame,
    exportRestartState: () => {
      if (fake.exportError) throw new Error(fake.exportError);
      fake.exports.push(fake.commands.length);
      return new Uint8Array([fake.commands.length]);
    },
    restoreRestartState: () => 0,
    restartLinkCount: () => 2,
    restartLinksDropped: () => 1,
  };
  const construct = function () {
    fake.constructed += 1;
    return engine;
  };
  // A static on the class, as the wasm exports it.
  const WasmEngine = Object.assign(construct, { frameFedSupported: () => supported });
  lastModule = { WasmEngine: WasmEngine as unknown as WasmEngineModule['WasmEngine'] };
  setWasmEngineLoader(async () => lastModule!);
  return fake;
};

const mirrorWith = (
  fake: Fake,
  failure?: Record<string, unknown>,
  pause?: (event: { requestId: string; method: string }, exchange: RustEngineExchange) => boolean,
  venue: ExchangeName = 'bybit',
) => {
  void fake;
  const exchange = new RustEngineExchange(
    venue,
    {
      key: 'k',
      secret: 's',
      workerMirror: true,
      publicDataOnly: false,
      callerReportsPlacementFailures: fake.callerReports,
    },
    new FrameStore(),
  );
  const calls: string[] = [];
  const orderAsks: unknown[][] = [];
  exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
    calls.push(event.method);
    if (pause?.(event, exchange)) return;
    if (event.method === 'refreshAccountOrders') orderAsks.push(event.args);
    if (failure) {
      exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: false, result: failure });
      return;
    }
    const result =
      event.method === 'stopAccountAlgos'
        ? { stoppedChasers: ['c-1'], stoppedTwaps: [] }
        : event.method.startsWith('fetch')
          ? []
          : null;
    exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: true, result });
  });
  return { exchange, calls, orderAsks };
};

const flush = async () => {
  for (let i = 0; i < 10; i++) await Promise.resolve();
};
const manualMethods = [
  'placeOrder',
  'placeOrders',
  'placeOrderWithClientOrderId',
  'updateOrder',
  'cancelOrders',
  'cancelSymbolOrders',
  'cancelAllOrders',
  'nuke',
  'nukePositions',
  'nukeOrders',
  'setLeverage',
  'setAllLeverage',
  'changeMarginType',
  'changePositionMode',
  'changeStpMode',
  'changeAccountTier',
  'scheduleCancel',
  'filledPartsDue',
  'coverFilledPart',
] as const;

describe('manual page writes never fall back to the hosted RPC', () => {
  let exchange: RustEngineExchange | undefined;
  afterEach(() => {
    exchange?.dispose();
    exchange = undefined;
    vi.useRealTimers();
    vi.restoreAllMocks();
    setTelemetrySink({});
  });

  it('reports a failed BingX cancel with what its bracket links were restored from (TEAL-501)', async () => {
    vi.useFakeTimers();
    vi.stubGlobal('localStorage', { length: 0, getItem: () => null, setItem: () => {}, removeItem: () => {} });
    const captureException = vi.fn();
    setTelemetrySink({ captureException });
    const fake = fakeEngine({ venue: 'bingx' });
    fake.cancelError = 'leg may still be open';
    fake.commandError = 'placement refused';
    ({ exchange } = mirrorWith(fake, undefined, undefined, 'bingx'));
    await flush();
    await expect(exchange.frameFedReady).resolves.toBe(true);
    // Past the bounded wait for a source orders frame, which this fixture never sends.
    await vi.advanceTimersByTimeAsync(80_000);
    fake.exports.length = 0;
    const sent = fake.commands.length;
    const cancelled = await exchange.cancelOrders([]).catch((error: unknown) => error);
    const bracketLinks = { outcome: 'none', restored: 0, held: 2, droppedOpen: 1, engineAgeSeconds: 80 };
    expect(cancelled).toMatchObject({ message: 'leg may still be open', bracketLinks });
    // Shared with other tabs before the command, once it is under way, and when it ends.
    expect(fake.exports).toEqual([sent, sent + 1, sent + 1]);
    expect(captureException).toHaveBeenCalledTimes(1);
    expect(captureException.mock.calls[0][1].extra).toMatchObject({ bracketLinks });
    expect(captureException.mock.calls[0][1].tags).toMatchObject({ bracket_links_restore: 'none' });
    // Only an order cancel carries it.
    const placed = await exchange.placeOrders([order]).catch((error: unknown) => error);
    expect(placed).toMatchObject({ message: 'placement refused' });
    expect(placed).not.toHaveProperty('bracketLinks');
    vi.unstubAllGlobals();
  });

  it('logs bracket links it cannot save once per HTTP handoff, not on every save (TEAL-501)', async () => {
    vi.useFakeTimers();
    vi.stubGlobal('localStorage', { length: 0, getItem: () => null, setItem: () => {}, removeItem: () => {} });
    const warn = vi.spyOn(diagnosticConsole, 'warn').mockImplementation(() => {});
    const notSaved = () => warn.mock.calls.filter(([message]) => String(message).includes('links not saved')).length;
    const fake = fakeEngine({ venue: 'bingx' });
    ({ exchange } = mirrorWith(fake, undefined, undefined, 'bingx'));
    await flush();
    await vi.advanceTimersByTimeAsync(80_000);
    for (const handoff of [1, 2]) {
      fake.exportError = 'HTTP group handoff cannot be interrupted';
      await exchange.cancelOrders([]).catch(() => {});
      await exchange.cancelOrders([]).catch(() => {});
      expect(notSaved()).toBe(handoff);
      fake.exportError = undefined;
      await exchange.cancelOrders([]).catch(() => {});
      expect(notSaved()).toBe(handoff);
    }
    vi.unstubAllGlobals();
  });

  it.each(['direct', 'worker-helper'])('retains cancel correlation across page readiness through %s', async (entry) => {
    vi.useFakeTimers();
    const fake = fakeEngine();
    fake.cancelError = 'cancel refused';
    const module = lastModule!;
    let release = () => {};
    const startup = new Promise<WasmEngineModule>((resolve) => {
      release = () => resolve(module);
    });
    setWasmEngineLoader(() => startup);
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    const telemetry = createCancelTelemetry();
    const captureException = vi.fn();
    setTelemetrySink({ captureException });
    const pending = (
      entry === 'direct'
        ? exchange.cancelOrders([], telemetry)
        : exchange.callMethodInWorker('cancelOrders', [], telemetry)
    ).catch((error: unknown) => error);
    await flush();
    expect(captureException).not.toHaveBeenCalled();
    release();
    await flush();
    await expect(exchange.frameFedReady).resolves.toBe(true);
    // This fixture has no source orders frame, so cancel keeps its existing bounded wait.
    await vi.advanceTimersByTimeAsync(10_000);
    await expect(pending).resolves.toMatchObject({ message: 'cancel refused' });
    const command = fake.commands.find(({ op }) => op === 'cancelOrders');
    expect(command).toBeDefined();
    expect(captureException.mock.calls[0][1].engine).toEqual({
      instanceId: exchange.engineInstanceId,
      commandId: command!.command,
      requestId: telemetry.requestId,
    });
    expect(mirror.calls).toEqual([]);
  });

  it.each(['direct', 'worker-helper'])('waits for page readiness for leverage through %s', async (entry) => {
    const fake = fakeEngine();
    const module = lastModule;
    if (!module) throw new Error('Missing synthetic module');
    let release = () => {};
    const startup = new Promise<WasmEngineModule>((resolve) => {
      release = () => resolve(module);
    });
    setWasmEngineLoader(() => startup);
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    let settled = false;
    const pending = (
      entry === 'direct' ? exchange.setLeverage('BTCUSDT', 5) : exchange.callMethodInWorker('setLeverage', 'BTCUSDT', 5)
    ).finally(() => {
      settled = true;
    });
    void pending.catch(() => {});
    await flush();
    try {
      expect(mirror.calls).toEqual([]);
      expect(settled).toBe(false);
    } finally {
      release();
    }
    await pending;
    expect(fake.commands.filter(({ op }) => op === 'setLeverage')).toHaveLength(1);
    expect(mirror.calls).toEqual([]);
  });

  // #3509/#3517's LOCAL refusals move to rust.cosigned-non-frame-fed's source matrix.
  // This matrix retains the DELEGATED refusal without granting a source route.
  it.each(manualMethods)('refuses an unsupported DELEGATED page engine before any %s RPC', async (method) => {
    const fake = fakeEngine({ supported: false });
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    exchange.options = { ...exchange.options, signingMode: 'delegated' };
    await expect(exchange.frameFedReady).resolves.toBe(false);
    const errors = vi.fn();
    exchange.on('error', errors);
    await expect(Reflect.apply(exchange.callMethodInWorker, exchange, [method])).rejects.toMatchObject({
      outcome: 'notSent',
    });
    // `filledPartsDue` sends nothing, so since FRW its refusal is left to the caller, who asks again. Every write reports.
    expect(errors).toHaveBeenCalledTimes(method === 'filledPartsDue' ? 0 : 1);
    expect(mirror.calls).toEqual([]);
    expect(fake.commands).toEqual([]);
  });

  it('ready leverage uses the page command while leverage reads use hosted RPC', async () => {
    const fake = fakeEngine();
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await expect(exchange.frameFedReady).resolves.toBe(true);
    await exchange.setLeverage('BTCUSDT', 5);
    await exchange.fetchLeverageForSymbol('BTCUSDT');
    expect(fake.commands.filter(({ op }) => op === 'setLeverage')).toEqual([
      expect.objectContaining({ symbol: 'BTCUSDT', leverage: 5 }),
    ]);
    expect(mirror.calls).toEqual(['fetchLeverageForSymbol']);
  });

  describe('while the account data is too old', () => {
    const market = { symbol: 'BTCUSDT', type: OrderType.Market, side: OrderSide.Buy, amount: 1 };
    const resting = { id: 'o-1', symbol: 'BTCUSDT', type: OrderType.Limit } as never;
    const sent = (fake: Fake) =>
      fake.commands.map(({ op }) => op).filter((op) => /^(place|cancel|amend|setLeverage)/.test(op));
    const mirrored = async (read: () => number | undefined) => {
      const fake = fakeEngine();
      exchange = mirrorWith(fake).exchange;
      await exchange.frameFedReady;
      exchange.setAccountDataSource(read);
      return { fake, exchange };
    };

    it.each<[string, (account: RustEngineExchange) => Promise<unknown>]>([
      ['a market order', (account) => account.placeOrder(market)],
      ['a batch with one market order', (account) => account.placeOrders([order, market])],
      ['a stop', (account) => account.placeOrder({ ...order, type: OrderType.StopLoss, triggerPrice: 2 })],
      ['a limit with a stop attached', (account) => account.placeOrder({ ...order, stopLoss: 1 })],
      ['a limit that closes the position', (account) => account.placeOrder({ ...order, close: true })],
      ['a limit without a price', (account) => account.placeOrder({ ...order, price: undefined })],
      ['an edit', (account) => account.updateOrder({ order: resting, update: { amount: 2 } } as never)],
      ['closing every position', (account) => account.nukePositions()],
      ['a leverage change', (account) => account.setLeverage('BTCUSDT', 5)],
    ])('refuses %s as not sent', async (_, act) => {
      const { fake, exchange: account } = await mirrored(() => undefined);
      await expect(act(account)).rejects.toMatchObject({
        outcome: 'notSent',
        message: expect.stringContaining('may be old'),
      });
      expect(sent(fake)).toEqual([]);
    });

    it('still sends a cancel, and a plain limit whose price and size were given', async () => {
      const { fake, exchange: account } = await mirrored(() => undefined);
      await account.cancelOrders([resting]);
      await account.cancelSymbolOrders('BTCUSDT');
      await account.placeOrder({ ...order, reduceOnly: true, stopLoss: undefined });
      expect(sent(fake)).toEqual(['cancelOrders', 'cancelSymbolOrders', 'placeOrders']);
    });

    it('sends what completes a write already begun, and nothing else', async () => {
      const { fake, exchange: account } = await mirrored(() => undefined);
      const stop = { ...order, type: OrderType.StopLoss, triggerPrice: 2, reduceOnly: true };
      const completing = account.finishWrite(() => account.placeOrder(stop));
      const another = expect(account.placeOrder(market)).rejects.toMatchObject({ outcome: 'notSent' });
      await completing;
      await another;
      expect(sent(fake)).toEqual(['placeOrders']);
    });

    it('sets every leverage once it has begun', async () => {
      let begun = false;
      const { fake, exchange: account } = await mirrored(() => (begun ? undefined : 1));
      const { loaded } = account.store;
      vi.spyOn(account.store, 'loaded', 'get').mockReturnValue({ ...loaded, positionsComplete: true });
      vi.spyOn(account, 'fetchPositions').mockImplementation(async () => {
        begun = true;
        return [{ symbol: 'BTCUSDT' }, { symbol: 'ETHUSDT' }] as never;
      });
      await account.setAllLeverage(5);
      expect(sent(fake)).toEqual(['setLeverage', 'setLeverage']);
    });

    it('sends everything while the data is current', async () => {
      const { fake, exchange: account } = await mirrored(() => 1);
      await account.placeOrder(market);
      expect(sent(fake)).toEqual(['placeOrders']);
    });

    it('refuses a market order that waited across a gap, even on fresh data', async () => {
      let data: number | undefined = 1;
      const { fake, exchange: account } = await mirrored(() => data);
      // Until its first snapshot, a cancel or an edit waits for the page's orders, and any order for its markets.
      const placed = account.placeOrder(market);
      data = 2;
      await expect(placed).rejects.toMatchObject({ outcome: 'notSent' });
      expect(sent(fake)).toEqual([]);
    });
  });

  it('has the engine host ask about the account data before each send, and not of an answer', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    let data = 1;
    exchange.setAccountDataSource(() => data);
    const { host } = exchange as unknown as { host: { command: (...args: unknown[]) => Promise<unknown> } };
    const command = vi.spyOn(host, 'command').mockResolvedValue(['placed-1']);
    const resting = { id: 'o-1', symbol: 'BTCUSDT', type: OrderType.Limit } as never;
    await exchange.placeOrder({ ...order, type: OrderType.Market });
    await exchange.updateOrder({ order: resting, update: { amount: 2 } } as never);
    await exchange.placeOrder(order);
    await exchange.cancelOrders([resting]);
    const [market, edit, limit, cancel] = command.mock.calls
      .filter(([sent]) => /^(place|amend|cancel)/.test((sent as { op: string }).op))
      .map(([, options]) => options as { assertCurrent?(): void; beforeSend?(): void });
    // `assertCurrent` is asked of answers too: old data must never cost one.
    for (const options of [market, edit, limit, cancel]) expect(options.assertCurrent).toBeUndefined();
    expect([limit.beforeSend, cancel.beforeSend]).toEqual([undefined, undefined]);
    market.beforeSend!();
    edit.beforeSend!();
    data = 2;
    expect(() => market.beforeSend!()).toThrow('may be old');
    expect(() => edit.beforeSend!()).toThrow('may be old');
  });

  it('times out locally and never sends after late readiness', async () => {
    vi.useFakeTimers();
    const fake = fakeEngine();
    const module = lastModule;
    if (!module) throw new Error('Missing synthetic module');
    let release = () => {};
    const startup = new Promise<WasmEngineModule>((resolve) => {
      release = () => resolve(module);
    });
    setWasmEngineLoader(() => startup);
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    const result = exchange.setLeverage('BTCUSDT', 5).then(
      () => undefined,
      (error: unknown) => error,
    );
    await vi.advanceTimersByTimeAsync(30_000);
    expect(await result).toMatchObject({ outcome: 'notSent' });
    release();
    await exchange.frameFedReady;
    expect(mirror.calls).toEqual([]);
    expect(fake.commands.filter(({ op }) => op === 'setLeverage')).toEqual([]);
  });

  it.each(['owner-switch', 'owner-round-trip', 'disposed'])('drops the waiting writer on %s', async (transition) => {
    const fake = fakeEngine();
    const module = lastModule;
    if (!module) throw new Error('Missing synthetic module');
    let release = () => {};
    const startup = new Promise<WasmEngineModule>((resolve) => {
      release = () => resolve(module);
    });
    setWasmEngineLoader(() => startup);
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    let generation = 1;
    let ownerId = 'fake-owner-A';
    exchange.setWorkerOwner(() => ({ ownerId, generation }));
    const result = exchange.setLeverage('BTCUSDT', 5).then(
      () => undefined,
      (error: unknown) => error,
    );
    await flush();
    if (transition === 'disposed') exchange.dispose();
    else {
      ownerId = 'fake-owner-B';
      generation++;
      if (transition === 'owner-round-trip') {
        ownerId = 'fake-owner-A';
        generation++;
      }
    }
    release();
    await exchange.frameFedReady;
    expect(await result).toMatchObject({ outcome: 'notSent' });
    expect(mirror.calls).toEqual([]);
    expect(fake.commands.filter(({ op }) => op === 'setLeverage')).toEqual([]);
  });

  describe.each(['ready', 'startup-wait'])('composite admission: %s', (readiness) => {
    it.each(['setAllLeverage', 'cancelAllOrders', 'nukeOrders', 'nukePositions', 'nuke'] as const)(
      'retains the original owner across %s internal reads',
      async (method) => {
        const fake = fakeEngine();
        const module = lastModule;
        if (!module) throw new Error('Missing synthetic module');
        let release = () => {};
        const startup = new Promise<WasmEngineModule>((resolve) => {
          release = () => resolve(module);
        });
        if (readiness === 'startup-wait') setWasmEngineLoader(() => startup);
        let reached = () => {};
        const atRead = new Promise<void>((resolve) => {
          reached = resolve;
        });
        let reply = () => {};
        const paused =
          method === 'setAllLeverage'
            ? 'fetchPositions'
            : method === 'cancelAllOrders'
              ? 'fetchOrders'
              : 'stopAccountAlgos';
        const mirror = mirrorWith(fake, undefined, (event, current) => {
          if (event.method !== paused) return false;
          reply = () =>
            current.emitter.emit('callMethod:done', {
              requestId: event.requestId,
              success: true,
              result:
                paused === 'stopAccountAlgos'
                  ? { stoppedChasers: [], stoppedTwaps: [], placedSymbols: ['BTCUSDT'] }
                  : [{ symbol: 'BTCUSDT', side: 'long' }],
            });
          reached();
          return true;
        });
        exchange = mirror.exchange;
        let generation = 1;
        exchange.setWorkerOwner(() => ({ ownerId: 'fake-owner-A', generation }));
        if (readiness === 'ready') await exchange.frameFedReady;
        const pending = (method === 'setAllLeverage' ? exchange.setAllLeverage(5) : exchange[method]()).then(
          () => undefined,
          (error: unknown) => error,
        );
        release();
        await atRead;
        generation += 2;
        reply();
        expect(await pending).toMatchObject({ outcome: 'notSent' });
        expect(
          fake.commands.filter(({ op }) =>
            ['setLeverage', 'cancelSymbolOrders', 'cancelAccountOrders', 'placeOrders'].includes(op),
          ),
        ).toEqual([]);
      },
    );
  });

  it('keeps the same-owner bulk leverage command payloads and order', async () => {
    const fake = fakeEngine();
    const mirror = mirrorWith(fake, undefined, (event, current) => {
      if (event.method !== 'fetchPositions') return false;
      current.emitter.emit('callMethod:done', {
        requestId: event.requestId,
        success: true,
        result: [
          { symbol: 'BTCUSDT', side: 'long' },
          { symbol: 'ETHUSDT', side: 'short' },
        ],
      });
      return true;
    });
    exchange = mirror.exchange;
    exchange.setWorkerOwner(() => ({ ownerId: 'fake-owner-A', generation: 1 }));
    await exchange.frameFedReady;
    // The worker's mirrored source frames prove its positions census complete.
    applyReferenceFixture(exchange.store, {
      orders: [],
      positions: [],
      balance: { free: 0, used: 0, total: 0, upnl: 0 },
      loaded: { orders: true, balance: true, positions: true, positionsComplete: true },
    });
    await exchange.setAllLeverage(5);
    expect(
      fake.commands.filter(({ op }) => op === 'setLeverage').map(({ command: _command, ...payload }) => payload),
    ).toEqual([
      { op: 'setLeverage', symbol: 'BTCUSDT', leverage: 5, side: 'long', timeoutMs: 120000 },
      { op: 'setLeverage', symbol: 'ETHUSDT', leverage: 5, side: 'short', timeoutMs: 120000 },
    ]);
  });

  it('reports a direct unsupported scheduleCancel exactly once', async () => {
    const fake = fakeEngine({ supported: false });
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await exchange.frameFedReady;
    const errors = vi.fn();
    exchange.on('error', errors);
    await expect(exchange.scheduleCancel()).rejects.toMatchObject({ outcome: 'notSent' });
    expect(errors).toHaveBeenCalledOnce();
    expect(mirror.calls).toEqual([]);
  });

  it('reports an unsupported capability-adopted account tier exactly once', async () => {
    const fake = fakeEngine({ supported: false, venue: 'lighter' });
    exchange = new RustEngineExchange(
      'lighter',
      { key: 'fake-key', secret: 'fake-secret', workerMirror: true },
      new FrameStore(),
    );
    exchange.on('callMethod', (event: { requestId: string; method: string }) => {
      exchange?.emitter.emit('callMethod:done', {
        requestId: event.requestId,
        success: true,
        result: JSON.parse(engineCapabilities('lighter')),
      });
    });
    await exchange.frameFedReady;
    await exchange.loadCapabilities();
    const errors = vi.fn();
    exchange.on('error', errors);
    await expect(exchange.changeAccountTier?.('premium')).rejects.toMatchObject({ outcome: 'notSent' });
    expect(errors).toHaveBeenCalledOnce();
    expect(fake.commands).toEqual([]);
  });

  it.each([
    [true, 0],
    [false, 1],
  ] as const)('keeps ready-page placement failure reporting with its caller=%s', async (owned, reports) => {
    const fake = fakeEngine();
    fake.commandError = 'Synthetic venue refused the placement';
    fake.callerReports = owned;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    const errors = vi.fn();
    exchange.on('error', errors);
    await expect(exchange.placeOrders([order])).rejects.toThrow(fake.commandError);
    expect(errors).toHaveBeenCalledTimes(reports);
  });
});
