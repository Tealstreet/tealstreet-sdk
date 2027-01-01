import { afterEach, expect, it, vi } from 'vitest';

import { CAPABILITY_METHODS, WORKER_FORWARDED_METHODS } from '../../exchanges/base';
import {
  RustEngineExchange,
  setWasmEngineLoader,
  WORKER_MIRROR_UNSUPPORTED_METHODS,
} from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { CallMethodHandler } from '../../webworker/handlers/CallMethodHandler';
import { nativeFixture } from '../cutover/nativeFixture';
import { engineCapabilities } from '../fixtures/engineCapabilities';

vi.mock('../../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('../reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../../exchanges/rust/betaVenues')>());
});

/**
 * The web's main-thread exchange is a keyless worker mirror (`workerMirror`).
 * A method that needs the engine or the key and runs there throws
 * "engine is not started" (setLeverage from a custom module or the agent,
 * 2026-10-30). Every public method is classified here, so the compiler
 * refuses a new one until someone decides where it runs.
 */
type PublicMethod = {
  [K in keyof RustEngineExchange]-?: NonNullable<RustEngineExchange[K]> extends (...args: never[]) => unknown
    ? K
    : never;
}[keyof RustEngineExchange];

/**
 * `worker`: needs the engine, so a mirror forwards it. `mirror`: correct locally.
 * `unsupported`: refused by name on a mirror (or absent there). `writer`: a write,
 * moving to the main-thread writer engine (19pt8s), which tightens these.
 */
const ROUTE: Record<PublicMethod, 'worker' | 'mirror' | 'unsupported' | 'writer'> = {
  // Writes.
  placeOrder: 'writer',
  placeOrders: 'writer',
  placeOrderWithClientOrderId: 'writer',
  updateOrder: 'writer',
  cancelOrders: 'writer',
  cancelSymbolOrders: 'writer',
  cancelAllOrders: 'writer',
  nuke: 'writer',
  nukePositions: 'writer',
  nukeOrders: 'writer',
  setLeverage: 'writer',
  setAllLeverage: 'writer',
  changeMarginType: 'writer',
  changePositionMode: 'writer',
  changeStpMode: 'writer',
  scheduleCancel: 'writer',
  changeAccountTier: 'writer',
  filledPartsDue: 'writer', // a read, answered by the engine that sends the covers
  coverFilledPart: 'writer',
  // Engine and account reads.
  refreshMarkets: 'worker',
  updateSymbolMetadata: 'worker',
  findOrderByClientOrderId: 'worker',
  getAccount: 'worker',
  fetchOrders: 'worker',
  fetchPositions: 'worker',
  readPositions: 'worker',
  fetchBalance: 'worker',
  fetchPositionMode: 'worker',
  fetchStpMode: 'worker',
  fetchLeverageForSymbol: 'worker',
  resolveLeverageContext: 'worker',
  fetchSymbolMaxLeverage: 'worker',
  fetchAccountTier: 'worker',
  fetchOrderBook: 'worker',
  fetchOptionChain: 'worker',
  fetchOptionChains: 'worker',
  fetchAccountGreeks: 'worker',
  fetchPublicTrades: 'worker',
  fetchOHLCV: 'worker',
  fetchHistoricalFills: 'worker',
  fetchHistoricalOrders: 'worker',
  fetchIncomeHistory: 'worker',
  fetchIncomeHistoryRange: 'worker',
  fetchClosedPositions: 'worker',
  fetchClosedPnl: 'worker',
  fetchHistoricalPositions: 'worker',
  fetchEngineCapabilities: 'worker',
  loadCapabilities: 'worker',
  // Mirror-local by design.
  fetchMarkets: 'mirror', // warm start: answered from the worker's frames, never a local engine
  fetchTickers: 'mirror', // as fetchMarkets
  start: 'mirror', // a mirror never starts an engine
  signHttpRequest: 'mirror', // hosted signing runs on the browser's own signing host
  signWsAuth: 'mirror',
  signJoinProof: 'mirror',
  onFrame: 'mirror',
  applyWorkerFrame: 'mirror',
  // Unsupported on a mirror.
  validateAccount: 'unsupported', // the add-key flow validates a fresh, non-mirror instance
  fetchEngineSnapshot: 'unsupported', // the worker's own recovery snapshot
  snapshotFrame: 'unsupported',
  fetchFillsForOrderIds: 'unsupported', // serves the worker's chasers; absent on a mirror
  snapshotOrderBook: 'mirror', // the mirror's own frame-applied books
  syncAccountState: 'mirror', // a no-op on a mirror: worker frames keep its store current
  getHealth: 'mirror',
  engineTime: 'mirror',
  dispose: 'mirror',
  disablePublicWebsockets: 'mirror',
  observePublicFeed: 'mirror',
  syncSocketHealthToStore: 'mirror',
  recordAuthFailure: 'mirror',
  recordAuthSuccess: 'mirror',
  listenOrderBook: 'mirror', // subscriptions travel through the worker's own ops
  listenOrderBookForFeed: 'mirror',
  listenOHLCV: 'mirror',
  listenOHLCVForFeed: 'mirror',
  // A mirror holds no candle demand, so a repair there is a no-op.
  repairOHLCV: 'mirror',
  listenOHLCVs: 'mirror',
  listenOrderBookWebworker: 'mirror',
  listenOHLCVWebworker: 'mirror',
  // FrameStore, formatting and event plumbing.
  mintClientOrderId: 'mirror',
  deriveAlgoOrdersFromNormalOrdersOpts: 'mirror',
  getOrFetchPositionsForSymbol: 'mirror',
  fetchAndSetOrders: 'mirror', // writes the store from a forwarded fetchOrders
  fetchAndSetPrivateSnapshot: 'mirror', // as fetchAndSetOrders
  removeOrders: 'mirror',
  updatePositionsInWebworker: 'mirror',
  fetchLastLogsFromWebsockets: 'mirror',
  getActiveTickerSymbols: 'mirror',
  setActiveTickerSymbols: 'mirror',
  setOptionInterest: 'mirror',
  getOptionInterest: 'mirror',
  setTickerInterest: 'mirror',
  getTickerInterest: 'mirror',
  isTickerStale: 'mirror',
  fetchTicker: 'mirror', // the stored row while it is live, else the worker's read
  setBuilderFeeBps: 'mirror',
  setTickerReceipts: 'mirror',
  getTickerReceipts: 'mirror',
  getAllSockets: 'mirror',
  getPublicSockets: 'mirror',
  getPrivateSockets: 'mirror',
  reconnect: 'mirror',
  recoverAfterOffline: 'mirror',
  setOnlineStatus: 'mirror',
  emitAndLogError: 'mirror',
  emitWsReconnected: 'mirror',
  log: 'mirror',
  on: 'mirror',
  once: 'mirror',
  off: 'mirror',
  callMethodInWorker: 'mirror',
  afterMethodCalledInWorker: 'mirror',
  adaptExternalMarkets: 'mirror',
  noteHttpResponse: 'mirror',
  onWSPublicClose: 'mirror',
  // Main's own (none on a mirror); a frame-fed nuke asks the data source's.
  stopAccountAlgos: 'mirror',
  // The worker's own handlers call these on the engine they own; a mirror has none.
  startAlgos: 'mirror',
  sliceMinimum: 'mirror', // the page's own engine or nothing; the worker's TWAP gate reads its own
  setTwapOwnerProvider: 'mirror',
  algoOp: 'mirror',
  routeAlgoOp: 'mirror',
  refreshAccountSettings: 'worker',
  refreshAccountOrders: 'worker',
  requestOrdersRead: 'worker',
  fetchUnconfirmedOrders: 'worker',
  stopAcceptingNewOrders: 'worker', // the worker's engine sends the writes, so its admission closes
  ingestSourceFrame: 'mirror',
  setWorkerOwner: 'mirror',
  setAccountDataSource: 'mirror',
  finishWrite: 'mirror',
  rememberSeenEndsFor: 'mirror',
};

/** Each must reach the worker by name here (a swallowed local failure would otherwise pass). */
const FORWARDED_WHOLE = new Set<string>([
  ...WORKER_FORWARDED_METHODS,
  // forwardToWorker's native account reads and Rust-only reads.
  'fetchOrders',
  'fetchPositions',
  'fetchBalance',
  'fetchPositionMode',
  'fetchStpMode',
  'changeStpMode',
  'filledPartsDue',
  'coverFilledPart',
  'fetchOrderBook',
  'fetchClosedPnl',
  // Answer from rails when they can; this record makes them read the venue, through the worker.
  'fetchLeverageForSymbol',
  'fetchSymbolMaxLeverage',
  'stopAcceptingNewOrders',
]);

let mirror: RustEngineExchange | undefined;
afterEach(() => {
  mirror?.dispose();
  mirror = undefined;
});

it.each(
  Object.entries(ROUTE)
    .filter(([, route]) => route === 'worker')
    .map(([method]) => method),
)('a mirror forwards %s to the worker and never runs an engine for it', async (method) => {
  const loader = vi.fn(() => new Promise<never>(() => {}));
  setWasmEngineLoader(loader);
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      { loaded: { ...store.loaded, markets: true } },
      store.markets.map((row) => row.symbol),
    ),
  );
  mirror = new RustEngineExchange('lighter', { key: '', secret: '', workerMirror: true }, store);
  // The worker's record, with the venue-read leverage paths, as a running mirror adopts it.
  const record = JSON.parse(
    engineCapabilities('lighter', {
      leverageQuery: 'onReadAndMetadata',
      maxLeverage: 'rails',
      orderBookQuery: true,
      options: true,
      stpControls: true,
      positionHistory: 'bybit',
      closedPositions: true,
      closedPositionFormat: 'bybit',
    }),
  );
  let calls: string[] = [];
  mirror.on('callMethod', (event: { requestId: string; method: string }) => {
    calls.push(event.method);
    const result = event.method === 'fetchEngineCapabilities' ? record : [];
    mirror!.emitter.emit('callMethod:done', { requestId: event.requestId, success: true, result });
  });
  if (method !== 'loadCapabilities' && method !== 'fetchEngineCapabilities') {
    await mirror.loadCapabilities();
    calls = [];
  }
  const call = (mirror as unknown as Record<string, unknown>)[method];
  if (typeof call !== 'function') return; // capability-defined and absent on this venue
  const capability = Object.entries(CAPABILITY_METHODS).find(([, name]) => name === method)?.[0];
  if (capability && !mirror.capabilities[capability as keyof typeof mirror.capabilities]) {
    // The venue lacks the axis: its fallback answers or refuses locally, with no engine.
    await Promise.resolve()
      .then(() => (call as () => Promise<unknown>)())
      .catch(() => undefined);
    expect(loader).not.toHaveBeenCalled();
    return;
  }
  const outcome = await Promise.resolve()
    .then(() => (call as (...args: unknown[]) => unknown)({ symbol: 'BTCUSDT' }, 1))
    .then(
      () => 'resolved',
      (error: unknown) => String((error as Error)?.message ?? error),
    );
  // Forwarded, or answered (or refused by name) from the worker's record; never a local engine.
  expect(outcome).not.toMatch(/not started/);
  if (FORWARDED_WHOLE.has(method)) expect(calls).toContain(method);
  expect(loader).not.toHaveBeenCalled();
  expect(mirror.hasStarted).toBe(false);
});

const mirrorFor = (name: 'lighter' | 'bybit') => {
  setWasmEngineLoader(vi.fn(() => new Promise<never>(() => {})));
  return new RustEngineExchange(name, { key: '', secret: '', workerMirror: true }, new FrameStore());
};

it('refuses each unsupported method by name instead of "engine is not started"', () => {
  mirror = mirrorFor('bybit');
  const refused = Object.entries(ROUTE)
    .filter(([, route]) => route === 'unsupported')
    .map(([method]) => method)
    .filter((method) => method !== 'fetchFillsForOrderIds');
  expect(refused.sort()).toEqual([...WORKER_MIRROR_UNSUPPORTED_METHODS].sort());
  for (const method of WORKER_MIRROR_UNSUPPORTED_METHODS) {
    expect(() => (mirror as unknown as Record<string, () => unknown>)[method]()).toThrow(
      expect.objectContaining({
        kind: 'unsupported',
        outcome: 'notSent',
        message: `${method} is not available on the main-thread exchange: it runs in the account's worker`,
      }),
    );
  }
  expect(mirror.fetchFillsForOrderIds).toBeUndefined();
});

// Account shutdown on a page mirror must close the engine that sends its writes, not only the page.
it('closes order admission on the worker engine when a mirror stops accepting orders', async () => {
  mirror = mirrorFor('bybit');
  const worker = new RustEngineExchange('bybit', { key: '', secret: '' }, new FrameStore());
  const handler = new CallMethodHandler(
    'account',
    'bybit',
    worker as never,
    { postMessage: (message: { op: string; data: unknown }) => mirror!.emitter.emit(message.op, message.data) } as never,
    {} as never,
    {} as never,
  );
  const calls: string[] = [];
  mirror.on('callMethod', (data: { method: string }) => {
    calls.push(data.method);
    void handler.handle({ op: 'callMethod', data } as never);
  });
  const shuttingDown = { outcome: 'notSent', message: 'bybit account is shutting down; no order was sent.' };
  const order = { symbol: 'BTCUSDT', side: 'buy', type: 'market', amount: 1 } as never;
  try {
    await mirror.stopAcceptingNewOrders();
    expect(calls).toEqual(['stopAcceptingNewOrders']);
    await expect(worker.placeOrders([order])).rejects.toMatchObject(shuttingDown);
    // The page refuses it too (here before its own engine loads) and never forwards it.
    await expect(mirror.placeOrders([order])).rejects.toMatchObject({ outcome: 'notSent' });
    expect(calls).toEqual(['stopAcceptingNewOrders']);
  } finally {
    worker.dispose();
  }
});

it('keeps unsupported methods working on an exchange that owns its engine', () => {
  setWasmEngineLoader(vi.fn(() => new Promise<never>(() => {})));
  mirror = new RustEngineExchange('bybit', { key: '', secret: '' }, new FrameStore());
  expect(() => mirror!.snapshotFrame()).not.toThrow();
});

// A never-ready page engine is rebuilt on reload only while none of its writes is unsettled.
it('counts waiting page writes as unsettled until each local startup deadline', async () => {
  vi.useFakeTimers();
  try {
    setWasmEngineLoader(() => new Promise<never>(() => {}));
    mirror = new RustEngineExchange(
      'bybit',
      { key: 'fake-key', secret: 'fake-secret', workerMirror: true },
      new FrameStore(),
    );
    const rpc = vi.fn();
    mirror.on('callMethod', rpc);
    const first = mirror.cancelOrders([{ id: 'a', symbol: 'BTCUSDT' } as never]).catch((error: unknown) => error);
    await vi.advanceTimersByTimeAsync(1_000);
    const second = mirror.cancelOrders([{ id: 'b', symbol: 'BTCUSDT' } as never]).catch((error: unknown) => error);
    expect(mirror.hasUnsettledWrites).toBe(true);
    await vi.advanceTimersByTimeAsync(29_000);
    expect(await first).toMatchObject({ outcome: 'notSent' });
    expect(mirror.hasUnsettledWrites).toBe(true);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(await second).toMatchObject({ outcome: 'notSent' });
    expect(mirror.hasUnsettledWrites).toBe(false);
    expect(rpc).not.toHaveBeenCalled();
  } finally {
    vi.useRealTimers();
  }
});

// 19pt8s: sending the ask cleared the fence, though the hold lifts only when the source's orders return.
it('keeps a source orders read unsettled past its answer, with its cancel checks', async () => {
  mirror = mirrorFor('bybit');
  const asks: string[] = [];
  mirror.on('callMethod', (event: { requestId: string; method: string }) => {
    if (event.method === 'refreshAccountOrders') asks.push(event.requestId);
    else mirror!.emitter.emit('callMethod:done', { requestId: event.requestId, success: true, result: [] });
  });
  const internals = mirror as unknown as {
    sourceCancelChecks: { id: string; symbol: string }[];
    refreshSourceOrders: (symbols?: string[]) => void;
  };
  internals.sourceCancelChecks.push({ id: 'a', symbol: 'BTCUSDT' });
  expect(mirror.hasUnsettledWrites).toBe(true);
  internals.refreshSourceOrders(['BTCUSDT']);
  await vi.waitFor(() => expect(asks).toHaveLength(1));
  expect(internals.sourceCancelChecks).toEqual([]);
  expect(mirror.hasUnsettledWrites).toBe(true);
  mirror.emitter.emit('callMethod:done', { requestId: asks[0], success: true, result: undefined });
  // The source answers on dispatch: its orders are still to come in a frame.
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(mirror.hasUnsettledWrites).toBe(true);
});
