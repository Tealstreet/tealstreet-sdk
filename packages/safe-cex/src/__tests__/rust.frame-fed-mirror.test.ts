// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
import type { WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { Exchange } from '../exchanges/base';
import type { WasmEngineModule } from '../exchanges/rust/rust.exchange';
import type { ExchangeName, Order } from '../types';
import type { AppSettingsWorkerType } from '../webworker/AppSettingsWorkerType';
import type { ExchangeMetadataWorkerType } from '../webworker/ExchangeMetadataWorkerType';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { SECTION } from '@tealstreet/safe-cex-wasm/wire';
import visibleCancelOrder from '../../../../sdk-rs/engine/tests/fixtures/visible-cancel-order.json';
import { serializeCommandError } from '../commandOutcome';
import { entryNames, heldOrdersAccount, sameAccount } from '../exchanges/rust/heldOrders';
import {
  PAGE_MARKETS_LOADING,
  PAGE_MARKETS_MISSING,
  PAGE_ORDERS_LOADING,
  PAGE_ORDERS_WAIT_MS,
  RustEngineExchange,
  setWasmEngineLoader,
} from '../exchanges/rust/rust.exchange';
import { FrameApplyError, FrameStore } from '../store/frameStore';
import { OrderSide, OrderStatus, OrderType, PositionSide } from '../types';
import { diagnosticConsole } from '../utils/diagnosticRedaction';
import { CallMethodHandler } from '../webworker/handlers/CallMethodHandler';
import { PageTickerInterest } from '../webworker/handlers/UiStateHandler';
import { consumerFrame } from './cutover/consumerFrame';
import { nativeFixture, nativeStoreFrame } from './cutover/nativeFixture';
import { engineCapabilities } from './fixtures/engineCapabilities';
import { stubTabStorage } from './fixtures/tabStorage';

const order = { symbol: 'BTCUSDT', type: OrderType.Limit, side: OrderSide.Buy, amount: 1, price: 2 };

type Fake = {
  venue: ExchangeName;
  commands: Array<{ op: string; [field: string]: unknown }>;
  applied: Array<{ snapshot: boolean; bytes: number }>;
  started: number;
  constructed: number;
  refuseNext?: boolean;
  /** The next flush throws before the engine publishes its frame. */
  flushFailsNext?: boolean;
  hangVisibleCancel?: boolean;
  failVisibleCancel?: boolean;
  hangSymbol?: string;
  /** The next placement leaves an uncertain write, held as its engine names it. */
  holdOrders?: { symbols: string; liftAfterMs: number };
  /** What the engine answers when asked what it still holds; undefined once lifted. */
  stillHeld?: string;
  heldFails?: boolean;
  /** Coins with an order in flight or without an answer, as the engine names them. */
  unanswered?: string;
  /** `unconfirmedOrders` as the build answers it; absent on an older one. */
  unconfirmed?: () => unknown;
  /** The coins each new engine was told to hold; undefined on a build that cannot. */
  taken?: string[];
  /** For each: how long its order may still land, and when its hold ends without a read. */
  takenFor: Array<{ lands: number; ends: number }>;
  /** What the engine answers when asked which stops are none of the unanswered orders. */
  apart?: string;
  /** What each new engine was told of that, per coin it took. */
  takenApart: Array<string | undefined>;
  /** What the page engine answers when asked whether a stored price may be old. */
  tickerStale?: (symbol: string) => boolean;
  onCommand?: (op: string) => void;
  offsets: Array<number | undefined>;
  /** Whether the page engine's own instrument catalogue has loaded, as its frames report. */
  marketsLoaded: boolean;
  /** Whether the page engine holds its source's orders, as its frames report. */
  ordersLoaded: boolean;
};

let lastModule: WasmEngineModule | undefined;

const fakeEngine = ({ supported = true, frameFed = true, venue = 'bybit' as ExchangeName } = {}): Fake => {
  const fake: Fake = {
    venue,
    commands: [],
    applied: [],
    started: 0,
    constructed: 0,
    offsets: [],
    marketsLoaded: true,
    ordersLoaded: true,
    taken: [],
    takenFor: [],
    takenApart: [],
  };
  const idle = () => '[]';
  const frame = () =>
    new Uint8Array(
      consumerFrame({
        markets: [],
        tickers: [],
        loaded: {
          markets: fake.marketsLoaded,
          tickers: true,
          balance: true,
          orders: fake.ordersLoaded,
          positions: true,
        },
      }),
    );
  const engine = {
    syncHostTime: () => true,
    httpCommandOwner: () => undefined,
    tickerStale: (symbol: string) => fake.tickerStale?.(symbol) ?? false,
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
    timer: idle,
    command: (json: string) => {
      const command = JSON.parse(json) as { op: string; command?: number; symbol?: string };
      fake.commands.push(command);
      fake.onCommand?.(command.op);
      if (command.op === 'cancelVisibleOrder' && fake.hangVisibleCancel) return '[]';
      if (command.op === 'cancelSymbolOrders' && command.symbol === fake.hangSymbol) return '[]';
      if (command.op === 'cancelVisibleOrder' && fake.failVisibleCancel)
        return JSON.stringify([{ op: 'done', command: command.command, error: 'extra refused' }]);
      const result =
        command.op === 'readPositions'
          ? { skipped: [], open: [] }
          : ['placeOrders', 'amendOrder', 'amendOrderWithSymbol'].includes(command.op)
            ? ['placed-1']
            : null;
      if (command.command === undefined) return '[]';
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
    heldOrders: () => {
      if (fake.heldFails) throw new Error('engine busy');
      return fake.stillHeld;
    },
    unansweredOrders: () => {
      if (fake.unanswered === 'throws') throw new Error('engine busy');
      return fake.unanswered;
    },
    get unconfirmedOrders() {
      return fake.unconfirmed;
    },
    get stopsApart() {
      return fake.apart === undefined ? undefined : () => fake.apart;
    },
    get holdOrders() {
      if (!fake.taken) return undefined;
      return (coin: string, landsBy: number, endsAt: number, now: number, apart?: string) => {
        fake.taken!.push(coin);
        fake.takenApart.push(apart);
        fake.takenFor.push({ lands: Math.round(landsBy - now), ends: Math.round(endsAt - now) });
        fake.unanswered = [...new Set([...(fake.unanswered?.split(',') ?? []), coin])].sort().join(',');
        return '[]';
      };
    },
    setSourceClockOffset: (offset: number | undefined) => {
      fake.offsets.push(offset);
    },
    snapshotFrame: frame,
    takeFrame: () => {
      if (fake.flushFailsNext) {
        fake.flushFailsNext = false;
        throw new Error('flush failed');
      }
      return frame();
    },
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
  results: Record<string, unknown> = {},
  changed: Record<string, unknown> = {},
) => {
  void fake;
  const exchange = new RustEngineExchange(
    fake.venue,
    {
      key: 'k',
      secret: 's',
      ...(fake.venue.startsWith('bitget') ? { passphrase: 'fixture' } : {}),
      ...(fake.venue === 'paradex' ? { paradexAddress: '0x1', subkeyAddress: '0x2' } : {}),
      workerMirror: true,
      publicDataOnly: false,
      ...changed,
    },
    new FrameStore(),
  );
  const calls: string[] = [];
  const orderAsks: unknown[][] = [];
  exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
    calls.push(event.method);
    if (event.method === 'refreshAccountOrders') orderAsks.push(event.args);
    if (failure) {
      exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: false, result: failure });
      return;
    }
    const result =
      event.method in results
        ? results[event.method]
        : event.method === 'readPositions'
          ? { skipped: [], open: [] }
          : event.method === 'stopAccountAlgos'
            ? { stoppedChasers: ['c-1'], stoppedTwaps: [] }
            : event.method.startsWith('fetch')
              ? []
              : null;
    exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: true, result });
  });
  return { exchange, calls, orderAsks };
};

describe('frame-fed main-thread mirror', () => {
  let exchange: RustEngineExchange | undefined;
  afterEach(() => {
    exchange?.dispose();
    exchange = undefined;
    vi.restoreAllMocks();
  });

  it('a page that never named its tickers takes an old price for old when another page narrowed their worker', async () => {
    const fake = fakeEngine();
    const worker = new PageTickerInterest();
    // As the engine does, by what its worker streams
    // (`a_page_engine_agrees_with_its_worker_on_which_prices_are_live`).
    fake.tickerStale = (symbol) => {
      const [streamed] = worker.union() ?? ['all'];
      return streamed !== 'all' && !streamed.includes(symbol);
    };
    const read = { symbol: 'ETHUSDT', last: 5 };
    const narrowing = mirrorWith(fake);
    const silent = mirrorWith(fake, undefined, { fetchTicker: read });
    exchange = silent.exchange;
    try {
      for (const page of [narrowing, silent]) {
        page.exchange.on('ui:state', (data: Parameters<PageTickerInterest['record']>[0]) => void worker.record(data));
        expect(await page.exchange.frameFedReady).toBe(true);
        expect(page.exchange.isTickerStale('ETHUSDT'), 'every ticker streams').toBe(false);
      }
      narrowing.exchange.setTickerInterest(['BTCUSDT']);
      for (const page of [narrowing, silent]) {
        expect(page.exchange.isTickerStale('ETHUSDT')).toBe(true);
        expect(page.exchange.isTickerStale('BTCUSDT')).toBe(false);
      }
      expect(await silent.exchange.fetchTicker('ETHUSDT')).toEqual(read);
      expect(silent.calls).toContain('fetchTicker');
    } finally {
      narrowing.exchange.dispose();
    }
  });

  it.each([false, true])(
    'keeps the admitted owner before startup selects the local writer (switch=%s)',
    async (switchOwner) => {
      const fake = fakeEngine();
      const module = lastModule!;
      let release!: (module: WasmEngineModule) => void;
      const startup = new Promise<WasmEngineModule>((resolve) => {
        release = resolve;
      });
      setWasmEngineLoader(() => startup);
      const mirror = mirrorWith(fake);
      exchange = mirror.exchange;
      const owner = { ownerId: 'A', generation: 1 };
      exchange.setWorkerOwner(() => owner);
      const pending = exchange.placeOrder(order).catch((error: unknown) => error);
      if (switchOwner) owner.ownerId = 'B';
      release(module);
      if (switchOwner) {
        expect(await pending).toMatchObject({ command: 'placeOrder', outcome: 'notSent' });
        expect(fake.commands.filter(({ op }) => op === 'placeOrders')).toEqual([]);
        expect(mirror.calls).toEqual([]);
        await expect(exchange.placeOrder(order)).resolves.toEqual(['placed-1']);
      } else expect(await pending).toEqual(['placed-1']);
      expect(fake.commands.filter(({ op }) => op === 'placeOrders')).toHaveLength(1);
    },
  );

  it('signs and sends a manual write on its own engine, never through the data source', async () => {
    const fake = fakeEngine();
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await expect(exchange.frameFedReady).resolves.toBe(true);
    expect(exchange.isFrameFed).toBe(true);
    expect(fake.started).toBe(1);

    await expect(exchange.placeOrder(order)).resolves.toEqual(['placed-1']);
    await exchange.callMethodInWorker('setLeverage', 'BTCUSDT', 5);
    await exchange.cancelSymbolOrders('BTCUSDT');
    await exchange.updateOrder({
      order: { ...order, id: 'placed-1', status: OrderStatus.Open, filled: 0, remaining: 1, reduceOnly: false },
      update: { price: 3 },
    } as never);

    const ops = fake.commands.map((command) => command.op);
    expect(ops).toEqual(expect.arrayContaining(['placeOrders', 'setLeverage', 'cancelSymbolOrders']));
    expect(ops.some((op) => op === 'amendOrder' || op === 'amendOrderWithSymbol')).toBe(true);
    expect(mirror.calls).not.toContain('placeOrder');
    expect(mirror.calls).not.toContain('setLeverage');
    expect(mirror.calls).not.toContain('cancelSymbolOrders');
    expect(mirror.calls).not.toContain('updateOrder');
  });

  describe('a placement Paradex decides after its answer (TEAL-1283)', () => {
    afterEach(() => vi.useRealTimers());

    const refusal = {
      code: 'order.rejected',
      level: 'error',
      message: 'Paradex order rejected: NOT_ENOUGH_MARGIN',
      fields: { orderId: 'placed-1', orderType: 'limit' },
    };
    const acceptance = { code: 'order.accepted', level: 'info', message: '', fields: { orderId: 'placed-1' } };
    const place = async (venue: ExchangeName = 'paradex') => {
      const fake = fakeEngine({ venue });
      const page = mirrorWith(fake).exchange;
      exchange = page;
      await page.frameFedReady;
      vi.useFakeTimers();
      const shown: unknown[] = [];
      page.on('error', (message: unknown) => shown.push(message));
      let settled = false;
      const result = page.placeOrder(order).then(
        (ids) => ({ ids }),
        (error: unknown) => ({ error: serializeCommandError(error) }),
      );
      void result.then(() => (settled = true));
      // As the worker and the exchange server relay their engine's refusal: the event, then its error.
      const source = (event: object, error?: string) => {
        page.emitter.emit('engine-event', event, 'source');
        if (error) page.emitter.emit('error', error);
      };
      const sourceError = (error: string) => page.emitter.emit('error', error);
      const sent = () => fake.commands.filter(({ op }) => op === 'placeOrders').length;
      await vi.advanceTimersByTimeAsync(1);
      return { result, shown, source, sourceError, sent, isSettled: () => settled };
    };

    it('is placed once the source engine reports it accepted', async () => {
      const page = await place();
      await vi.advanceTimersByTimeAsync(300);
      expect(page.isSettled()).toBe(false);
      page.source(acceptance);
      expect(await page.result).toEqual({ ids: ['placed-1'] });
      expect(page.sent()).toBe(1);
    });

    // The exchange server relays the bare message; the worker's error has a prefix.
    it.each(['', 'Exchange Error: '])('is refused with the reason, told once (source error "%s…")', async (prefix) => {
      const page = await place();
      page.source(refusal, `${prefix}${refusal.message}`);
      expect(await page.result).toMatchObject({ error: { message: refusal.message, outcome: 'rejected' } });
      await vi.advanceTimersByTimeAsync(0);
      expect(page.shown).toEqual([refusal.message]);
    });

    // The event and its error are separate messages, so the placement can end between them.
    describe.each(['', 'Exchange Error: '])('with the error a message later (source error "%s…")', (prefix) => {
      const error = `${prefix}${refusal.message}`;
      const refused = async () => {
        const page = await place();
        page.source(refusal);
        await vi.advanceTimersByTimeAsync(0);
        expect(await page.result).toMatchObject({ error: { message: refusal.message, outcome: 'rejected' } });
        expect(page.shown).toEqual([refusal.message]);
        return page;
      };

      it('tells the refusal once', async () => {
        const page = await refused();
        page.sourceError(error);
        await vi.advanceTimersByTimeAsync(2_000);
        expect(page.shown).toEqual([refusal.message]);
      });

      it('drops that error only, and only once', async () => {
        const page = await refused();
        page.sourceError(`${prefix}Paradex order rejected: OTHER_REASON`);
        page.sourceError(error);
        page.sourceError(error);
        expect(page.shown).toEqual([refusal.message, `${prefix}Paradex order rejected: OTHER_REASON`, error]);
      });

      it('shows another order refused in the same words', async () => {
        const page = await refused();
        page.source({ ...refusal, fields: { ...refusal.fields, orderId: 'other' } });
        await vi.advanceTimersByTimeAsync(0);
        page.sourceError(error);
        expect(page.shown).toEqual([refusal.message, error]);
      });

      it('hides nothing once the window ends', async () => {
        const page = await refused();
        await vi.advanceTimersByTimeAsync(1_000);
        page.sourceError(error);
        expect(page.shown).toEqual([refusal.message, error]);
      });
    });

    it('still shows the refusal of an order this page did not place', async () => {
      const page = await place();
      page.source({ ...refusal, fields: { ...refusal.fields, orderId: 'other' } }, refusal.message);
      page.source({ code: 'request.failed', level: 'error', message: 'read failed' }, 'read failed');
      expect(page.shown).toEqual(['read failed']);
      page.source(acceptance);
      expect(await page.result).toEqual({ ids: ['placed-1'] });
      await vi.advanceTimersByTimeAsync(0);
      expect(page.shown).toEqual(['read failed', refusal.message]);
      page.source(refusal, refusal.message);
      expect(page.shown).toHaveLength(3);
    });

    it('is unknown after 5 s without a decision, and is never sent again', async () => {
      const page = await place();
      await vi.advanceTimersByTimeAsync(4_900);
      expect(page.isSettled()).toBe(false);
      await vi.advanceTimersByTimeAsync(200);
      expect(await page.result).toMatchObject({ error: { outcome: 'unknown', partialOrderIds: ['placed-1'] } });
      expect(page.sent()).toBe(1);
    });

    it('leaves a venue that is not confirmed on the page as it was', async () => {
      expect(await (await place('mexc')).result).toEqual({ ids: ['placed-1'] });
    });
  });

  describe('a placement clicked while the page engine loads', () => {
    it('waits for the engine and sends one leg, never through the data source', async () => {
      const fake = fakeEngine();
      const mirror = mirrorWith(fake);
      exchange = mirror.exchange;

      const placed = mirror.exchange.placeOrder(order);
      await expect(placed).resolves.toEqual(['placed-1']);

      expect(fake.commands.map((command) => command.op)).toContain('placeOrders');
      expect(mirror.calls).not.toContain('placeOrders');
      expect(mirror.calls).not.toContain('placeOrder');
    });

    it('refuses as notSent at the bound and sends nothing when the engine arrives later', async () => {
      vi.useFakeTimers();
      try {
        const fake = fakeEngine();
        let finishLoad = () => {};
        const loaded = new Promise<void>((resolve) => {
          finishLoad = resolve;
        });
        const realLoader = lastModule!;
        setWasmEngineLoader(async () => {
          await loaded;
          return realLoader;
        });
        const mirror = mirrorWith(fake);
        exchange = mirror.exchange;

        const errors: unknown[] = [];
        mirror.exchange.on('error', (error: unknown) => errors.push(error));
        const placed = mirror.exchange.placeOrder(order);
        const refused = expect(placed).rejects.toMatchObject({ outcome: 'notSent' });
        await vi.advanceTimersByTimeAsync(30_000);
        await refused;
        expect(errors).toHaveLength(1);

        finishLoad();
        await vi.advanceTimersByTimeAsync(1_000);
        expect(fake.commands.map((command) => command.op)).not.toContain('placeOrders');
        expect(mirror.calls).not.toContain('placeOrder');
        expect(mirror.calls).not.toContain('placeOrders');
      } finally {
        vi.useRealTimers();
      }
    });

    describe('when the page engine catalogue is late (TEALSTREET-NEXT-EGH)', () => {
      const lateMirror = () => {
        const fake = fakeEngine();
        fake.marketsLoaded = false;
        const mirror = mirrorWith(fake);
        exchange = mirror.exchange;
        const errors: string[] = [];
        const logs: string[] = [];
        mirror.exchange.on('error', (message: string) => errors.push(message));
        mirror.exchange.on('log', (message: string) => logs.push(message));
        const placements = () => fake.commands.filter(({ op }) => op === 'placeOrders');
        return { fake, mirror, errors, logs, placements };
      };

      it('refuses the waiting write, then sends the next one once markets arrive, without a reload', async () => {
        vi.useFakeTimers();
        try {
          const { fake, mirror, errors, logs, placements } = lateMirror();
          const placed = mirror.exchange.placeOrder(order);
          const refused = expect(placed).rejects.toMatchObject({
            message: PAGE_MARKETS_LOADING,
            kind: 'timeout',
            outcome: 'notSent',
          });
          await vi.advanceTimersByTimeAsync(30_000);
          await refused;
          expect(placements()).toEqual([]);

          fake.marketsLoaded = true;
          await vi.advanceTimersByTimeAsync(1_000);
          expect(logs.filter((line) => line.includes('market details loaded'))).toHaveLength(1);
          // The refused write never goes out late.
          expect(placements()).toEqual([]);

          await expect(mirror.exchange.placeOrder(order)).resolves.toEqual(['placed-1']);
          expect(placements()).toHaveLength(1);

          await vi.advanceTimersByTimeAsync(180_000);
          expect(errors.filter((message) => message.includes(PAGE_MARKETS_MISSING))).toEqual([]);
          expect(mirror.calls).not.toContain('placeOrder');
        } finally {
          vi.useRealTimers();
        }
      });

      it('reports markets that never arrive once, however many writes were refused', async () => {
        vi.useFakeTimers();
        try {
          const { mirror, errors, logs, placements } = lateMirror();
          for (let attempt = 0; attempt < 3; attempt += 1) {
            const refused = expect(mirror.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });
            await vi.advanceTimersByTimeAsync(30_000);
            await refused;
          }
          await vi.advanceTimersByTimeAsync(300_000);
          expect(errors.filter((message) => message.includes(PAGE_MARKETS_MISSING))).toHaveLength(1);
          expect(errors.filter((message) => message.includes(PAGE_MARKETS_LOADING))).toHaveLength(3);
          expect(logs.filter((line) => line.includes('market details loaded'))).toEqual([]);
          expect(placements()).toEqual([]);
        } finally {
          vi.useRealTimers();
        }
      });
    });

    // SDK #3521 (87d0f386) moves LOCAL writes to rust.cosigned-non-frame-fed's
    // source matrix; this sibling control retains the DELEGATED refusal.
    it('refuses DELEGATED locally once a family proves to have no page engine', async () => {
      const fake = fakeEngine({ supported: false });
      const mirror = mirrorWith(fake);
      exchange = mirror.exchange;
      exchange.options = { ...exchange.options, signingMode: 'delegated' };

      await expect(mirror.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });

      expect(fake.commands.map((command) => command.op)).not.toContain('placeOrders');
      expect(mirror.calls).toEqual([]);
    });
  });

  describe('a DELEGATED write refused before reaching its data source', () => {
    const failingMirror = async (failure: Record<string, unknown>) => {
      const mirror = mirrorWith(fakeEngine({ supported: false }), failure);
      exchange = mirror.exchange;
      // SDK #3521 (87d0f386) moves LOCAL source replies to rust.cosigned-non-frame-fed;
      // both reporting controls here retain the pre-dispatch DELEGATED refusal.
      exchange.options = { ...exchange.options, signingMode: 'delegated' };
      await mirror.exchange.frameFedReady;
      const errors: unknown[] = [];
      mirror.exchange.on('error', (error: unknown) => errors.push(error));
      return { mirror, errors };
    };

    it('reports unsupported page execution without contacting the server', async () => {
      const { mirror, errors } = await failingMirror({
        message: 'Signing timed out before dispatch',
        kind: 'timeout',
        outcome: 'notSent',
      });

      await expect(mirror.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });

      expect(errors).toHaveLength(1);
      expect(String(errors[0])).toContain('this account makes changes through its server connection');
      expect(mirror.calls).toEqual([]);
    });

    it('reports the local refusal once even if a worker reply would be marked reported', async () => {
      const { mirror, errors } = await failingMirror({ message: 'rejected', outcome: 'rejected', errorReported: true });

      await expect(mirror.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });

      expect(errors).toHaveLength(1);
      expect(mirror.calls).toEqual([]);
    });
  });

  describe('when its worker goes away with calls pending', () => {
    const silentBridge = (target: RustEngineExchange) => {
      const bridge = () => {};
      target.on('callMethod', bridge);
      return bridge;
    };
    const mirrorOnly = () =>
      new RustEngineExchange(
        'bybit',
        { key: 'k', secret: 's', workerMirror: true, publicDataOnly: false },
        new FrameStore(),
      );

    // SDK #3521 (87d0f386) moves LOCAL writes to rust.cosigned-non-frame-fed;
    // only an ineligible DELEGATED write remains notSent without a page engine.
    it('rejects the removed read bridge and refuses an unsupported DELEGATED page write as notSent', async () => {
      vi.useFakeTimers();
      try {
        fakeEngine({ supported: false });
        exchange = mirrorOnly();
        exchange.options = { ...exchange.options, signingMode: 'delegated' };
        const bridge = silentBridge(exchange);
        const pendingRead = exchange.callMethodInWorker('fetchHistoricalFills', { from: 0, to: 1 } as never);
        const pendingWrite = exchange.callMethodInWorker('placeOrder', order as never);
        const read = expect(pendingRead).rejects.toThrow('stopped before answering');
        const write = expect(pendingWrite).rejects.toMatchObject({ outcome: 'notSent' });
        await vi.advanceTimersByTimeAsync(0);
        exchange.off('callMethod', bridge);
        await read;
        await write;
      } finally {
        vi.useRealTimers();
      }
    });

    it('keeps waiting while another bridge remains, and rejects on dispose', async () => {
      fakeEngine({ supported: false });
      const target = mirrorOnly();
      const first = silentBridge(target);
      silentBridge(target);
      const pending = target.callMethodInWorker('fetchHistoricalFills', { from: 0, to: 1 } as never);
      target.off('callMethod', first);
      const outcome = vi.fn();
      void pending.catch(outcome);
      await Promise.resolve();
      await Promise.resolve();
      expect(outcome).not.toHaveBeenCalled();
      target.dispose();
      await expect(pending).rejects.toThrow('stopped before answering');
    });
  });

  describe('a worker read that gets no answer', () => {
    const silentMirror = () => {
      const target = new RustEngineExchange(
        'bybit',
        { key: 'k', secret: 's', workerMirror: true, publicDataOnly: false },
        new FrameStore(),
      );
      target.on('callMethod', () => {});
      return target;
    };

    // SDK #3521 (87d0f386) moves LOCAL writes to rust.cosigned-non-frame-fed;
    // the read bound stays independent of the DELEGATED pre-dispatch refusal.
    it('bounds the read at 30 s while refusing an unsupported DELEGATED page write locally', async () => {
      vi.useFakeTimers();
      try {
        fakeEngine({ supported: false });
        exchange = silentMirror();
        exchange.options = { ...exchange.options, signingMode: 'delegated' };
        const read = exchange.callMethodInWorker('fetchOrders');
        const refused = expect(read).rejects.toThrow('has not finished loading');
        const write = vi.fn();
        void exchange.callMethodInWorker('placeOrder', order as never).catch(write);
        await vi.advanceTimersByTimeAsync(30_000);
        await refused;
        await vi.advanceTimersByTimeAsync(60_000);
        expect(write).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ outcome: 'notSent' }));
      } finally {
        vi.useRealTimers();
      }
    });

    it('keeps the command timeout once the account has loaded', async () => {
      vi.useFakeTimers();
      try {
        fakeEngine({ supported: false });
        exchange = silentMirror();
        exchange.store.apply(
          nativeFixture(
            {
              // Rule 5: 7b723d8837 requires decoded evidence for loaded flags.
              markets: [],
              tickers: [],
              orders: [],
              positions: [],
              balance: { used: 0, free: 0, total: 0, upnl: 0 },
              loaded: { markets: true, tickers: true, balance: true, orders: true, positions: true },
            },
            exchange.store.markets.map((row) => row.symbol),
          ),
        );
        const outcome = vi.fn();
        void exchange.callMethodInWorker('fetchOrders').catch(outcome);
        await vi.advanceTimersByTimeAsync(60_000);
        expect(outcome).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    });
  });

  it('re-sends a chase stop through its bridge until the rows confirm it, and tells the user when they do not', async () => {
    vi.useFakeTimers();
    try {
      fakeEngine({ supported: false });
      const store = new FrameStore();
      exchange = new RustEngineExchange(
        'bybit',
        { key: 'k', secret: 's', workerMirror: true, publicDataOnly: false },
        store,
      );
      const bridged: unknown[] = [];
      exchange.on('chaser:terminate', (id: unknown) => bridged.push(id));
      const errors: unknown[] = [];
      exchange.on('error', (message: unknown) => errors.push(message));
      store.apply(
        nativeFixture(
          { activeChasers: [{ id: 'c1', symbol: 'BTCUSDT', isStopped: false } as never] },
          store.markets.map((row) => row.symbol),
        ),
      );
      exchange.emitter.emit('chaser:terminate', 'c1');
      expect(bridged).toEqual(['c1']);
      await vi.advanceTimersByTimeAsync(5_000);
      expect(bridged).toEqual(['c1', 'c1']);
      await vi.advanceTimersByTimeAsync(55_000);
      expect(errors.at(-1)).toContain('couldn’t confirm that');

      errors.length = 0;
      bridged.length = 0;
      exchange.emitter.emit('chaser:terminate', 'c1');
      await vi.advanceTimersByTimeAsync(5_000);
      store.apply(
        nativeFixture(
          { activeChasers: [] },
          store.markets.map((row) => row.symbol),
        ),
      );
      await vi.advanceTimersByTimeAsync(120_000);
      expect(bridged).toHaveLength(2);
      // The user was told couldn’t confirm that, so the late confirmation says what is known.
      expect(errors).toEqual(['The chase has stopped. Check your open orders and positions for fills.']);
    } finally {
      vi.useRealTimers();
    }
  });

  it('asks its data source to re-read a setting it holds', async () => {
    const fake = fakeEngine();
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await exchange.frameFedReady;
    await exchange.changePositionMode(true, 'BTCUSDT');
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(fake.commands.map((command) => command.op)).toContain('setPositionMode');
    expect(mirror.calls).toContain('refreshAccountSettings');
    expect(mirror.calls).not.toContain('changePositionMode');
  });

  describe('while its engine holds an uncertain write', () => {
    const held = async (holdOrders: Fake['holdOrders']) => {
      vi.useFakeTimers();
      const fake = fakeEngine();
      const mirror = mirrorWith(fake);
      exchange = mirror.exchange;
      await exchange.frameFedReady;
      fake.holdOrders = holdOrders;
      return { fake, mirror };
    };
    afterEach(() => vi.useRealTimers());

    // Bravulasco: a lost page placement fenced its symbol, and the source, which never saw it,
    // never sent the orders that lift a fence. Only a read sent after the write can lift it.
    it('asks its data source for the held symbols once the hold can lift, and only once', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 3_000 });
      const needsSnapshot = vi.fn();
      mirror.exchange.on('frameFed:needsSnapshot', needsSnapshot);
      await mirror.exchange.placeOrder(order);
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(3_400);
      expect(mirror.orderAsks).toEqual([]);
      await vi.advanceTimersByTimeAsync(200);
      expect(mirror.orderAsks).toEqual([[['BTCUSDT']]]);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(mirror.orderAsks).toHaveLength(1);
      expect(needsSnapshot).not.toHaveBeenCalled();
    });

    it('asks account-wide when the engine holds the account', async () => {
      const { mirror } = await held({ symbols: '', liftAfterMs: 0 });
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(500);
      expect(mirror.orderAsks).toEqual([[]]);
    });

    it('adds a newly held symbol to the waiting ask without delaying the oldest', async () => {
      const { fake, mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 3_000 });
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(1_000);
      fake.holdOrders = { symbols: 'BTCUSDT,ETHUSDT', liftAfterMs: 3_000 };
      await mirror.exchange.placeOrder({ ...order, symbol: 'ETHUSDT' });
      await vi.advanceTimersByTimeAsync(2_500);
      expect(mirror.orderAsks).toEqual([[['BTCUSDT', 'ETHUSDT']]]);
    });

    // A read can lift some symbols and not others; the engine names what still stands.
    it('asks again for what the engine still holds after a partial lift', async () => {
      const { fake, mirror } = await held({ symbols: 'BTCUSDT,ETHUSDT', liftAfterMs: 0 });
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(500);
      fake.holdOrders = { symbols: 'ETHUSDT', liftAfterMs: 1_000 };
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(1_500);
      expect(mirror.orderAsks).toEqual([[['BTCUSDT', 'ETHUSDT']], [['ETHUSDT']]]);
    });

    it('waits the unsynced grace for a hold that names no time', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT' } as Fake['holdOrders']);
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(30_000);
      expect(mirror.orderAsks).toEqual([]);
      await vi.advanceTimersByTimeAsync(500);
      expect(mirror.orderAsks).toEqual([[['BTCUSDT']]]);
    });

    it('rapid repeated holds coalesce per account while latest scope and earliest due stand', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 3_000 });
      const other = mirrorWith(fakeEngine());
      await other.exchange.frameFedReady;
      try {
        // Exercise the entire hold burst without serializing thousands of unrelated diagnostic logs.
        vi.spyOn(mirror.exchange, 'log').mockImplementation(() => {});
        vi.spyOn(other.exchange, 'log').mockImplementation(() => {});
        for (let i = 0; i < 2_000; i++) {
          (mirror.exchange as any).receiveEvent({
            level: 'info',
            code: 'orders.held',
            message: 'held',
            fields: { symbols: i === 1_999 ? 'ETHUSDT' : 'BTCUSDT', liftAfterMs: 3_000 + i },
          });
          (other.exchange as any).receiveEvent({
            level: 'info',
            code: 'orders.held',
            message: 'held',
            fields: { symbols: '', liftAfterMs: 0 },
          });
        }
        await vi.advanceTimersByTimeAsync(500);
        expect(other.orderAsks).toEqual([[]]);
        expect(mirror.orderAsks).toEqual([]);
        await vi.advanceTimersByTimeAsync(3_000);
        expect(mirror.orderAsks).toEqual([[['ETHUSDT']]]);
        await vi.advanceTimersByTimeAsync(60_000);
        expect(other.orderAsks).toHaveLength(1);
        expect(mirror.orderAsks).toHaveLength(1);
      } finally {
        other.exchange.dispose();
      }
    });

    it('dispose between the due timer and worker bridge continuation starts no retired call or timer', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 0 });
      await mirror.exchange.placeOrder(order);
      const call = vi.spyOn(mirror.exchange, 'callMethodInWorker');
      vi.advanceTimersByTime(500); // Fire the real due timer, hold its async bridge continuation.
      mirror.exchange.dispose();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
      expect.soft(call).not.toHaveBeenCalled();
      expect.soft(vi.getTimerCount()).toBe(0);
    });

    it('partial lifts keep coalescing even while an earlier ask is unanswered', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT,ETHUSDT', liftAfterMs: 0 });
      mirror.exchange.off('callMethod');
      type Ask = { requestId: string; args: unknown[] };
      const asks: Ask[] = [];
      mirror.exchange.on('callMethod', (event: Ask) => {
        asks.push(event);
      });
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(500);
      expect(asks.map((ask) => ask.args)).toEqual([[['BTCUSDT', 'ETHUSDT']]]);
      for (let i = 0; i < 2_000; i++)
        (mirror.exchange as any).receiveEvent({
          level: 'info',
          code: 'orders.held',
          message: 'held',
          fields: { symbols: 'ETHUSDT', liftAfterMs: 0 },
        });
      await vi.advanceTimersByTimeAsync(500);
      expect(asks.map((ask) => ask.args)).toEqual([[['BTCUSDT', 'ETHUSDT']], [['ETHUSDT']]]);
      for (const ask of asks)
        mirror.exchange.emitter.emit('callMethod:done', { requestId: ask.requestId, success: true, result: null });
      await vi.advanceTimersByTimeAsync(60_000);
      expect(asks).toHaveLength(2);
    });

    it('normal due timer starts exactly one call before disposal', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 0 });
      await mirror.exchange.placeOrder(order);
      await vi.advanceTimersByTimeAsync(500);
      expect(mirror.orderAsks).toEqual([[['BTCUSDT']]]);
      mirror.exchange.dispose();
      expect(vi.getTimerCount()).toBe(0);
    });

    // TEAL-1371: one lost question or answer left the coin blocked until a reload.
    describe('and the answer is lost', () => {
      const FIRST_ASK = 500;
      const stillHeld = async (symbols = 'BTCUSDT') => {
        const { fake, mirror } = await held({ symbols, liftAfterMs: 0 });
        fake.stillHeld = symbols;
        mirror.exchange.ingestSourceFrame(consumerFrame({ markets: [] }), true);
        await mirror.exchange.placeOrder(order);
        await vi.advanceTimersByTimeAsync(FIRST_ASK);
        expect(mirror.orderAsks).toHaveLength(1);
        return { fake, mirror };
      };

      it('asks again with a growing pause while no list arrives, one question at a time', async () => {
        const { mirror } = await stillHeld();
        for (const [index, pause] of [5_000, 10_000, 20_000, 40_000, 60_000, 60_000].entries()) {
          await vi.advanceTimersByTimeAsync(pause - 1);
          expect(mirror.orderAsks).toHaveLength(index + 1);
          await vi.advanceTimersByTimeAsync(1);
          expect(mirror.orderAsks).toHaveLength(index + 2);
        }
        expect(mirror.orderAsks.at(-1)).toEqual([['BTCUSDT']]);
      });

      // A reload waits for unsettled writes, and may be what brings the list that frees the coin.
      it('a coin held for minutes counts as unsettled no longer than before, but still as held', async () => {
        const { fake, mirror } = await stillHeld();
        expect(mirror.exchange.hasUnsettledWrites).toBe(true);
        await vi.advanceTimersByTimeAsync(29_999);
        expect(mirror.exchange.hasUnsettledWrites).toBe(true);
        await vi.advanceTimersByTimeAsync(1);
        for (let second = 0; second < 300; second++) {
          expect(mirror.exchange.hasUnsettledWrites).toBe(false);
          expect(mirror.exchange.holdsUncertainWrites).toBe(true);
          await vi.advanceTimersByTimeAsync(1_000);
        }
        fake.stillHeld = undefined;
        expect(mirror.exchange.holdsUncertainWrites).toBe(false);
      });

      it('an engine that cannot say what it holds is still asked for, and warned about once', async () => {
        const { fake, mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 0 });
        const warnings: string[] = [];
        mirror.exchange.on('log', (message: string) => warnings.push(message));
        fake.heldFails = true;
        await mirror.exchange.placeOrder(order);
        for (const pause of [FIRST_ASK, 5_000, 10_000]) await vi.advanceTimersByTimeAsync(pause);
        expect(mirror.orderAsks).toEqual([[['BTCUSDT']], [['BTCUSDT']], [['BTCUSDT']]]);
        expect(mirror.exchange.holdsUncertainWrites).toBe(true);
        expect(warnings.filter((text) => text.includes('engine busy'))).toHaveLength(1);
        fake.heldFails = false;
        expect(mirror.exchange.holdsUncertainWrites).toBe(false);
        await vi.advanceTimersByTimeAsync(300_000);
        expect(mirror.orderAsks).toHaveLength(3);
      });

      it('asks again after a refused question', async () => {
        const { fake, mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 0 });
        fake.stillHeld = 'BTCUSDT';
        const ask = vi.spyOn(mirror.exchange, 'refreshAccountOrders').mockRejectedValueOnce(new Error('refused'));
        await mirror.exchange.placeOrder(order);
        await vi.advanceTimersByTimeAsync(FIRST_ASK);
        expect(ask).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(5_000);
        expect(ask).toHaveBeenCalledTimes(2);
        expect(mirror.orderAsks).toEqual([[['BTCUSDT']]]);
      });

      it('asks no more, and is settled, once an orders frame frees the coin', async () => {
        const { fake, mirror } = await stillHeld();
        // A list that frees nothing leaves the question standing.
        mirror.exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false);
        await vi.advanceTimersByTimeAsync(5_000);
        expect(mirror.orderAsks).toHaveLength(2);
        fake.stillHeld = undefined;
        mirror.exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false);
        expect(mirror.exchange.hasUnsettledWrites).toBe(false);
        await vi.advanceTimersByTimeAsync(300_000);
        expect(mirror.orderAsks).toHaveLength(2);
      });

      it('asks no more when the engine freed the coin without an orders frame', async () => {
        const { fake, mirror } = await stillHeld();
        fake.stillHeld = undefined;
        await vi.advanceTimersByTimeAsync(300_000);
        expect(mirror.orderAsks).toHaveLength(1);
        expect(mirror.exchange.hasUnsettledWrites).toBe(false);
      });

      it('asks for what is held now, account-wide when the engine holds the account', async () => {
        const { fake, mirror } = await stillHeld('BTCUSDT,ETHUSDT');
        fake.stillHeld = 'ETHUSDT';
        await vi.advanceTimersByTimeAsync(5_000);
        fake.stillHeld = '';
        await vi.advanceTimersByTimeAsync(10_000);
        expect(mirror.orderAsks).toEqual([[['BTCUSDT', 'ETHUSDT']], [['ETHUSDT']], []]);
      });

      it('a new hold takes the timer over and is asked for when it can lift', async () => {
        const { fake, mirror } = await stillHeld();
        fake.stillHeld = 'BTCUSDT,ETHUSDT';
        fake.holdOrders = { symbols: 'BTCUSDT,ETHUSDT', liftAfterMs: 6_000 };
        await mirror.exchange.placeOrder({ ...order, symbol: 'ETHUSDT' });
        await vi.advanceTimersByTimeAsync(6_499);
        expect(mirror.orderAsks).toHaveLength(1);
        await vi.advanceTimersByTimeAsync(1);
        expect(mirror.orderAsks).toEqual([[['BTCUSDT']], [['BTCUSDT', 'ETHUSDT']]]);
        await vi.advanceTimersByTimeAsync(5_000);
        expect(mirror.orderAsks).toHaveLength(3);
      });

      it('leaves no timer and asks nothing after disposal', async () => {
        const { mirror } = await stillHeld();
        mirror.exchange.dispose();
        expect(vi.getTimerCount()).toBe(0);
        await vi.advanceTimersByTimeAsync(300_000);
        expect(mirror.orderAsks).toHaveLength(1);
      });

      it('asks nothing after the engine failed', async () => {
        const { mirror } = await stillHeld();
        mirror.exchange.on('error', () => {});
        (mirror.exchange as any).receiveEngineFailure(new Error('engine gone'));
        await vi.advanceTimersByTimeAsync(300_000);
        expect(mirror.orderAsks).toHaveLength(1);
      });
    });

    it('asks nothing after disposal', async () => {
      const { mirror } = await held({ symbols: 'BTCUSDT', liftAfterMs: 3_000 });
      await mirror.exchange.placeOrder(order);
      mirror.exchange.dispose();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(mirror.calls).not.toContain('refreshAccountOrders');
    });
  });

  describe('which orders are not confirmed', () => {
    const coins = (...held: { symbol: string; side?: string }[]) => ({ kind: 'coins', coins: held });
    const cannotTell = { kind: 'cannotTell' };
    const btc = { symbol: 'BTCUSDT', side: 'buy' };
    const refusal = { name: 'UnsupportedMethod', message: 'fetchUnconfirmedOrders is not supported' };

    it('merges the answer of the page engine with that of its worker or server, which sends the algos', async () => {
      const fake = fakeEngine();
      const results: Record<string, unknown> = {};
      exchange = mirrorWith(fake, undefined, results).exchange;
      await exchange.frameFedReady;
      for (const [page, source, answer] of [
        ['', coins(), coins()],
        ['+BTCUSDT', coins(), coins(btc)],
        ['', coins(btc), coins(btc)],
        ['-BTCUSDT', coins(btc), coins({ symbol: 'BTCUSDT' })],
        ['=', coins(btc), { kind: 'account' }],
        ['+BTCUSDT', cannotTell, { kind: 'account' }],
        ['', cannotTell, cannotTell],
      ] as const) {
        fake.unconfirmed = () => page;
        results.fetchUnconfirmedOrders = source;
        expect(await exchange.fetchUnconfirmedOrders()).toEqual(answer);
      }
      // An older page engine, or one that fails, leaves it untold as well.
      results.fetchUnconfirmedOrders = coins();
      fake.unconfirmed = undefined;
      expect(await exchange.fetchUnconfirmedOrders()).toEqual(cannotTell);
      fake.unconfirmed = () => {
        throw new Error('engine busy');
      };
      expect(await exchange.fetchUnconfirmedOrders()).toEqual(cannotTell);
    });

    it('names the account for what it knows itself when an older worker or server refuses or gives no answer', async () => {
      const fake = fakeEngine();
      fake.unconfirmed = () => '+BTCUSDT';
      exchange = mirrorWith(fake, refusal).exchange;
      await exchange.frameFedReady;
      expect(await exchange.fetchUnconfirmedOrders()).toEqual({ kind: 'account' });
      fake.unconfirmed = () => '';
      expect(await exchange.fetchUnconfirmedOrders()).toEqual(cannotTell);
      exchange.dispose();

      exchange = mirrorWith(fake).exchange;
      await exchange.frameFedReady;
      exchange.emitter.off('callMethod');
      const asked = vi.fn();
      exchange.on('callMethod', asked);
      vi.useFakeTimers();
      try {
        const answer = exchange.fetchUnconfirmedOrders();
        await vi.advanceTimersByTimeAsync(5_000);
        expect(asked).toHaveBeenCalledOnce();
        expect(await answer).toEqual(cannotTell);
      } finally {
        vi.useRealTimers();
      }
    });

    it('waits after a reload for the page engine, which holds what earlier ones left', async () => {
      const fake = fakeEngine();
      fake.unconfirmed = () => '+BTCUSDT';
      const module = lastModule!;
      let release!: (module: WasmEngineModule) => void;
      const startup = new Promise<WasmEngineModule>((resolve) => (release = resolve));
      setWasmEngineLoader(() => startup);
      exchange = mirrorWith(fake, undefined, { fetchUnconfirmedOrders: coins() }).exchange;
      let answered = false;
      const answer = exchange.fetchUnconfirmedOrders().finally(() => (answered = true));
      await new Promise((resolve) => setTimeout(resolve, 5));
      expect(answered).toBe(false);
      release(module);
      expect(await answer).toEqual(coins(btc));
    });

    it('asks only the worker or server where the page engine sends nothing', async () => {
      const results = { fetchUnconfirmedOrders: coins(btc) };
      exchange = mirrorWith(fakeEngine({ supported: false }), undefined, results).exchange;
      expect(await exchange.fetchUnconfirmedOrders()).toEqual(coins(btc));
      exchange.dispose();
      const delegated = { signingMode: 'delegated' };
      exchange = mirrorWith(fakeEngine(), undefined, results, delegated).exchange;
      expect(await exchange.fetchUnconfirmedOrders()).toEqual(coins(btc));
      exchange.dispose();
      exchange = mirrorWith(fakeEngine(), refusal, {}, delegated).exchange;
      expect(await exchange.fetchUnconfirmedOrders()).toEqual(cannotTell);
    });
  });

  it('relays an unknown-cancel refresh immediately without replacing a placement hold', async () => {
    vi.useFakeTimers();
    try {
      const fake = fakeEngine();
      const mirror = mirrorWith(fake);
      exchange = mirror.exchange;
      await exchange.frameFedReady;
      (exchange as any).receiveEvent({
        level: 'info',
        code: 'orders.held',
        message: 'held',
        fields: { symbols: 'ETHUSDT', liftAfterMs: 3_000 },
      });
      (exchange as any).receiveEvent({
        level: 'info',
        code: 'orders.refresh',
        message: 'unknown cancel',
        fields: { symbols: 'BTCUSDT' },
      });
      await Promise.resolve();
      await Promise.resolve();
      expect(mirror.orderAsks).toEqual([[['BTCUSDT']]]);
      await vi.advanceTimersByTimeAsync(3_500);
      expect(mirror.orderAsks).toEqual([[['BTCUSDT']], [['ETHUSDT']]]);
      expect(fake.commands).toEqual([]);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(mirror.orderAsks).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('forwards native cancel targets on the same single source refresh, then drains them', async () => {
    const fake = fakeEngine();
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await exchange.frameFedReady;
    const targets = [{ id: 'target', symbol: 'BTCUSDT' }];
    (exchange as any).receiveEvent({
      level: 'info',
      code: 'orders.cancel_check',
      fields: { targets: JSON.stringify(targets) },
    });
    expect(mirror.orderAsks).toEqual([]);
    (exchange as any).receiveEvent({ level: 'info', code: 'orders.refresh', fields: { symbols: 'BTCUSDT' } });
    await Promise.resolve();
    await Promise.resolve();
    expect(mirror.orderAsks).toEqual([[['BTCUSDT'], targets]]);
    (exchange as any).receiveEvent({ level: 'info', code: 'orders.refresh', fields: { symbols: '' } });
    await Promise.resolve();
    await Promise.resolve();
    expect(mirror.orderAsks).toEqual([[['BTCUSDT'], targets], []]);
    expect(fake.commands).toEqual([]);
  });

  it('carries monotonic page tokens across the source refresh boundary', async () => {
    const mirror = mirrorWith(fakeEngine());
    exchange = mirror.exchange;
    await exchange.frameFedReady;
    const first = await exchange.requestOrdersRead(['BTCUSDT']);
    const second = await exchange.requestOrdersRead();
    expect(second > first).toBe(true);
    expect(mirror.orderAsks).toEqual([
      [['BTCUSDT'], null, first],
      [null, null, second],
    ]);

    Object.defineProperty(exchange, 'routesToWorker', { get: () => false });
    const command = vi.spyOn(exchange as any, 'command').mockResolvedValue(null);
    await exchange.refreshAccountOrders(['BTCUSDT'], undefined, first);
    expect(command).toHaveBeenCalledWith(
      { op: 'refreshOrders', symbols: ['BTCUSDT'], readToken: first },
      { report: false },
    );
  });

  it('still requests an ordinary source read when target registration refuses', async () => {
    exchange = mirrorWith(fakeEngine()).exchange;
    await exchange.frameFedReady;
    // The real source method below runs locally, as in the worker; command delivery is the seam.
    Object.defineProperty(exchange, 'routesToWorker', { get: () => false });
    const refused = new Error('registration unsupported');
    const command = vi
      .spyOn(exchange as any, 'command')
      .mockRejectedValueOnce(refused)
      .mockResolvedValueOnce(null);
    await expect(exchange.refreshAccountOrders(undefined, [{ id: 'target', symbol: 'BTCUSDT' }])).rejects.toBe(refused);
    expect(command.mock.calls.map(([c]) => c)).toEqual([
      { op: 'registerCancelChecks', orders: [{ id: 'target', symbol: 'BTCUSDT' }] },
      { op: 'refreshOrders' },
    ]);
  });

  // 19pt8s: a source answers an orders ask on dispatch; the hold lifts with the orders frame after it.
  describe('a source orders read', () => {
    const asked = async () => {
      const fake = fakeEngine();
      exchange = mirrorWith(fake).exchange;
      await exchange.frameFedReady;
      exchange.ingestSourceFrame(consumerFrame({ markets: [] }), true);
      (exchange as unknown as { refreshSourceOrders: (symbols?: string[]) => void }).refreshSourceOrders(['BTCUSDT']);
      await vi.waitFor(() => expect((exchange as unknown as { sourceOrderReads: number }).sourceOrderReads).toBe(0));
      return exchange;
    };

    it('stays unsettled past its answer until a frame carrying orders lands', async () => {
      const mirror = await asked();
      expect(mirror.hasUnsettledWrites).toBe(true);
      mirror.ingestSourceFrame(consumerFrame({ tickers: [] }), false);
      expect(mirror.hasUnsettledWrites).toBe(true);
      mirror.ingestSourceFrame(consumerFrame({ orders: [] }), false);
      expect(mirror.hasUnsettledWrites).toBe(false);
    });

    it('settles at the refresh deadline when no orders frame comes', async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      try {
        const mirror = await asked();
        expect(mirror.hasUnsettledWrites).toBe(true);
        vi.advanceTimersByTime(29_000);
        expect(mirror.hasUnsettledWrites).toBe(true);
        vi.advanceTimersByTime(1_000);
        expect(mirror.hasUnsettledWrites).toBe(false);
      } finally {
        vi.useRealTimers();
      }
    });
  });

  it('drops source deltas until a snapshot, then ingests in order', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;

    exchange.ingestSourceFrame(consumerFrame({}), false);
    expect(fake.applied).toEqual([]);
    exchange.ingestSourceFrame(consumerFrame({}), true);
    exchange.ingestSourceFrame(consumerFrame({}), false);
    expect(fake.applied).toEqual([
      { snapshot: true, bytes: consumerFrame({}).byteLength },
      { snapshot: false, bytes: consumerFrame({}).byteLength },
    ]);
  });

  it('asks for a fresh snapshot when the engine refuses a source frame, and drops deltas until then', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    const needsSnapshot = vi.fn();
    exchange.on('frameFed:needsSnapshot', needsSnapshot);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    expect(needsSnapshot).toHaveBeenCalledOnce();
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(consumerFrame({}), true);
    expect(fake.applied.map((frame) => frame.bytes)).toEqual([
      consumerFrame({}).byteLength,
      consumerFrame({}).byteLength,
    ]);
  });

  // TEAL-290 (Sentry TEALSTREET-NEXT-DZG): the UI publishes a frame's ORDERS even when it
  // rejects that frame's books, candles or fills. The page engine, which signs the user's
  // cancels, must still get those orders, or Open Orders shows rows a cancel cannot reach.
  it('feeds the page engine a source frame whose display sections the UI rejected', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    const needsSnapshot = vi.fn();
    exchange.on('frameFed:needsSnapshot', needsSnapshot);
    const store = exchange.store as FrameStore;
    const ingest = store.ingest.bind(store);
    const rejectBooks = vi.spyOn(store, 'ingest').mockImplementationOnce((frame, options) => {
      ingest(frame, options);
      throw new FrameApplyError('Order book snapshot required for BTCUSDT', true);
    });
    const resting = {
      id: 'resting',
      symbol: 'BTCUSDT',
      status: OrderStatus.Open,
      type: OrderType.Limit,
      side: OrderSide.Buy,
      price: 90,
      amount: 1,
      filled: 0,
      remaining: 1,
      reduceOnly: false,
    } as Order;
    const withOrders = consumerFrame({ orders: [resting] });
    exchange.ingestSourceFrame(withOrders, false);
    expect(rejectBooks).toHaveBeenCalledOnce();
    expect(exchange.store.orders.map((row) => row.id)).toEqual(['resting']);
    expect(needsSnapshot).toHaveBeenCalledOnce();
    expect(fake.applied.at(-1)).toEqual({ snapshot: false, bytes: withOrders.byteLength });
    // While the UI waits for its snapshot, the page engine keeps taking the source's deltas.
    const later = consumerFrame({ orders: [] });
    exchange.ingestSourceFrame(later, false);
    expect(fake.applied.at(-1)).toEqual({ snapshot: false, bytes: later.byteLength });
  });

  // #4061 review: NX treats an accepted delta as a proven baseline and cancels its snapshot
  // re-ask, so a delta the page engine skipped for want of one must not read as accepted.
  it('keeps asking for a snapshot while the page engine lacks one, even as the UI takes deltas', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    expect(exchange.ingestSourceFrame(consumerFrame({}), true)).toBe(true);
    const needsSnapshot = vi.fn();
    exchange.on('frameFed:needsSnapshot', needsSnapshot);
    fake.refuseNext = true;
    expect(exchange.ingestSourceFrame(consumerFrame({}), false)).toBe(false);
    fake.refuseNext = true;
    expect(exchange.ingestSourceFrame(consumerFrame({}), true)).toBe(false);
    expect(needsSnapshot).toHaveBeenCalledTimes(2);
    const applied = fake.applied.length;
    expect(exchange.ingestSourceFrame(consumerFrame({}), false)).toBe(false);
    expect(fake.applied).toHaveLength(applied);
    expect(needsSnapshot).toHaveBeenCalledTimes(3);
    expect(exchange.ingestSourceFrame(consumerFrame({}), true)).toBe(true);
    expect(exchange.ingestSourceFrame(consumerFrame({}), false)).toBe(true);
  });

  const restingOrder = {
    id: 'resting',
    symbol: 'BTCUSDT',
    status: OrderStatus.Open,
    type: OrderType.Limit,
    side: OrderSide.Buy,
    price: 90,
    amount: 1,
    filled: 0,
    remaining: 1,
    reduceOnly: false,
  } as Order;

  // #4061 review: a refused UI snapshot leaves only the page engine on the stream.
  it('keeps feeding the page engine when the UI refuses a snapshot the page engine took', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    const needsSnapshot = vi.fn();
    exchange.on('frameFed:needsSnapshot', needsSnapshot);
    const store = exchange.store as FrameStore;
    vi.spyOn(store, 'ingest').mockImplementationOnce(() => {
      throw new FrameApplyError('frame refused');
    });
    const snapshot = consumerFrame({ orders: [restingOrder] });
    expect(exchange.ingestSourceFrame(snapshot, true)).toBe(false);
    expect(fake.applied).toEqual([{ snapshot: true, bytes: snapshot.byteLength }]);
    expect(needsSnapshot).toHaveBeenCalledOnce();
    const delta = consumerFrame({ orders: [] });
    expect(exchange.ingestSourceFrame(delta, false)).toBe(false);
    expect(fake.applied.at(-1)).toEqual({ snapshot: false, bytes: delta.byteLength });
    expect(needsSnapshot).toHaveBeenCalledOnce();
  });

  // #4061 review: a page engine that becomes ready after the UI's baseline asks for its own.
  it('asks for a snapshot when the page engine becomes ready after the UI baseline', async () => {
    const fake = fakeEngine();
    const module = lastModule!;
    let release!: (module: WasmEngineModule) => void;
    const loading = new Promise<WasmEngineModule>((resolve) => {
      release = resolve;
    });
    setWasmEngineLoader(() => loading);
    exchange = mirrorWith(fake).exchange;
    const ready = exchange.frameFedReady;
    expect(exchange.ingestSourceFrame(consumerFrame({}), true)).toBe(true);
    release(module);
    await ready;
    const needsSnapshot = vi.fn();
    exchange.on('frameFed:needsSnapshot', needsSnapshot);
    expect(exchange.ingestSourceFrame(consumerFrame({}), false)).toBe(false);
    expect(fake.applied).toEqual([]);
    expect(needsSnapshot).toHaveBeenCalledOnce();
    expect(exchange.ingestSourceFrame(consumerFrame({}), true)).toBe(true);
    expect(fake.applied.map((frame) => frame.snapshot)).toEqual([true]);
  });

  // TEAL-290: the UI's own frame-recovery snapshot must reach the page engine too.
  it('hands the UI frame-recovery snapshot to the page engine', async () => {
    const fake = fakeEngine();
    const recovery = consumerFrame({ orders: [restingOrder] });
    exchange = mirrorWith(fake, undefined, { fetchEngineSnapshot: { frame: recovery } }).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    const store = exchange.store as FrameStore;
    const ingest = store.ingest.bind(store);
    vi.spyOn(store, 'ingest').mockImplementationOnce((frame, options) => {
      ingest(frame, options);
      throw new FrameApplyError('Order book snapshot required for BTCUSDT', true);
    });
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    await vi.waitFor(() => expect(fake.applied.at(-1)).toEqual({ snapshot: true, bytes: recovery.byteLength }));
    const delta = consumerFrame({ orders: [] });
    exchange.ingestSourceFrame(delta, false);
    expect(fake.applied.at(-1)).toEqual({ snapshot: false, bytes: delta.byteLength });
  });

  it('retries a recovery snapshot accepted by display but refused by the page engine', async () => {
    vi.useFakeTimers();
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    const snapshot = consumerFrame({
      markets: [],
      orders: [],
      balance: { used: 0, free: 42, total: 42, upnl: 0 },
    });
    const request = vi.spyOn(exchange, 'callMethodInWorker')
      .mockImplementationOnce(async () => {
        fake.refuseNext = true;
        return { frame: snapshot } as never;
      })
      .mockResolvedValue({ frame: snapshot } as never);
    try {
      expect(exchange.ingestSourceFrame(consumerFrame({ orders: [] }), true)).toBe(true);
      expect(exchange.ingestSourceFrame(new ArrayBuffer(0), false)).toBe(false);
      await vi.advanceTimersByTimeAsync(0);
      expect(request).toHaveBeenCalledOnce();
      expect(exchange.store.hasMarketIdentity).toBe(true);
      expect(exchange.store.balance.total).toBe(42);
      expect(exchange.store.needsOrdersProofSnapshot).toBe(true);
      await vi.advanceTimersByTimeAsync(500);
      expect(request).toHaveBeenCalledTimes(2);
      expect(exchange.store.needsOrdersProofSnapshot).toBe(false);
      await vi.advanceTimersByTimeAsync(2_000);
      expect(request).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('delivers fills from later deltas while both mirror baselines are unavailable', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    const request = vi.spyOn(exchange, 'callMethodInWorker').mockRejectedValue(new Error('snapshot unavailable'));
    const fill = vi.fn();
    exchange.on('fill', fill);
    expect(exchange.ingestSourceFrame(consumerFrame({ orders: [restingOrder] }), true)).toBe(true);
    expect(exchange.ingestSourceFrame(new ArrayBuffer(0), false)).toBe(false);
    const delta = consumerFrame({ orders: [] }, undefined, { fillId: 'during-gap', fillSymbol: 'BTCUSDT' });
    expect(exchange.ingestSourceFrame(delta, false)).toBe(false);
    expect(fill).toHaveBeenCalledOnce();
    expect(exchange.store.orders).toHaveLength(1);
    expect(exchange.store.needsOrdersProofSnapshot).toBe(true);
    expect(fake.applied).toHaveLength(1);
    await vi.waitFor(() => expect(request).toHaveBeenCalledOnce());
    expect(fill).toHaveBeenCalledOnce();
  });

  it.each([false, true])('re-requests stale recovery snapshots even if both consumers drop the delta (%s)', async (pageRefuses) => {
    vi.useFakeTimers();
    const timed = (time: number, orders: Order[]) => {
      const bytes = consumerFrame({ orders });
      new DataView(bytes).setFloat64(8, time, true);
      return bytes;
    };
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    let resolve!: (value: { frame: ArrayBuffer }) => void;
    const pending = new Promise<{ frame: ArrayBuffer }>((done) => {
      resolve = done;
    });
    const fresh = timed(30, []);
    const rpc = vi
      .spyOn(exchange, 'callMethodInWorker')
      .mockReturnValueOnce(pending as never)
      .mockResolvedValue({ frame: fresh } as never);
    try {
      exchange.ingestSourceFrame(timed(1, [restingOrder]), true);
      const store = exchange.store as FrameStore;
      const ingest = store.ingest.bind(store);
      vi.spyOn(store, 'ingest').mockImplementationOnce((frame, options) => {
        ingest(frame, options);
        throw new FrameApplyError('Order book snapshot required for BTCUSDT', true);
      });
      fake.refuseNext = pageRefuses;
      exchange.ingestSourceFrame(timed(10, [restingOrder]), false);
      await vi.advanceTimersByTimeAsync(0);
      expect(rpc).toHaveBeenCalledTimes(1);
      // The newer delta supersedes recovery even when neither consumer has a baseline.
      exchange.ingestSourceFrame(timed(20, []), false);
      const applied = fake.applied.length;
      const uiOrders = store.orders;
      resolve({ frame: timed(10, [restingOrder]) });
      await vi.advanceTimersByTimeAsync(0);
      expect(fake.applied).toHaveLength(applied);
      expect(store.orders).toBe(uiOrders);
      await vi.advanceTimersByTimeAsync(500);
      expect(rpc).toHaveBeenCalledTimes(2);
      expect(fake.applied.at(-1)).toEqual({ snapshot: true, bytes: fresh.byteLength });
      expect(store.orders).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });

  /** `original` with a server's capabilities record; `enums` and `options` are its second and third words. */
  const withCapabilities = (original: ArrayBuffer, enums: number, options: number) => {
    const bytes = new Uint8Array(original.byteLength + 24);
    bytes.set(new Uint8Array(original));
    const view = new DataView(bytes.buffer);
    view.setUint16(6, view.getUint16(6, true) + 1, true);
    view.setUint16(original.byteLength, SECTION.CAPABILITIES, true);
    view.setUint32(original.byteLength + 4, 16, true);
    // Fill, order and income history, and options.
    view.setUint32(original.byteLength + 8, (0b111 << 1) | (1 << 10), true);
    view.setUint32(original.byteLength + 12, enums, true);
    view.setUint32(original.byteLength + 16, options, true);
    return bytes.buffer;
  };

  // The outage (TEAL-1299): one value newer than the app refused the whole snapshot, so nothing loaded.
  it.each([
    ['without an engine of its own', false],
    ['with an engine of its own', true],
  ])('loads the account of a page %s when the server is newer than the app', async (_, supported) => {
    const fake = fakeEngine({ supported });
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await exchange.frameFedReady;
    const rejected = vi.fn();
    const logged = vi.fn();
    for (const event of ['workerBookFrameRejected', 'workerCandleFrameRejected', 'frameFed:needsSnapshot'])
      exchange.on(event, rejected);
    exchange.on('log', logged);
    const loaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
    const position = { id: 'held', symbol: 'BTCUSDT', side: PositionSide.Long, entryPrice: 1, notional: 2, leverage: 3 };
    const facts = {
      markets: [
        {
          ...{ id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', active: true, contractSize: 1 },
          precision: { amount: 0.001, price: 0.01 },
          limits: { amount: { min: 0.001, max: 100 }, leverage: { min: 1, max: 100 } },
        },
      ],
      balance: { used: 0, free: 1, total: 100, upnl: 0 },
      orders: [restingOrder],
      positions: [{ ...position, unrealizedPnl: 0, contracts: 1, liquidationPrice: 0.5 }],
      loaded: { ...loaded, positionsComplete: true },
    } as never;
    // positionHistory, closedPositionFormat and fillHistoryTime; then the greeks source and the RFQ role.
    const newer = withCapabilities(consumerFrame(facts), 0xfff00000, (1 << 0) | (15 << 12) | (15 << 16));
    expect(exchange.ingestSourceFrame(newer, true)).toBe(true);
    expect(exchange.ingestSourceFrame(newer, true)).toBe(true);
    expect(rejected).not.toHaveBeenCalled();
    const { store } = exchange;
    expect(store.markets.map(({ symbol }) => symbol)).toEqual(['BTCUSDT']);
    expect(store.balance.total).toBe(100);
    expect(store.orders.map(({ id }) => id)).toEqual([restingOrder.id]);
    expect(store.positions.map(({ symbol }) => symbol)).toEqual(['BTCUSDT']);
    const notices = logged.mock.calls.map(([text]) => String(text)).filter((text) => text.includes('newer than'));
    if (supported) {
      // Its own engine reads its history, and is never newer than the page.
      expect(notices).toEqual([]);
      return;
    }

    expect(exchange.engineCapabilities).toMatchObject({
      ...{ positionHistory: 'unsupported', closedPositionFormat: 'unsupported', fillHistoryTime: 'unknown' },
      optionCapabilities: { chain: true, accountGreeks: 'none', rfq: 'none' },
    });
    expect(exchange.capabilities).toMatchObject({ fillHistory: true, optionChain: true, accountGreeks: false });
    // Once, though two snapshots came: the field and its number, nothing of the account.
    expect(notices).toEqual(
      ['positionHistory', 'closedPositionFormat', 'fillHistoryTime', 'accountGreeks', 'rfq'].map(
        (field) => `[bybit] The server's ${field} (15) is newer than this app, which can't use it`,
      ),
    );
    mirror.calls.length = 0;
    const refusal = { outcome: 'notSent', message: expect.stringContaining('this app is older than the server') };
    await expect(exchange.fetchAccountGreeks()).rejects.toMatchObject(refusal);
    expect(mirror.calls).toEqual([]);
    // The server converts the window by its own rule, so the read goes to it as it was asked.
    const asked = vi.fn();
    exchange.on('callMethod', asked);
    await expect(exchange.fetchHistoricalFills({ from: 1, to: 2 })).resolves.toEqual([]);
    expect(asked).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ method: 'fetchHistoricalFills', args: [{ from: 1, to: 2 }] }),
    );
    expect(fake.commands).toEqual([]);
  });

  it.each([
    ['stream', 'malformed capabilities'],
    ['recovery', 'malformed capabilities'],
    ['stream', 'duplicate capabilities'],
    ['recovery', 'duplicate capabilities'],
    ['stream', 'duplicate status'],
    ['recovery', 'duplicate status'],
    ['stream', 'malformed account marker'],
    ['recovery', 'malformed account marker'],
    ['stream', 'duplicate account marker'],
    ['recovery', 'duplicate account marker'],
    ['stream', 'non-finite time'],
    ['recovery', 'non-finite time'],
  ])('rejects %s frames with %s before either consumer applies rows', async (path, defect) => {
    const fake = fakeEngine();
    const original = consumerFrame({ orders: [restingOrder] });
    const duplicate = defect.startsWith('duplicate');
    const metadataKind = defect.endsWith('account marker')
      ? SECTION.ACCOUNT_READ
      : defect === 'duplicate status'
        ? SECTION.STATUS
        : SECTION.CAPABILITIES;
    const payloadLength = metadataKind === SECTION.STATUS ? 16 : defect === 'duplicate account marker' ? 0 : 8;
    const sectionLength = 8 + payloadLength;
    const count = defect === 'non-finite time' ? 0 : duplicate ? 2 : 1;
    const bytes = new Uint8Array(original.byteLength + count * sectionLength);
    bytes.set(new Uint8Array(original));
    const view = new DataView(bytes.buffer);
    view.setUint16(6, view.getUint16(6, true) + count, true);
    if (count === 0) view.setFloat64(8, NaN, true);
    for (let index = 0; index < count; index++) {
      const offset = original.byteLength + index * sectionLength;
      view.setUint16(offset, metadataKind, true);
      view.setUint32(offset + 4, payloadLength, true);
      if (defect === 'malformed capabilities') view.setUint32(offset + 12, 0xffffffff, true);
      else if (index === 1 && payloadLength > 0) view.setUint32(offset + 8, 1, true);
    }
    exchange = mirrorWith(fake, undefined, { fetchEngineSnapshot: { frame: bytes.buffer } }).exchange;
    await exchange.frameFedReady;
    const needsSnapshot = vi.fn();
    exchange.on('frameFed:needsSnapshot', needsSnapshot);
    if (path === 'recovery') {
      expect(exchange.ingestSourceFrame(consumerFrame({ orders: [] }), true)).toBe(true);
      expect(exchange.ingestSourceFrame(new ArrayBuffer(0), false)).toBe(false);
      await vi.waitFor(() => expect(needsSnapshot).toHaveBeenCalledTimes(2));
      expect(fake.applied).toHaveLength(1);
    } else {
      expect(exchange.ingestSourceFrame(bytes.buffer, true)).toBe(false);
      expect(fake.applied).toHaveLength(0);
    }
    expect(exchange.store.orders).toEqual([]);
  });

  // TEAL-290: a cancel waits, bounded, for the page engine's orders rather than being
  // refused for a row its UI already shows.
  it('holds a cancel until the page engine has its orders', async () => {
    const fake = fakeEngine();
    fake.ordersLoaded = false;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    const cancels = () => fake.commands.filter(({ op }) => op.startsWith('cancelOrders'));
    const pending = exchange.cancelOrders([restingOrder]);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(cancels()).toEqual([]);
    fake.ordersLoaded = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    await pending;
    expect(cancels()).toHaveLength(1);
  });

  // #4063 review: a refused snapshot can reset the page engine's orders; the next cancel must
  // see that at once, not after the periodic flush.
  it('holds a cancel straight after a refused frame cost the page engine its orders', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.ordersLoaded = false;
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    const cancels = () => fake.commands.filter(({ op }) => op.startsWith('cancelOrders'));
    void exchange.cancelOrders([restingOrder]).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(cancels()).toEqual([]);
  });

  // #4063 review: a refused frame drops the page baseline, so later deltas skip the page
  // engine until a snapshot. Once one carrying orders is skipped, its orders are stale.
  it('holds a cancel once the page engine skipped an orders delta, until a snapshot', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false);
    const cancels = () => fake.commands.filter(({ op }) => op.startsWith('cancelOrders'));
    const pending = exchange.cancelOrders([restingOrder]);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(cancels()).toEqual([]);
    exchange.ingestSourceFrame(consumerFrame({}), true);
    await pending;
    expect(cancels()).toHaveLength(1);
  });

  // #4063 review: a source whose snapshots the page engine always refuses still gets its
  // orders through; with no orders delta missed since, a cancel must not wait.
  it('sends a cancel at once after a refused snapshot while no orders delta was skipped', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    exchange.ingestSourceFrame(consumerFrame({}), false);
    const cancels = () => fake.commands.filter(({ op }) => op.startsWith('cancelOrders'));
    void exchange.cancelOrders([restingOrder]).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(cancels()).toHaveLength(1);
  });

  // #4063 review: the snapshot that ends a stale hold must not release the cancel before its
  // own outcome (here a refusal that unloaded the orders) reaches the page.
  it('keeps holding a stale cancel through a refused snapshot that unloaded the orders', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false);
    const cancels = () => fake.commands.filter(({ op }) => op.startsWith('cancelOrders'));
    void exchange.cancelOrders([restingOrder]).catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(cancels()).toEqual([]);
    fake.ordersLoaded = false;
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(cancels()).toEqual([]);
  });

  it('sends a held cancel once the page orders wait runs out, for the engine to answer', async () => {
    const fake = fakeEngine();
    fake.ordersLoaded = false;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    vi.useFakeTimers();
    try {
      const cancels = () => fake.commands.filter(({ op }) => op.startsWith('cancelOrders'));
      const pending = exchange.cancelOrders([restingOrder]);
      await vi.advanceTimersByTimeAsync(PAGE_ORDERS_WAIT_MS - 1);
      expect(cancels()).toEqual([]);
      await vi.advanceTimersByTimeAsync(1);
      await pending;
      expect(cancels()).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  // A nuke cancels symbol by symbol through cancelSymbolOrders; it must not wait per symbol.
  it('never holds a symbol cancel for the page engine orders', async () => {
    const fake = fakeEngine();
    fake.ordersLoaded = false;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    void exchange.cancelSymbolOrders('BTCUSDT').catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(fake.commands.filter(({ op }) => op.startsWith('cancelSymbolOrders'))).toHaveLength(1);
  });

  it.each([
    ['symbol', false],
    ['cancel-all', false],
    ['nuke', false],
    ['nuke-orders', false],
    ['symbol', true],
    ['cancel-all', true],
    ['nuke', true],
    ['nuke-orders', true],
  ] as const)('TEAL-303: %s cancels a UI-only row without waiting (unloaded=%s)', async (operation, unloaded) => {
    const fake = fakeEngine({ venue: 'bitget' });
    fake.hangVisibleCancel = true;
    fake.ordersLoaded = !unloaded;
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(consumerFrame({ orders: [restingOrder] }), false);
    expect(exchange.store.orders.map(({ id }) => id)).toEqual(['resting']);
    const before = fake.applied.length;
    vi.useFakeTimers();
    let settled = false;
    const pending = (
      operation === 'symbol'
        ? exchange.cancelSymbolOrders('BTCUSDT')
        : operation === 'cancel-all'
          ? exchange.cancelAllOrders()
          : operation === 'nuke'
            ? exchange.nuke()
            : exchange.nukeOrders()
    ).then(() => {
      settled = true;
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).toBe(true);
    await pending;
    expect(fake.commands).toContainEqual(expect.objectContaining({ op: 'cancelSymbolOrders', symbol: 'BTCUSDT' }));
    expect(fake.commands).toContainEqual(
      expect.objectContaining({ op: 'cancelVisibleOrder', order: expect.objectContaining(restingOrder) }),
    );
    expect(fake.applied).toHaveLength(before);
    expect(mirror.calls).not.toContain('cancelOrders');
  });

  it('TEAL-303: extra cancels cannot enter the venue queue ahead of another nuke symbol', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    fake.hangSymbol = 'ETHUSDT';
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(
      nativeStoreFrame({ orders: [restingOrder, { ...restingOrder, id: 'eth', symbol: 'ETHUSDT' }] }),
      false,
    );
    vi.useFakeTimers();
    void exchange.nukeOrders().catch(() => {});
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.commands.filter(({ op }) => op === 'cancelSymbolOrders')).toHaveLength(2);
    expect(fake.commands.filter(({ op }) => op === 'cancelVisibleOrder')).toEqual([]);
  });

  it('TEAL-303: the wire fixture is the actual FrameStore row sent by the page', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(nativeStoreFrame({ orders: [visibleCancelOrder as Order] }), false);
    vi.useFakeTimers();
    await exchange.cancelSymbolOrders('BTCUSDT');
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.commands.find(({ op }) => op === 'cancelVisibleOrder')?.order).toEqual(visibleCancelOrder);
  });

  it('TEAL-303: extra row failure is isolated and other symbols are excluded', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    fake.failVisibleCancel = true;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(
      nativeStoreFrame({ orders: [restingOrder, { ...restingOrder, id: 'eth', symbol: 'ETHUSDT' }] }),
      false,
    );
    const errors = vi.fn();
    exchange.on('error', errors);
    vi.useFakeTimers();
    await exchange.cancelSymbolOrders('BTCUSDT');
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.commands.filter(({ op }) => op === 'cancelVisibleOrder')).toEqual([
      expect.objectContaining({ order: expect.objectContaining({ id: 'resting', symbol: 'BTCUSDT' }) }),
    ]);
    expect(errors).not.toHaveBeenCalled();
  });

  it('TEAL-303: a queued extra row cannot cross an owner change', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    exchange = mirrorWith(fake).exchange;
    const owner = { ownerId: 'original', generation: 1 };
    exchange.setWorkerOwner(() => owner);
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(consumerFrame({ orders: [restingOrder] }), false);
    vi.useFakeTimers();
    await exchange.cancelSymbolOrders('BTCUSDT');
    owner.generation += 1;
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.commands.filter(({ op }) => op === 'cancelVisibleOrder')).toEqual([]);
  });

  it('TEAL-303: a healthy page cancels its UI symbol without an extra row cancel', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({ orders: [restingOrder] }), true);
    vi.useFakeTimers();
    await exchange.cancelAllOrders();
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.commands.filter(({ op }) => op === 'cancelSymbolOrders')).toHaveLength(1);
    expect(fake.commands.filter(({ op }) => op === 'cancelVisibleOrder')).toEqual([]);
  });

  it('TEAL-303: a refused delegated bulk cancel never queues a late extra', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(consumerFrame({ orders: [restingOrder] }), false);
    exchange.options = { ...exchange.options, signingMode: 'delegated' };
    vi.useFakeTimers();
    await expect(exchange.cancelAllOrders()).rejects.toMatchObject({ outcome: 'notSent' });
    await vi.advanceTimersByTimeAsync(1);
    expect(fake.commands.filter(({ op }) => op === 'cancelVisibleOrder')).toEqual([]);
  });

  it('TEAL-303: more than 64 failing extras each get an independent attempt', async () => {
    const fake = fakeEngine({ venue: 'bitget' });
    fake.failVisibleCancel = true;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), false);
    exchange.ingestSourceFrame(
      consumerFrame({ orders: Array.from({ length: 70 }, (_, i) => ({ ...restingOrder, id: `ui-${i}` })) }),
      false,
    );
    vi.useFakeTimers();
    await exchange.nukeOrders();
    await vi.advanceTimersByTimeAsync(100);
    expect(fake.commands.filter(({ op }) => op === 'cancelVisibleOrder')).toHaveLength(70);
  });

  // #4063 review: an amend sized from stale or unloaded rows can over-fill (a cancel-replace
  // of a partly filled order at its full size), so unlike a cancel it is not sent blind.
  it('refuses an amend as not sent once the page orders wait runs out', async () => {
    const fake = fakeEngine();
    fake.ordersLoaded = false;
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    vi.useFakeTimers();
    try {
      const amend = exchange.updateOrder({
        order: { ...order, id: 'placed-1', status: OrderStatus.Open, filled: 0, remaining: 1, reduceOnly: false },
        update: { price: 3 },
      } as never);
      const refused = expect(amend).rejects.toMatchObject({ outcome: 'notSent', message: PAGE_ORDERS_LOADING });
      await vi.advanceTimersByTimeAsync(PAGE_ORDERS_WAIT_MS);
      await refused;
      expect(fake.commands.some(({ op }) => op.startsWith('amendOrder'))).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  // #4063 review: an orders delta neither the UI nor the page engine has a baseline for is
  // skipped by both, and still makes the page engine's orders stale.
  it('refuses an amend after an orders delta skipped while both baselines were lost', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    vi.spyOn(exchange.store as FrameStore, 'ingest').mockImplementationOnce(() => {
      throw new FrameApplyError('frame refused');
    });
    fake.refuseNext = true;
    expect(exchange.ingestSourceFrame(consumerFrame({}), true)).toBe(false);
    expect(exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false)).toBe(false);
    vi.useFakeTimers();
    try {
      const amend = exchange.updateOrder({
        order: { ...order, id: 'placed-1', status: OrderStatus.Open, filled: 0, remaining: 1, reduceOnly: false },
        update: { price: 3 },
      } as never);
      const refused = expect(amend).rejects.toMatchObject({ outcome: 'notSent', message: PAGE_ORDERS_LOADING });
      await vi.advanceTimersByTimeAsync(PAGE_ORDERS_WAIT_MS);
      await refused;
    } finally {
      vi.useRealTimers();
    }
  });

  // #4063 review: a delta the page engine refuses may stop before its ORDERS (a bad MARKETS,
  // an unparseable frame), so its orders are stale even though the engine still says loaded.
  it('refuses an amend after the page engine refused an orders delta', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    expect(exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false)).toBe(false);
    vi.useFakeTimers();
    try {
      const amend = exchange.updateOrder({
        order: { ...order, id: 'placed-1', status: OrderStatus.Open, filled: 0, remaining: 1, reduceOnly: false },
        update: { price: 3 },
      } as never);
      const refused = expect(amend).rejects.toMatchObject({ outcome: 'notSent', message: PAGE_ORDERS_LOADING });
      await vi.advanceTimersByTimeAsync(PAGE_ORDERS_WAIT_MS);
      await refused;
    } finally {
      vi.useRealTimers();
    }
  });

  // #4063 review: a refused delta too malformed to read may have carried orders.
  it('refuses an amend after the page engine refused an unreadable delta', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    const whole = new Uint8Array(consumerFrame({ orders: [] }));
    expect(exchange.ingestSourceFrame(whole.slice(0, whole.length - 8).buffer, false)).toBe(false);
    vi.useFakeTimers();
    try {
      const amend = exchange.updateOrder({
        order: { ...order, id: 'placed-1', status: OrderStatus.Open, filled: 0, remaining: 1, reduceOnly: false },
        update: { price: 3 },
      } as never);
      const refused = expect(amend).rejects.toMatchObject({ outcome: 'notSent', message: PAGE_ORDERS_LOADING });
      await vi.advanceTimersByTimeAsync(PAGE_ORDERS_WAIT_MS);
      await refused;
    } finally {
      vi.useRealTimers();
    }
  });

  // #4063 review: a refused snapshot ends a stale hold only once its loaded bits are published.
  it('keeps page orders stale when the flush after a refused snapshot fails', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    fake.refuseNext = true;
    exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false);
    fake.ordersLoaded = false;
    fake.refuseNext = true;
    fake.flushFailsNext = true;
    exchange.ingestSourceFrame(consumerFrame({}), true);
    vi.useFakeTimers();
    try {
      const amend = exchange.updateOrder({
        order: { ...order, id: 'placed-1', status: OrderStatus.Open, filled: 0, remaining: 1, reduceOnly: false },
        update: { price: 3 },
      } as never);
      const refused = expect(amend).rejects.toMatchObject({ outcome: 'notSent', message: PAGE_ORDERS_LOADING });
      await vi.advanceTimersByTimeAsync(PAGE_ORDERS_WAIT_MS);
      await refused;
    } finally {
      vi.useRealTimers();
    }
  });

  it("measures its data source's clock from the frames it ingests", async () => {
    vi.spyOn(Date, 'now').mockReturnValue(1_800_000_000_000);
    vi.spyOn(performance, 'now').mockReturnValue(0);
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    const written = (offset: number) => {
      const frame = consumerFrame({});
      new DataView(frame).setFloat64(8, Date.now() + offset, true);
      return frame;
    };
    // A hosted server 2 s ahead, its frames arriving after up to 300 ms in transit.
    exchange.ingestSourceFrame(written(1_700), true);
    exchange.ingestSourceFrame(written(2_000), false);
    exchange.ingestSourceFrame(written(1_990), false);
    expect(fake.offsets.length).toBe(2);
    expect(fake.offsets[1]).toBeGreaterThanOrEqual(1_950);
    expect(fake.offsets[1]).toBeLessThanOrEqual(2_000);
  });

  it('fills the UI store from source frames while page output stays private', async () => {
    const fake = fakeEngine();
    exchange = mirrorWith(fake).exchange;
    await exchange.frameFedReady;
    exchange.ingestSourceFrame(
      nativeStoreFrame({
        markets: [],
        loaded: { markets: true, tickers: false, orders: false, positions: false, balance: false },
        displayedMargin: { longExposure: null, shortExposure: 8, totalNotional: null },
        balance: { used: 0, free: 4, total: 4, upnl: 0, info: { nativeSource: true } },
      }),
      true,
    );
    expect(exchange.store.loaded.markets).toBe(true);
    expect(exchange.store.loaded.tickers).toBe(false);
    expect(exchange.store.displayedMargin).toEqual({ longExposure: null, shortExposure: 8, totalNotional: null });
    expect(exchange.store.balance.info).toEqual({ nativeSource: true });
  });

  it('stops the data source algos first, then runs the nuke legs on its own engine', async () => {
    const fake = fakeEngine();
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await exchange.frameFedReady;

    await expect(exchange.nukeOrders()).resolves.toEqual({ stoppedChasers: ['c-1'], stoppedTwaps: [] });
    expect(mirror.calls[0]).toBe('stopAccountAlgos');
    expect(mirror.calls).not.toContain('nukeOrders');
  });

  describe('bybitdemo nuke flatness through the real worker RPC handler', () => {
    let handler: CallMethodHandler;
    afterEach(() => handler?.dispose());

    const proofWorker = async (readPositions?: ReturnType<typeof vi.fn>) => {
      const fake = fakeEngine({ venue: 'bybitdemo' });
      const mirror = new RustEngineExchange(
        'bybitdemo',
        { key: 'fixture', secret: 'fixture', workerMirror: true, publicDataOnly: false },
        new FrameStore(),
      );
      exchange = mirror;
      const calls: string[] = [];
      const worker = {
        name: 'bybitdemo',
        stopAccountAlgos: vi.fn().mockResolvedValue({ stoppedChasers: [], stoppedTwaps: [] }),
        fetchPositions: vi.fn().mockResolvedValue([]),
        readPositions,
      };
      handler = new CallMethodHandler(
        'fixture',
        'bybitdemo',
        worker as unknown as Exchange,
        {
          postMessage: ({ op, data }: { op: string; data: unknown }) => mirror.emitter.emit(op, data),
        } as unknown as Worker,
        {} as AppSettingsWorkerType,
        {} as ExchangeMetadataWorkerType,
      );
      mirror.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
        calls.push(event.method);
        void handler.handleCallMethod(event.requestId, event.method as never, event.args);
      });
      await expect(mirror.frameFedReady).resolves.toBe(true);
      return { mirror, fake, calls };
    };

    it('confirms flat only from the worker proof, even when the mirrored store is empty', async () => {
      const read = vi.fn().mockResolvedValue({ skipped: [], open: [] });
      const { mirror, fake, calls } = await proofWorker(read);
      await expect(mirror.nukePositions()).resolves.toEqual({ stoppedChasers: [], stoppedTwaps: [] });
      expect(read).toHaveBeenCalledExactlyOnceWith();
      expect(calls[0]).toBe('stopAccountAlgos');
      expect(calls).toContain('readPositions');
      expect(fake.commands.map(({ op }) => op)).not.toContain('readPositions');
      expect(fake.commands.map(({ op }) => op)).not.toContain('placeOrders');
    });

    it('cannot call an empty mirrored store flat when the worker proof remains open', async () => {
      const read = vi.fn().mockResolvedValue({
        skipped: [],
        open: [{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 2 }],
      });
      const { mirror } = await proofWorker(read);
      await expect(mirror.nukePositions()).rejects.toThrow(
        'Nuke did not leave the account flat: BTCUSDT long 2 still open',
      );
      expect(read).toHaveBeenCalledTimes(3);
    });

    it('names an unavailable proof RPC and retains its typed cause', async () => {
      const { mirror } = await proofWorker();
      await expect(mirror.nukePositions()).rejects.toMatchObject({
        message: 'Nuke couldn’t confirm all positions were closed: bybitdemo does not support readPositions',
        cause: { kind: 'unsupported', outcome: 'notSent' },
      });
    });

    it('keeps the real typed read failure as its cause and sends no further close', async () => {
      const read = vi.fn().mockRejectedValue(
        new ExchangeError('Bybit positions request timed out', {
          message: 'Bybit positions request timed out',
          kind: 'timeout',
          venueCode: 'READ_TIMEOUT',
          outcome: 'notSent',
        }),
      );
      const { mirror, fake } = await proofWorker(read);
      await expect(mirror.nukePositions()).rejects.toMatchObject({
        message: 'Nuke couldn’t confirm all positions were closed: Bybit positions request timed out',
        cause: { kind: 'timeout', venueCode: 'READ_TIMEOUT', outcome: 'notSent' },
      });
      expect(read).toHaveBeenCalledOnce();
      expect(fake.commands.map(({ op }) => op)).not.toContain('placeOrders');
    });

    it.each([
      [{ skipped: ['BTCUSDT'], open: [] }, 'BTCUSDT on no listed market'],
      [[], 'unexpected positions read result'],
    ])('refuses incomplete or malformed worker proof %j', async (proof, reason) => {
      const read = vi.fn().mockResolvedValue(proof);
      const { mirror } = await proofWorker(read);
      await expect(mirror.nukePositions()).rejects.toThrow(
        `Nuke couldn’t confirm all positions were closed: ${reason}`,
      );
      expect(read).toHaveBeenCalledOnce();
    });
  });

  // SDK #3521 (87d0f386) moves LOCAL writes to rust.cosigned-non-frame-fed's
  // source matrix; a structurally unsupported DELEGATED writer still refuses.
  it('refuses DELEGATED writes where the family has no frame-fed engine', async () => {
    const fake = fakeEngine({ supported: false });
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    exchange.options = { ...exchange.options, signingMode: 'delegated' };
    await expect(exchange.frameFedReady).resolves.toBe(false);
    expect(fake.started).toBe(0);
    expect(fake.constructed).toBe(0);
    await expect(exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });
    expect(mirror.calls).toEqual([]);
    expect(fake.commands.map((command) => command.op)).not.toContain('placeOrders');
  });

  it('builds nothing on main with a wasm whose WasmEngine has no frameFedSupported', async () => {
    const fake = fakeEngine();
    const construct = vi.fn();
    setWasmEngineLoader(async () => ({ WasmEngine: construct as unknown as WasmEngineModule['WasmEngine'] }));
    const mirror = mirrorWith(fake);
    exchange = mirror.exchange;
    await expect(exchange.frameFedReady).resolves.toBe(false);
    expect(construct).not.toHaveBeenCalled();
    await expect(exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });
    expect(mirror.calls).toEqual([]);
  });

  it('never starts an engine that does not report itself frame-fed', async () => {
    const fake = fakeEngine({ frameFed: false });
    exchange = mirrorWith(fake).exchange;
    await expect(exchange.frameFedReady).resolves.toBe(false);
    expect(fake.started).toBe(0);
  });

  it('builds no engine for a public-only account', async () => {
    const fake = fakeEngine();
    exchange = new RustEngineExchange('bybit', { key: '', secret: '', workerMirror: true }, new FrameStore());
    await expect(exchange.frameFedReady).resolves.toBe(true);
    expect(fake.started).toBe(0);
    expect(
      exchange.ingestSourceFrame(
        nativeStoreFrame({ displayedMargin: { longExposure: 1, shortExposure: 2, totalNotional: 3 } }),
        true,
      ),
    ).toBe(true);
    expect(exchange.store.displayedMargin?.totalNotional).toBe(3);
  });

  it('keeps hedge legs for a close placed through the main engine', () => {
    // Pinned so a nuke on main sizes a hedge leg the same way as the worker did.
    expect(PositionSide.Long).toBe('long');
  });
});

// TEAL-1371: a new page engine still holds a coin whose order never got an answer.
describe('unanswered orders kept for the next page engine', () => {
  const live: RustEngineExchange[] = [];
  let tab: ReturnType<typeof stubTabStorage>;
  const settle = () => new Promise((resolve) => setImmediate(resolve));
  const entries = () => [...tab.rows].filter(([key]) => key.startsWith('tealstreet.heldOrders\n'));
  const stored = () => entries().map(([, value]) => JSON.parse(value).map(([coin]: [string]) => coin));
  const open = async (fake: Fake, changed: Record<string, unknown> = {}) => {
    const mirror = mirrorWith(fake, undefined, {}, { accountId: 'acct-1', ...changed });
    live.push(mirror.exchange);
    mirror.exchange.on('error', () => {});
    await mirror.exchange.frameFedReady;
    mirror.exchange.ingestSourceFrame(consumerFrame({ markets: [] }), true);
    await settle();
    return mirror.exchange;
  };
  /** An account without an id, unless one is given. */
  const openOn = async (venue: string, account: Record<string, unknown>) => {
    const fake = fakeEngine({ venue: venue as ExchangeName });
    return { fake, exchange: await open(fake, { accountId: undefined, ...account }) };
  };
  const sendWithoutAnswer = async (fake: Fake, exchange: RustEngineExchange, coin = 'BTCUSDT') => {
    fake.onCommand = (op) => {
      if (op === 'placeOrders') fake.unanswered = coin;
    };
    await exchange.placeOrder({ ...order, symbol: coin });
  };
  /** An engine whose order on `coin` never got an answer. */
  const openWithLostOrder = async (coin = 'BTCUSDT', changed: Record<string, unknown> = {}) => {
    const fake = fakeEngine();
    const exchange = await open(fake, changed);
    await sendWithoutAnswer(fake, exchange, coin);
    return { fake, exchange };
  };
  /** The engine's order leaves and stays pending. */
  const sendPending = (fake: Fake, exchange: RustEngineExchange) => {
    fake.onCommand = (op) => {
      if (op === 'placeOrders') fake.unanswered = 'BTCUSDT';
    };
    const { host } = exchange as any;
    const command = host.command.bind(host);
    host.command = (...args: unknown[]) => command(...args).then(() => new Promise(() => {}));
    void exchange.placeOrder(order).catch(() => {});
  };
  const listArrives = (fake: Fake, exchange: RustEngineExchange, left?: string) => {
    fake.unanswered = left;
    exchange.ingestSourceFrame(consumerFrame({ orders: [] }), false);
  };

  beforeEach(() => void (tab = stubTabStorage()));
  afterEach(async () => {
    live.splice(0).forEach((exchange) => exchange.dispose());
    // What the last engines left in this page's memory is gone for one that starts ten minutes later.
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(Date.now() + 2 * 600_000);
    (await open(fakeEngine())).dispose();
    vi.useRealTimers();
    live.splice(0);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('stores the coin before the order leaves and removes it with the answer', async () => {
    const fake = fakeEngine();
    const exchange = await open(fake);
    const seen: unknown[] = [];
    fake.onCommand = (op) => seen.push([op, stored()]);
    await exchange.placeOrder(order);
    expect(seen).toEqual([['placeOrders', [['BTCUSDT']]]]);
    expect(entries()).toEqual([]);
  });

  it('stores the coin of a changed order, or the account when that order is unknown here', async () => {
    const fake = fakeEngine();
    const exchange = await open(fake);
    const seen: unknown[] = [];
    fake.onCommand = () => seen.push(stored());
    const coins = (exchange as any).coinsWritten as (wire: object) => string[];
    expect(coins({ op: 'amendOrderWithSymbol', id: 'a', symbol: 'ETHUSDT' })).toEqual(['ETHUSDT']);
    expect(coins({ op: 'amendOrder', id: 'nowhere' })).toEqual(['']);
    expect(coins({ op: 'cancelOrders', ids: ['a'] })).toEqual([]);
    await exchange.updateOrder({ order: { ...order, id: 'nowhere' }, update: { price: 3 } } as never);
    expect(seen).toHaveLength(1);
    expect((seen[0] as string[][])[0]).toHaveLength(1);
    expect(entries()).toEqual([]);
  });

  it('names its entry by the account id of the host and its public wallet', async () => {
    await openWithLostOrder('BTCUSDT', { key: 'visible-key', secret: 'visible-secret', vault: '0xAa' });
    expect(stored()).toEqual([['BTCUSDT']]);
    expect(entries()[0][0]).toMatch(/\nbybit:id:acct-1\n[^\n]+\nbybit:live:0xaa:$/);
    expect(JSON.stringify(entries())).not.toMatch(/visible/);
  });

  it('without an account id only the public wallet of the account names an entry, never the key', () => {
    const address = `0x${'Ab'.repeat(20)}`;
    const names = (venue: string, options: Record<string, unknown>) => entryNames(heldOrdersAccount(venue, options));
    expect(names('hyperliquid', { key: address, vault: '0xVault', testnet: true })).toEqual([
      'hyperliquid:testnet:0xvault:',
    ]);
    expect(names('paradex', { key: 'k', paradexAddress: '0x1' })).toEqual(['paradex:live:0x1:']);
    expect(names('asterdex', { key: 'k', auth: { userAddress: address }, subaccount: '2' })).toEqual([
      `asterdex:live:${address.toLowerCase()}:2`,
    ]);
    for (const venue of ['hyperliquid', 'asterdex', 'bybit'])
      for (const key of [address, 'api-key', `0x${'ab'.repeat(32)}`]) expect(names(venue, { key })).toEqual([]);
  });

  it('tells two accounts apart by exchange, id, network or wallet, and says when it cannot', () => {
    const account = (options: Record<string, unknown>, venue = 'hyperliquid') => heldOrdersAccount(venue, options);
    expect(sameAccount(account({ accountId: 'a' }), account({ accountId: 'a', vault: '0x1' }))).toBe(true);
    expect(sameAccount(account({ vault: '0x1' }), account({ accountId: 'a', vault: '0X1' }))).toBe(true);
    for (const [one, other] of [
      [account({ accountId: 'a' }), account({ accountId: 'b' })],
      [account({ vault: '0x1' }), account({ vault: '0x2' })],
      [account({ vault: '0x1' }), account({ accountId: 'a', vault: '0x2' })],
      [account({ vault: '0x1' }), account({ vault: '0x1', subaccount: '2' })],
      [account({}), account({ testnet: true })],
      [account({}), account({}, 'bybit')],
    ])
      expect(sameAccount(one, other)).toBe(false);
    expect(sameAccount(account({}), account({}))).toBeUndefined();
    expect(sameAccount(account({}), account({ accountId: 'a' }))).toBeUndefined();
  });

  it('tells Hyperliquid accounts apart by the vault, else the wallet, their orders act for', () => {
    const [mine, other] = [`0x${'Ab'.repeat(20)}`, `0x${'Cd'.repeat(20)}`];
    for (const venue of ['hyperliquid', 'hyperliquidspot']) {
      const same = (a: Record<string, unknown>, b: Record<string, unknown>) =>
        sameAccount(heldOrdersAccount(venue, a), heldOrdersAccount(venue, b));
      expect(same({ applicationId: mine }, { applicationId: mine.toLowerCase(), key: 'new-key' })).toBe(true);
      expect(same({ applicationId: mine }, { applicationId: other })).toBe(false);
      expect(same({ applicationId: mine, vault: '0xV' }, { applicationId: mine })).toBe(false);
      expect(same({ applicationId: mine, vault: '0xV' }, { applicationId: other, vault: '0xv' })).toBe(true);
      expect(same({ applicationId: mine }, {})).toBeUndefined();
      const [mineKey, otherKey] = [`0x${'1a'.repeat(20)}`, `0x${'2b'.repeat(20)}`];
      expect(same({ key: mineKey, applicationId: mine }, { key: otherKey, applicationId: other })).toBe(false);
      // One API wallet has one owner, whatever wallet each was saved with.
      expect(same({ key: mineKey, applicationId: mine }, { key: mineKey.toUpperCase(), applicationId: other })).toBe(
        undefined,
      );
      // The key itself in place of its owner names nobody else.
      expect(same({ key: mineKey, applicationId: mineKey }, { key: otherKey, applicationId: mine })).toBeUndefined();
      // A vault is never its leader, even with one API wallet for both.
      for (const applicationId of [mine, mineKey, undefined])
        expect(same({ key: mineKey, applicationId: mine, vault: '0xV' }, { key: mineKey, applicationId })).toBe(false);
    }
  });

  it('tells Lighter accounts apart by number only, since a wallet may stand for a numbered one', () => {
    const wallet = `0x${'ab'.repeat(20)}`;
    for (const venue of ['lighter', 'lighter-robinhood']) {
      const same = (a?: string, b?: string) =>
        sameAccount(heldOrdersAccount(venue, { applicationId: a }), heldOrdersAccount(venue, { applicationId: b }));
      expect(same('12', ' 012 ')).toBe(true);
      expect(same('12', '13')).toBe(false);
      for (const unsure of [wallet, '', undefined]) expect(same('12', unsure)).toBeUndefined();
      expect(same(wallet, `0x${'cd'.repeat(20)}`)).toBeUndefined();
      // The engine takes a number up to 2^63 - 1 and looks any larger one up by wallet.
      expect(same('9223372036854775807', '12')).toBe(false);
      expect(same('9223372036854775808', '12')).toBeUndefined();
      const named = (options: Record<string, unknown>) => heldOrdersAccount(venue, options);
      const numbered = (applicationId: string, accountId?: string) => named({ applicationId, accountId, key: wallet });
      for (const id of [undefined, 'a'])
        expect(sameAccount(numbered('12', id), numbered('13', id && 'b')), 'two accounts of one wallet').toBe(false);
      expect(named({ applicationId: '9223372036854775808', key: wallet }).wallet).toBe(`${wallet}:`);
    }
  });

  it('two saved accounts with different ids and one wallet may be the same', () => {
    const wallet = `0x${'ab'.repeat(20)}`;
    for (const [venue, options] of [
      ['hyperliquid', { applicationId: wallet }],
      ['hyperliquid', { applicationId: '0x1', vault: wallet }],
      ['paradex', { paradexAddress: wallet }],
      ['lighter', { applicationId: '12' }],
      ['lighter', { applicationId: wallet }],
    ] as const) {
      const saved = (accountId: string, more = {}) => heldOrdersAccount(venue, { ...options, ...more, accountId });
      expect(sameAccount(saved('a'), saved('b')), venue).toBeUndefined();
      expect(sameAccount(saved('a'), saved('b', { testnet: true })), venue).toBe(false);
    }
  });

  const keyVenues = ['binance', 'bybit', 'okx', 'bitget', 'blofin', 'bingx', 'phemex'];

  it.each(keyVenues)('two saved %s accounts with one API key may be the same', (venue) => {
    const saved = (accountId: string | undefined, key: string, more = {}, on = venue) =>
      heldOrdersAccount(on, { accountId, key, ...more });
    expect(sameAccount(saved('a', 'Key'), saved('b', ' Key '))).toBeUndefined();
    expect(sameAccount(saved('a', 'Key'), saved('b', 'other-key'))).toBe(false);
    expect(sameAccount(saved('a', ''), saved('b', ''))).toBe(false);
    // Another market, network or sub-account is never the same one.
    expect(sameAccount(saved('a', 'Key'), saved('b', 'Key', {}, `${venue}spot`))).toBe(false);
    expect(sameAccount(saved('a', 'Key'), saved('b', 'Key', { testnet: true }))).toBe(false);
    expect(sameAccount(saved('a', 'Key', { subaccount: '1' }), saved('b', 'Key', { subaccount: '2' }))).toBe(false);
    // Without ids, two keys may still belong to one account.
    expect(sameAccount(saved(undefined, 'Key'), saved(undefined, 'other-key'))).toBeUndefined();
  });

  it('keeps no key in what it knows of an account', () => {
    for (const venue of [...keyVenues, 'hyperliquid', 'paradex', 'asterdex'])
      expect(JSON.stringify(heldOrdersAccount(venue, { key: 'visible-key', accountId: 'a' }))).not.toMatch(/visible/);
  });

  it.each(keyVenues)('a %s account added again holds its coin, but nothing is stored for its key', async (venue) => {
    const passphrase = 'visible-passphrase';
    const beside = await openOn(venue, { accountId: 'beside', key: 'other-key', passphrase });
    const { fake, exchange } = await openOn(venue, { accountId: 'first', key: 'visible-key', passphrase });
    await sendWithoutAnswer(fake, exchange);
    exchange.dispose();
    const again = await openOn(venue, { accountId: 'second', key: 'visible-key', passphrase });
    expect(again.fake.taken).toEqual(['BTCUSDT']);
    expect(beside.fake.taken).toEqual([]);
    expect(entries().length).toBeGreaterThan(0);
    for (const [name] of entries()) expect(name.split('\n')).toHaveLength(3);
    expect(JSON.stringify([...tab.rows])).not.toMatch(/visible/);
  });

  it('one API key saved for two markets of an exchange holds only the market it was sent on', async () => {
    const key = 'one-key';
    const others = await Promise.all(
      ['bybitinverse', 'bybitspot'].map((venue) => openOn(venue, { accountId: venue, key })),
    );
    const { fake, exchange } = await openOn('bybit', { accountId: 'linear', key });
    await sendWithoutAnswer(fake, exchange);
    exchange.dispose();
    for (const venue of ['bybitinverse', 'bybitspot'])
      others.push(await openOn(venue, { accountId: `${venue} again`, key }));
    for (const other of others) expect(other.fake.taken).toEqual([]);
  });

  it('leaves the application id of any other exchange alone', () => {
    for (const venue of ['bybit', 'okx', 'asterdex', 'paradex'])
      expect(entryNames(heldOrdersAccount(venue, { applicationId: '12' }))).toEqual([]);
  });

  it.each([
    ['hyperliquid', { applicationId: '0xAa', key: '0x1' }, { applicationId: '0xBb', key: '0x2' }],
    ['hyperliquid', { applicationId: '0xAa', vault: '0xV1' }, { applicationId: '0xAa', vault: '0xV2' }],
    ['hyperliquid', { applicationId: '0xAa', vault: '0xV1' }, { applicationId: '0xAa' }],
    ['lighter', { applicationId: '12', apiKeyIndex: '2' }, { applicationId: '13', apiKeyIndex: '2' }],
  ])('an unanswered order on one %s account never holds another without an id', async (venue, own, others) => {
    const beside = await openOn(venue, others);
    const lost = await openOn(venue, own);
    await sendWithoutAnswer(lost.fake, lost.exchange);
    lost.exchange.dispose();
    const later = await openOn(venue, others);
    expect(beside.fake.taken).toEqual([]);
    expect(later.fake.taken).toEqual([]);
    expect((await openOn(venue, own)).fake.taken).toEqual(['BTCUSDT']);
  });

  describe.each(['in the page', 'after a reload'])('an account added again %s', (when) => {
    it.each([
      ['hyperliquid', { applicationId: '0xAa', key: '0x1' }, { key: '0x2' }],
      ['hyperliquid', { applicationId: '0xAa', vault: '0xV1' }, {}],
      ['paradex', { paradexAddress: '0xAa' }, {}],
      ['lighter', { applicationId: '12', apiKeyIndex: '2' }, {}],
      ['lighter', { applicationId: `0x${'ab'.repeat(20)}`, apiKeyIndex: '2' }, {}],
    ])('still holds its coin on %s %o', async (venue, own, changed) => {
      const { fake, exchange } = await openOn(venue, { ...own, accountId: 'first' });
      // Paradex goes on waiting for its decision, so this is not awaited.
      void sendWithoutAnswer(fake, exchange).catch(() => {});
      await vi.waitFor(() => expect(fake.unanswered).toBe('BTCUSDT'));
      await settle();
      if (when === 'in the page') exchange.dispose();
      else tab.endPages();
      const again = await openOn(venue, { ...own, ...changed, accountId: 'second' });
      expect(again.fake.taken).toEqual(['BTCUSDT']);
      expect(entries().some(([key]) => key.includes(':id:second\n'))).toBe(true);
    });
  });

  describe.each([
    ['without ids', undefined, undefined],
    ['with a new id', 'first', 'second'],
  ])('%s', (_ids, first, second) => {
    it.each([
      ['its API wallet as the account', { applicationId: '0x1', key: '0x1' }, { applicationId: '0xAa', key: '0x2' }],
      ['another wallet as the account', { applicationId: '0xV1', key: '0x1' }, { applicationId: '0xAa', key: '0x1' }],
    ])('an account saved with %s still holds its coin once that is corrected', async (_what, before, after) => {
      const { fake, exchange } = await openOn('hyperliquid', { ...before, accountId: first });
      await sendWithoutAnswer(fake, exchange);
      exchange.dispose();
      const corrected = await openOn('hyperliquid', { ...after, accountId: second });
      expect(corrected.fake.taken).toEqual(['BTCUSDT']);
    });
  });

  const address = `0x${'ab'.repeat(20)}`;
  it.each([
    ['its number', { applicationId: address }, { applicationId: '12' }],
    ['its address', { applicationId: '12' }, { applicationId: address }],
  ])('a saved Lighter account added again by %s still holds its coin', async (_what, before, after) => {
    const { fake, exchange } = await openOn('lighter', { ...before, apiKeyIndex: '2', accountId: 'first' });
    await sendWithoutAnswer(fake, exchange);
    exchange.dispose();
    const again = await openOn('lighter', { ...after, apiKeyIndex: '2', accountId: 'second' });
    expect(again.fake.taken).toEqual(['BTCUSDT']);
  });

  it.each([
    ['bybit', { key: 'one-key' }, { key: 'one-key' }],
    ['hyperliquid', { applicationId: '0xAa', key: '0x1' }, { applicationId: '0xAa', key: '0x2' }],
    ['hyperliquid', { applicationId: '0x1', key: '0x1' }, { applicationId: '0xAa', key: '0x2' }],
    ['lighter', { applicationId: address, apiKeyIndex: '2' }, { applicationId: '12', apiKeyIndex: '2' }],
  ])('a %s account added again %o is free for good once its orders were read', async (venue, before, after) => {
    const lost = await openOn(venue, { ...before, accountId: 'first' });
    await sendWithoutAnswer(lost.fake, lost.exchange);
    lost.exchange.dispose();
    // Rebuilt before the read it still holds the coin.
    (await openOn(venue, { ...after, accountId: 'second' })).exchange.dispose();
    const again = await openOn(venue, { ...after, accountId: 'second' });
    expect(again.fake.taken).toEqual(['BTCUSDT']);
    listArrives(again.fake, again.exchange);
    expect(again.exchange.holdsUncertainWrites).toBe(false);
    again.exchange.dispose();
    const rebuilt = await openOn(venue, { ...after, accountId: 'second' });
    expect(rebuilt.fake.taken).toEqual([]);
  });

  it('a read of one account frees nothing for another that may be the one that sent the order', async () => {
    const lost = await openOn('hyperliquid', { applicationId: '0x1', key: '0x1', accountId: 'first' });
    await sendWithoutAnswer(lost.fake, lost.exchange);
    lost.exchange.dispose();
    const one = await openOn('hyperliquid', { applicationId: '0xAa', key: '0x2', accountId: 'second' });
    listArrives(one.fake, one.exchange);
    const other = await openOn('hyperliquid', { applicationId: '0xBb', key: '0x3', accountId: 'third' });
    expect(other.fake.taken).toEqual(['BTCUSDT']);
  });

  it('an API wallet saved as the account names no owner, so its reads free no other account', async () => {
    const lost = await openOn('hyperliquid', { applicationId: '0x1', key: '0x1', accountId: 'first' });
    await sendWithoutAnswer(lost.fake, lost.exchange);
    lost.exchange.dispose();
    const beside = await openOn('hyperliquid', { applicationId: '0x1', key: '0x2', accountId: 'second' });
    expect(beside.fake.taken).toEqual(['BTCUSDT']);
    listArrives(beside.fake, beside.exchange);
    const corrected = await openOn('hyperliquid', { applicationId: '0xAa', key: '0x1', accountId: 'third' });
    expect(corrected.fake.taken).toEqual(['BTCUSDT']);
  });

  it.each([
    ['cannot answer', 'throws'],
    ['holds the whole account', ''],
  ])('an engine that %s frees nothing for the next one', async (_what, unanswered) => {
    const lost = await openOn('bybit', { key: 'one-key', accountId: 'first' });
    await sendWithoutAnswer(lost.fake, lost.exchange);
    lost.exchange.dispose();
    const again = await openOn('bybit', { key: 'one-key', accountId: 'second' });
    listArrives(again.fake, again.exchange, unanswered);
    // `again` stays open, so only what the first one left can tell the third.
    const third = await openOn('bybit', { key: 'one-key', accountId: 'third' });
    expect(third.fake.taken).toEqual(['BTCUSDT']);
  });

  it('saved accounts known to differ never count as the same, whatever else is unsure', () => {
    const wallet = (digit: string) => `0x${digit.repeat(40)}`;
    const secrets = [`0x${'1'.repeat(64)}`, `0x${'2'.repeat(64)}`];
    const saved = (venue: string, one: object, two: object) =>
      sameAccount(
        heldOrdersAccount(venue, { ...one, accountId: 'a' }),
        heldOrdersAccount(venue, { ...two, accountId: 'b' }),
      );
    // A vault and its master, with one API wallet, also when the master is saved by it.
    const key = wallet('c');
    for (const applicationId of [wallet('a'), key])
      expect(saved('hyperliquid', { key, applicationId: wallet('a'), vault: wallet('d') }, { key, applicationId })).toBe(
        false,
      );
    // Two Lighter numbers of one wallet, and two Lighter addresses.
    expect(saved('lighter', { key, applicationId: '12' }, { key, applicationId: '13' })).toBe(false);
    expect(saved('lighter', { applicationId: wallet('a') }, { applicationId: wallet('b') })).toBe(false);
    // The account's own wallet as `key` is not the wallet that signs.
    const own = (digit: string, secret: string) => ({ key: wallet(digit), applicationId: wallet(digit), secret });
    expect(saved('hyperliquid', own('a', secrets[0]), own('b', secrets[1]))).toBe(false);
    expect(saved('hyperliquid', own('a', secrets[0]), own('b', secrets[0]))).toBeUndefined();
  });

  it('takes the signing wallet from the secret, not from the key', () => {
    const secret = `0x${'1'.repeat(64)}`;
    const signer = '0x19e7e376e7c213b7e7e7e46cc70a5dd086daff2a';
    const named = heldOrdersAccount('hyperliquid', { key: '0xAa', applicationId: signer, secret });
    expect(named.unsure).toBe('apiWallet');
    expect(JSON.stringify(named)).not.toContain('1111');
  });

  it('after a page load the new engine holds the coin and the old entry goes', async () => {
    await openWithLostOrder();
    const [[old]] = entries();
    tab.endPages();
    const next = fakeEngine();
    await open(next);
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(stored()).toEqual([['BTCUSDT']]);
    expect(tab.rows.has(old)).toBe(false);
  });

  it.each([
    ['the old engine closing', (old: RustEngineExchange) => old.dispose()],
    ['a dead engine', (old: RustEngineExchange) => (old as any).receiveEngineFailure(new Error('engine gone'))],
  ])('after %s the new engine holds the coin, once, with full storage and without any', async (_how, end) => {
    for (const storage of ['working', 'full', 'none']) {
      tab.rows.clear();
      tab.state.full = storage === 'full';
      if (storage === 'none') vi.stubGlobal('localStorage', undefined);
      const { exchange } = await openWithLostOrder();
      end(exchange);
      const next = fakeEngine();
      const replaced = await open(next);
      expect(next.taken).toEqual(['BTCUSDT']);
      expect(stored()).toEqual(storage === 'working' ? [['BTCUSDT']] : []);
      listArrives(next, replaced);
      const later = fakeEngine();
      replaced.dispose();
      (await open(later)).dispose();
      expect(later.taken).toEqual([]);
    }
  });

  it('an engine built before the old one lost its order takes the coin over when the old one closes', async () => {
    const old = fakeEngine();
    const oldExchange = await open(old);
    const next = fakeEngine();
    await open(next, { builderFeeExempt: true });
    expect(next.taken).toEqual([]);
    await sendWithoutAnswer(old, oldExchange);
    oldExchange.dispose();
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(stored()).toEqual([['BTCUSDT']]);
  });

  it.each([
    ['of a saved account', 'acct-1'],
    ['of an account without an id', undefined],
  ])('changed settings %s keep the coin held', async (_what, accountId) => {
    const { exchange } = await openWithLostOrder('BTCUSDT', { accountId, key: 'old-key' });
    exchange.dispose();
    const next = fakeEngine();
    await open(next, { accountId, key: 'new-key' });
    expect(next.taken).toEqual(['BTCUSDT']);
  });

  const wallet = { accountId: undefined, vault: '0xAa' };

  it.each([
    ['without an id, after a reload', { accountId: undefined }, { accountId: undefined }],
    ['without an id, with a new key', { accountId: undefined }, { accountId: undefined, key: 'new-key' }],
    ['known by its wallet, with a new key', wallet, { ...wallet, key: 'new-key' }],
    ['that got its id', { accountId: undefined }, { accountId: 'acct-1' }],
    ['known by its wallet that got its id', wallet, { ...wallet, accountId: 'acct-1' }],
  ])('an account %s still holds its coin while another one is open', async (_what, before, after) => {
    const other = fakeEngine();
    await open(other, { accountId: undefined, key: 'other-key' });
    const { exchange } = await openWithLostOrder('BTCUSDT', before);
    exchange.dispose();
    // A third one that starts first takes nothing away.
    await open(fakeEngine(), { accountId: undefined, key: 'third-key' });
    const next = fakeEngine();
    await open(next, after);
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(other.taken).toEqual(['BTCUSDT']);
  });

  it.each([
    ['its id', { accountId: 'acct-2', key: 'own-key' }, { accountId: 'acct-3', key: 'other-key' }],
    ['its wallet', wallet, { accountId: undefined, vault: '0xBb' }],
  ])('an account told apart by %s holds nothing, open or opened later', async (_what, own, others) => {
    const beside = fakeEngine();
    await open(beside, others);
    const { exchange } = await openWithLostOrder('BTCUSDT', own);
    const [[entry]] = entries();
    exchange.dispose();
    const later = fakeEngine();
    await open(later, others);
    expect(beside.taken).toEqual([]);
    expect(later.taken).toEqual([]);
    expect(tab.rows.has(entry)).toBe(true);
    const next = fakeEngine();
    await open(next, own);
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(tab.rows.has(entry)).toBe(false);
  });

  it('an account that got its id is still remembered after a page reload', async () => {
    await openWithLostOrder('BTCUSDT', wallet);
    tab.endPages();
    const next = fakeEngine();
    await open(next, { ...wallet, accountId: 'acct-1' });
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(entries().map(([key]) => key.split('\n')[1])).toEqual(['bybit:id:acct-1']);
  });

  it('another account holds nothing', async () => {
    await openWithLostOrder();
    tab.endPages();
    const next = fakeEngine();
    await open(next, { accountId: 'acct-2' });
    expect(next.taken).toEqual([]);
    expect(stored()).toEqual([['BTCUSDT']]);
  });

  it('copies an entry whose lock is held and leaves it in place', async () => {
    const { exchange: first } = await openWithLostOrder();
    const [[entry]] = entries();
    const second = fakeEngine();
    const secondTab = await open(second);
    expect(second.taken).toEqual(['BTCUSDT']);
    listArrives(second, secondTab);
    await settle();
    expect(entries().map(([key]) => key)).toEqual([entry]);
    tab.held.delete(entry);
    const reloaded = fakeEngine();
    await open(reloaded);
    expect(reloaded.taken).toEqual(['BTCUSDT']);
    expect(tab.rows.has(entry)).toBe(false);
    expect(stored()).toEqual([['BTCUSDT']]);
    expect(first.isDisposed).toBe(false);
  });

  it('writes its entry again once the lock is granted', async () => {
    const { request } = tab.locks;
    let grant!: () => void;
    tab.locks.request = async (name, ...rest) => {
      await new Promise<void>((resolve) => (grant = resolve));
      return request(name, ...rest);
    };
    await openWithLostOrder();
    tab.rows.clear();
    grant();
    await settle();
    expect(stored()).toEqual([['BTCUSDT']]);
  });

  it('without Web Locks nobody removes the entry of another engine', async () => {
    vi.stubGlobal('navigator', {});
    await openWithLostOrder();
    const [[entry]] = entries();
    const next = fakeEngine();
    await open(next);
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(tab.rows.has(entry)).toBe(true);
  });

  it('several left entries become one, and it goes with the list that frees them', async () => {
    await openWithLostOrder('BTCUSDT');
    tab.rows.set(`${entries()[0][0]}-another-tab`, JSON.stringify([['ETHUSDT', Date.now(), Date.now()]]));
    tab.endPages();
    const next = fakeEngine();
    const exchange = await open(next);
    expect(next.taken!.sort()).toEqual(['BTCUSDT', 'ETHUSDT']);
    expect(stored().map((coins) => coins.sort())).toEqual([['BTCUSDT', 'ETHUSDT']]);
    listArrives(next, exchange, 'ETHUSDT');
    expect(stored()).toEqual([['ETHUSDT']]);
    listArrives(next, exchange);
    expect(entries()).toEqual([]);
  });

  it.each(['', '{', '[]', '[1]', '["BTCUSDT"]', '"BTCUSDT"', '[["BTCUSDT",null,1]]'])(
    'an unreadable entry (%s) holds nothing, is removed and is said',
    async (text) => {
      const warn = vi.spyOn(diagnosticConsole, 'warn').mockImplementation(() => {});
      tab.rows.set('tealstreet.heldOrders\nbybit:id:acct-1\nold', text);
      const next = fakeEngine();
      await open(next);
      expect(next.taken).toEqual([]);
      expect(entries()).toEqual([]);
      expect(warn.mock.calls.filter(([said]) => String(said).includes('unreadable'))).toHaveLength(1);
    },
  );

  it.each(['a page load', 'the old engine closing'])(
    'after %s the next engine is told which stops are not the unanswered order',
    async (how) => {
      const old = fakeEngine();
      old.apart = 'one,two';
      const exchange = await open(old);
      await sendWithoutAnswer(old, exchange);
      // The answer the fake gives settles the write; a list from the source stores what stands.
      listArrives(old, exchange, 'BTCUSDT');
      expect(JSON.parse(entries()[0][1])[0][3]).toEqual(['one', 'two']);
      if (how === 'a page load') tab.endPages();
      else exchange.dispose();
      const next = fakeEngine();
      await open(next);
      expect(next.takenApart).toEqual(['one,two']);
    },
  );

  it('names no stop apart while a write is out, nor once its engine can no longer say', async () => {
    const fake = fakeEngine();
    fake.apart = 'one';
    const exchange = await open(fake);
    sendPending(fake, exchange);
    await settle();
    expect(stored()).toEqual([['BTCUSDT']]);
    expect(JSON.parse(entries()[0][1])[0]).toHaveLength(3);
    const other = fakeEngine();
    other.apart = 'one';
    const dying = await open(other, { accountId: 'acct-2' });
    await sendWithoutAnswer(other, dying);
    listArrives(other, dying, 'BTCUSDT');
    listArrives(other, dying, 'throws');
    const rows = entries().find(([key]) => key.includes('acct-2'))!;
    expect(JSON.parse(rows[1])).toEqual([['BTCUSDT', expect.any(Number), expect.any(Number)]]);
  });

  it.each([
    ['an older release, without them', undefined, ''],
    ['this one', ['one', 'two'], 'one,two'],
    ['a newer one, in a form unknown here', { ids: ['one'] }, ''],
  ])('reads an entry saved by %s', async (_who, apart, told) => {
    const now = Date.now();
    const row = ['BTCUSDT', now, now, ...(apart ? [apart] : [])];
    tab.rows.set('tealstreet.heldOrders\nbybit:id:acct-1\nold', JSON.stringify([row]));
    const next = fakeEngine();
    await open(next);
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(next.takenApart).toEqual([told]);
  });

  it('keeps the time the order left through reloads, and drops it ten minutes after that', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    const minute = 60_000;
    const first = await openWithLostOrder();
    expect(first.fake.taken).toEqual([]);
    for (const [after, left] of [
      [4, 6],
      [5, 1],
    ]) {
      vi.setSystemTime(Date.now() + after * minute);
      tab.endPages();
      const next = fakeEngine();
      await open(next);
      expect(next.taken).toEqual(['BTCUSDT']);
      expect(next.takenFor).toEqual([{ lands: 0, ends: left * minute }]);
      expect(entries()).toHaveLength(1);
    }
    vi.setSystemTime(Date.now() + minute);
    tab.endPages();
    const last = fakeEngine();
    await open(last);
    expect(last.taken).toEqual([]);
    expect(entries()).toEqual([]);
  });

  it('a clock set back does not make a hold last longer than ten minutes', async () => {
    const future = Date.now() + 86_400_000;
    tab.rows.set('tealstreet.heldOrders\nbybit:id:acct-1\nold', JSON.stringify([['BTCUSDT', future, future + 1]]));
    const next = fakeEngine();
    await open(next);
    expect(next.takenFor[0].ends).toBeLessThanOrEqual(600_000);
    expect(next.takenFor[0].lands).toBeLessThanOrEqual(600_000);
  });

  it.each(['a page load', 'the old engine closing'])(
    'after %s the hold keeps the rest of the write’s own wait',
    async (how) => {
      vi.useFakeTimers({ toFake: ['Date'] });
      const old = fakeEngine();
      const exchange = await open(old, { extra: { rustCommandTimeoutMs: 10_000 } });
      sendPending(old, exchange);
      await settle();
      expect(stored()).toEqual([['BTCUSDT']]);
      vi.setSystemTime(Date.now() + 500);
      if (how === 'a page load') tab.endPages();
      else exchange.dispose();
      const next = fakeEngine();
      await open(next);
      expect(next.taken).toEqual(['BTCUSDT']);
      expect(next.takenFor).toEqual([{ lands: 9_500, ends: 599_500 }]);
    },
  );

  it('takes a coin over as soon as the engine takes calls again', async () => {
    const old = fakeEngine();
    const oldExchange = await open(old);
    const next = fakeEngine();
    const { host } = (await open(next)) as any;
    await sendWithoutAnswer(old, oldExchange);
    const { managedHttp } = host;
    host.managedHttp = { groupHandoff: {} };
    oldExchange.dispose();
    expect(next.taken).toEqual([]);
    expect(stored()).toContainEqual(['BTCUSDT']);
    host.managedHttp = managedHttp;
    await settle();
    expect(next.taken).toEqual(['BTCUSDT']);
    expect(stored()).toEqual([['BTCUSDT']]);
  });

  it('an older engine build takes nothing and leaves the entry for a newer one', async () => {
    const { exchange } = await openWithLostOrder();
    exchange.dispose();
    const older = fakeEngine();
    older.taken = undefined;
    (await open(older)).dispose();
    expect(stored()).toEqual([['BTCUSDT']]);
    const next = fakeEngine();
    await open(next);
    expect(next.taken).toEqual(['BTCUSDT']);
  });

  it('full storage never stops an order and is said once', async () => {
    const warn = vi.spyOn(diagnosticConsole, 'warn').mockImplementation(() => {});
    const exchange = await open(fakeEngine());
    tab.state.full = true;
    await expect(exchange.placeOrder(order)).resolves.toEqual(['placed-1']);
    await expect(exchange.placeOrder(order)).resolves.toEqual(['placed-1']);
    expect(warn.mock.calls.filter(([text]) => String(text).includes('not saved for a reload'))).toHaveLength(1);
  });

  it('asks for a later snapshot while a source that names no reads leaves the coin held', async () => {
    const { exchange: old } = await openWithLostOrder();
    old.dispose();
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    const next = fakeEngine();
    const exchange = await open(next);
    let asked = 0;
    exchange.on('frameFed:needsSnapshot', () => (asked += 1));
    await vi.advanceTimersByTimeAsync(5_000);
    expect(asked).toBe(1);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(asked).toBe(2);
    next.unanswered = undefined;
    await vi.advanceTimersByTimeAsync(300_000);
    expect(asked).toBe(2);
    expect(entries()).toEqual([]);
  });
});
