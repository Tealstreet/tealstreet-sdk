// TEAL-429: option tickers stream only for what is held, worked or on screen.
// TEAL-943: so does every other ticker, once the host names what it reads.
// @vitest-environment node
import type { Transport, WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';
import type { Market } from '../../types';

import { MessageChannel } from 'node:worker_threads';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { nativeTransport } from '@tealstreet/safe-cex-wasm/host';
import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { rustPublicFeedIdentity, RustPublicFeedProvider } from '../../exchanges/rust/publicFeed';
import {
  OPTION_VIEW_WINDOW,
  RustEngineExchange,
  setRustEngineTransport,
  setWasmEngineLoader,
} from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { consumerFrame } from '../cutover/consumerFrame';
import { nativeFixture, nativeStoreFrame } from '../cutover/nativeFixture';
import { engineCapabilities } from '../fixtures/engineCapabilities';
import { installNativeStartupFrames } from './rust.native-startup.fixtures';

vi.mock('../../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('../reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../../exchanges/rust/betaVenues')>());
});

const CALL = 'BTC-25DEC26-100000-C-USDT';
const PUT = 'BTC-25DEC26-90000-P-USDT';
const accounts: RustEngineExchange[] = [];
const cleanups: Array<() => void> = [];

afterEach(() => {
  accounts.splice(0).forEach((exchange) => exchange.dispose());
  while (cleanups.length) cleanups.pop()!();
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport(nativeTransport);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/** A started engine, Bybit unless named, whose ticker commands are recorded. */
async function started(
  before: (exchange: RustEngineExchange) => void = () => {},
  venue: ConstructorParameters<typeof RustEngineExchange>[0] = 'bybit',
) {
  vi.useFakeTimers();
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const tickerSymbols: string[][] = [];
  const interests: Array<string[] | { all: string[] }> = [];
  const commands: Array<{ op: string; symbol?: string }> = [];
  const receipts: string[][] = [];
  const idle = () => '[]';
  const native: WasmEngineLike = {
    capabilities: () => engineCapabilities(venue),
    start: idle,
    wsOpen: idle,
    wsClose: idle,
    wsRouteExhausted: idle,
    httpStart: idle,
    httpChunk: idle,
    httpEnd: idle,
    httpFailed: idle,
    timer: idle,
    wsMessage: idle,
    command(json) {
      const command = JSON.parse(json);
      commands.push(command);
      if (command.op === 'setTickerSymbols') tickerSymbols.push(command.symbols);
      if (command.op === 'setTickerInterest') interests.push(command.all ? { all: command.symbols } : command.symbols);
      if (command.op === 'setTickerReceipts') receipts.push(command.symbols);
      return command.command === undefined
        ? '[]'
        : JSON.stringify([{ op: 'done', command: command.command, result: '[]' }]);
    },
    takeFrame: () => undefined,
    snapshotFrame: () => new Uint8Array(consumerFrame({ markets: [], tickers: [] })),
  };
  const store = new FrameStore();
  installNativeStartupFrames(native, store, () => ({
    loaded: { markets: true, tickers: true, balance: true, orders: true, positions: true },
  }));
  setWasmEngineLoader(async () => ({
    WasmEngine: function () {
      return native;
    } as unknown as WasmEngineModule['WasmEngine'],
  }));
  setRustEngineTransport(() => ({
    now: Date.now,
    connect: () => ({ send() {}, close() {} }),
    request: async () => {
      throw new Error('no HTTP in this fixture');
    },
    setTimeout,
    clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
  }));
  const exchange = new RustEngineExchange(
    venue,
    { key: '', secret: '', publicDataOnly: true, enableOptionMarkets: true, tuning: { consoleLogging: false } },
    store,
  );
  accounts.push(exchange);
  before(exchange);
  const startup = exchange.start();
  await vi.advanceTimersByTimeAsync(250);
  await startup;
  tickerSymbols.length = 0;
  const sent = async () => {
    await vi.advanceTimersByTimeAsync(0);
    return tickerSymbols.at(-1);
  };
  const named = async () => {
    await vi.advanceTimersByTimeAsync(0);
    return interests.splice(0);
  };
  return { exchange, store, native, commands, tickerSymbols, sent, named, receipts };
}

describe('setOptionInterest', () => {
  it('merges every view into the ticker symbols, counting views apart', async () => {
    const { exchange, tickerSymbols, sent } = await started();
    exchange.setActiveTickerSymbols(['BTCUSDT']);
    expect(await sent()).toEqual(['BTCUSDT']);

    exchange.setOptionInterest('chain-a', [CALL, PUT]);
    expect(await sent()).toEqual(['BTCUSDT', CALL, PUT]);
    exchange.setOptionInterest('chain-b', [CALL]);
    expect(await sent()).toEqual(['BTCUSDT', CALL, PUT]);

    exchange.setOptionInterest('chain-a', []);
    expect(await sent()).toEqual(['BTCUSDT', CALL]);
    expect(exchange.getActiveTickerSymbols(), 'views never rewrite the UI ticker set').toEqual(['BTCUSDT']);

    const count = tickerSymbols.length;
    exchange.setOptionInterest('chain-b', [CALL]);
    exchange.setOptionInterest('chain-a', []);
    await sent();
    expect(tickerSymbols, 'an unchanged window or an already closed view sends nothing').toHaveLength(count);

    exchange.setOptionInterest('chain-b', []);
    expect(await sent()).toEqual(['BTCUSDT']);
  });

  it(`caps one view at ${OPTION_VIEW_WINDOW} symbols, keeping the first`, async () => {
    const { exchange, sent } = await started();
    const window = Array.from({ length: OPTION_VIEW_WINDOW + 10 }, (_, index) => `BTC-25DEC26-${index}-C-USDT`);
    exchange.setOptionInterest('chain', [window[0], ...window]);
    expect(await sent()).toEqual(window.slice(0, OPTION_VIEW_WINDOW));
  });
});

describe('setTickerInterest', () => {
  const BTC = 'BTCUSDT';
  const ETH = 'ETHUSDT';
  const SOL = 'SOLUSDT';

  it('says nothing until a host names an interest, so every ticker streams as before', async () => {
    const { exchange, named } = await started();
    exchange.setActiveTickerSymbols([BTC]);
    expect(await named()).toEqual([]);
    expect(exchange.getTickerInterest()).toBeUndefined();
  });

  it('names an interest set before startup as the engine starts', async () => {
    const { named } = await started((exchange) => exchange.setTickerInterest([BTC]));
    expect((await named()).at(-1)).toEqual([BTC]);
  });

  it('narrows, opens to every market and closes again, sending each change once', async () => {
    const { exchange, named, tickerSymbols } = await started();
    exchange.setTickerInterest([ETH, BTC, BTC, '']);
    exchange.setTickerInterest([BTC, ETH]);
    expect(await named()).toEqual([[BTC, ETH]]);
    exchange.setTickerInterest('all');
    exchange.setTickerInterest('all');
    expect(await named()).toEqual([{ all: [] }]);
    exchange.setTickerInterest([]);
    expect(await named(), 'nothing on screen is not every market').toEqual([[]]);
    expect(tickerSymbols, 'the active set belongs to options, which this never touches').toEqual([]);
  });

  it.each(['bybit', 'bitget', 'bitgetusdc', 'bitgetinverse'] as const)(
    'names the rows on screen, and a running TWAP, beside an open list on %s',
    async (venue) => {
      const { exchange, store, named } = await started(undefined, venue);
      expect(exchange.setTickerInterest('all', [ETH, BTC, BTC])).toBe(true);
      expect(exchange.setTickerInterest('all', [BTC, ETH])).toBe(true);
      expect(await named(), 'an unchanged window sends nothing').toEqual([{ all: [BTC, ETH] }]);
      exchange.setTickerInterest('all', [ETH]);
      store.apply(nativeFixture({ activeTWAPs: [{ id: 't', symbol: SOL, status: 'running' }] as never }));
      expect(await named()).toEqual([{ all: [ETH] }, { all: [ETH, SOL] }]);
      exchange.setTickerInterest([ETH]);
      expect(await named()).toEqual([[ETH, SOL]]);
    },
  );

  // None of these reads an old price again before trading on it, so none may be narrowed.
  it.each(['kraken', 'mexc', 'weex', 'bingxspot'] as const)(
    'leaves the tickers %s streams exactly as they were, whatever is named',
    async (venue) => {
      const { exchange, store, named, sent, tickerSymbols } = await started(
        (starting) => starting.setTickerInterest([SOL]),
        venue,
      );
      expect(tickerSymbols, 'nothing sent by naming one before startup').toEqual([]);
      exchange.setActiveTickerSymbols([BTC, ETH]);
      expect(await sent()).toEqual([BTC, ETH]);
      for (const interest of [[SOL], [], 'all', [BTC], [BTC]] as const)
        expect(exchange.setTickerInterest(interest), 'the host is told').toBe(false);
      store.apply(nativeFixture({ activeTWAPs: [{ id: 't', symbol: SOL, status: 'running' }] as never }));
      await sent();
      expect(tickerSymbols, 'no interest reaches the engine as a ticker set').toEqual([[BTC, ETH]]);
      expect(await named(), 'nor as the command it cannot decode').toEqual([]);
      expect(exchange.getTickerInterest()).toEqual([BTC]);
    },
  );

  it('keeps the symbol of a running TWAP until it ends, whatever the page names', async () => {
    const { exchange, store, named } = await started();
    const twap = (status: string) =>
      store.apply(nativeFixture({ activeTWAPs: [{ id: 't', symbol: SOL, status }] as never }));
    exchange.setTickerInterest([BTC]);
    twap('running');
    expect(await named()).toEqual([[BTC], [BTC, SOL]]);
    exchange.setTickerInterest([ETH]);
    expect(await named()).toEqual([[ETH, SOL]]);
    twap('completed');
    expect(await named()).toEqual([[ETH]]);
  });

  it('keeps accounts on one page apart', async () => {
    const first = await started();
    const others = [await started(), await started()];
    for (const { exchange } of [first, ...others]) exchange.setTickerInterest([BTC]);
    for (const { named } of [first, ...others]) expect(await named()).toEqual([[BTC]]);
    first.exchange.setTickerInterest('all');
    expect(await first.named()).toEqual([{ all: [] }]);
    for (const { named } of others) expect(await named(), 'one open list widens only its account').toEqual([]);
    first.exchange.dispose();
    others[0].exchange.setTickerInterest([ETH]);
    expect(await others[0].named()).toEqual([[ETH]]);
    expect(await others[1].named()).toEqual([]);
  });

  it('reaches the worker from its page mirror, every time, as ui:state', () => {
    const mirror = new RustEngineExchange(
      'bybit',
      { key: '', secret: '', publicDataOnly: true, workerMirror: true, tuning: { consoleLogging: false } } as never,
      new FrameStore(),
    );
    accounts.push(mirror);
    const uiState = vi.fn();
    mirror.on('ui:state', uiState);
    mirror.setTickerInterest([ETH, BTC]);
    mirror.setTickerInterest([ETH, BTC]);
    mirror.setTickerInterest('all');
    mirror.setTickerInterest('all', [ETH]);
    mirror.dispose();
    const page = expect.any(String);
    expect(uiState.mock.calls.map(([data]) => data)).toEqual([
      { page, tickerInterest: [BTC, ETH] },
      { page, tickerInterest: [BTC, ETH] },
      { page, tickerInterest: 'all' },
      { page, tickerInterest: 'all', visibleTickers: [ETH] },
      { page, tickerInterest: null },
    ]);
    expect(new Set(uiState.mock.calls.map(([data]) => data.page)).size).toBe(1);
  });

  it('reads a price nothing streams before returning it, and never returns an old one', async () => {
    const { exchange, store, native, commands } = await started();
    const row = { symbol: BTC, last: 100 };
    store.tickersBySymbol[BTC] = row as never;
    const stale = vi.fn(() => true);
    Object.assign(native, { tickerStale: stale });
    expect(exchange.isTickerStale(BTC), 'every ticker streams').toBe(false);
    expect(await exchange.fetchTicker(BTC)).toBe(row);
    expect(commands.filter(({ op }) => op === 'readTicker')).toEqual([]);

    exchange.setTickerInterest([]);
    expect(exchange.isTickerStale(BTC)).toBe(true);
    expect(await exchange.fetchTicker(BTC)).toBe(row);
    expect(commands.filter(({ op }) => op === 'readTicker')).toMatchObject([{ symbol: BTC }]);

    vi.spyOn(native, 'command').mockImplementation((json) =>
      JSON.stringify([{ op: 'done', command: JSON.parse(json).command, error: 'no price' }]),
    );
    await expect(exchange.fetchTicker(BTC)).rejects.toThrow('no price');
    stale.mockReturnValue(false);
    expect(await exchange.fetchTicker(BTC), 'live').toBe(row);
    await expect(exchange.fetchTicker(ETH)).rejects.toThrow('no ETHUSDT price');
  });

  // A page that names nothing may share its worker with one that does.
  it.each([[[BTC]], [undefined]])('asks the worker when the page has no engine, naming %j', async (named) => {
    const mirror = new RustEngineExchange(
      'bybit',
      { key: '', secret: '', publicDataOnly: true, workerMirror: true, tuning: { consoleLogging: false } } as never,
      new FrameStore(),
    );
    accounts.push(mirror);
    const asked = vi.fn();
    mirror.on('callMethod', ({ requestId, method, args }: { requestId: string; method: string; args: unknown[] }) => {
      asked(method, args);
      mirror.emitter.emit('callMethod:done', { requestId, success: true, result: { symbol: ETH, last: 5 } });
    });
    if (named) mirror.setTickerInterest(named);
    expect(await mirror.fetchTicker(ETH)).toEqual({ symbol: ETH, last: 5 });
    expect(asked.mock.calls).toEqual([['fetchTicker', [ETH]]]);
  });
});

describe('setTickerReceipts', () => {
  const BTC = 'BTCUSDT';
  const ETH = 'ETHUSDT';

  it('sends each change once and says nothing until asked', async () => {
    const { exchange, sent, tickerSymbols, receipts } = await started();
    expect(receipts).toEqual([]);
    exchange.setTickerReceipts([ETH, BTC, BTC, '']);
    exchange.setTickerReceipts([BTC, ETH]);
    exchange.setTickerReceipts([]);
    await sent();
    expect(receipts).toEqual([[BTC, ETH], []]);
    expect(tickerSymbols, 'every ticker already streams').toEqual([]);
  });

  it('names a set given before startup as the engine starts', async () => {
    const { receipts } = await started((exchange) => exchange.setTickerReceipts([BTC]));
    expect(receipts.at(-1)).toEqual([BTC]);
  });

  it('keeps its symbols streaming however narrowly the page names the rest', async () => {
    const { exchange, sent, named } = await started();
    exchange.setActiveTickerSymbols([BTC]);
    exchange.setTickerInterest([BTC]);
    await named();
    exchange.setTickerReceipts([ETH]);
    expect(await sent()).toEqual([BTC, ETH]);
    expect(await named()).toEqual([[BTC, ETH]]);
    exchange.setTickerReceipts([]);
    expect(await sent()).toEqual([BTC]);
    expect(await named()).toEqual([[BTC]]);
  });

  it('keeps its symbols live while the page lists every market', async () => {
    const { exchange, named } = await started();
    exchange.setTickerInterest('all', [BTC]);
    exchange.setTickerReceipts([ETH]);
    expect(await named()).toEqual([{ all: [BTC] }, { all: [BTC, ETH] }]);
  });

  it('reaches the worker from its page mirror as ui:state', () => {
    const mirror = new RustEngineExchange(
      'bybit',
      { key: '', secret: '', publicDataOnly: true, workerMirror: true, tuning: { consoleLogging: false } } as never,
      new FrameStore(),
    );
    accounts.push(mirror);
    const uiState = vi.fn();
    mirror.on('ui:state', uiState);
    mirror.setTickerReceipts([ETH, BTC]);
    mirror.setTickerReceipts([]);
    expect(uiState.mock.calls.map(([data]) => data)).toEqual([{ tickerReceipts: [BTC, ETH] }, { tickerReceipts: [] }]);
  });
});

/** A loaded public source carrying one perp and two options, demanding `original` itself. */
function provider(original: string[] = []) {
  const perp = { id: 'BTCUSDT', symbol: 'BTCUSDT', contractSize: 1, isPerpetual: true };
  const option = (symbol: string) => ({ id: symbol, symbol, contractSize: 1, option: { underlying: 'BTC' } });
  const markets = [perp, option(CALL), option(PUT)];
  const setActiveTickerSymbols = vi.fn();
  const source = {
    name: 'bybit',
    options: { enableOptionMarkets: true },
    hasStarted: true,
    isDisposed: false,
    isPublicDataOnly: true,
    publicFeedMode: 'direct',
    store: {
      loaded: { markets: true, tickers: true },
      markets,
      marketsBySymbol: Object.fromEntries(markets.map((market) => [market.symbol, market])),
      tickers: [{ symbol: 'BTCUSDT', last: 100 }],
    },
    snapshotFrame: () => nativeStoreFrame({}),
    getActiveTickerSymbols: () => original,
    setActiveTickerSymbols,
    observePublicFeed: () => () => {},
  } as unknown as RustEngineExchange;
  const feed = new RustPublicFeedProvider(source);
  const account = () => {
    const channel = new MessageChannel();
    cleanups.push(() => {
      channel.port1.close();
      channel.port2.close();
    });
    feed.attach(channel.port1 as unknown as MessagePort);
    channel.port2.postMessage({
      op: 'hello',
      identity: rustPublicFeedIdentity('bybit', { enableOptionMarkets: true } as never),
    });
    return (symbols: string[]) => channel.port2.postMessage({ op: 'tickerSymbols', symbols });
  };
  cleanups.push(() => feed.dispose());
  return { account, demand: () => setActiveTickerSymbols.mock.calls.at(-1)?.[0] };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 10));

describe('the shared public feed', () => {
  it('keeps one account’s options when another wants every ticker', async () => {
    const { account, demand } = provider();
    const everything = account();
    const viewer = account();
    everything([]);
    viewer([CALL]);
    await settle();
    expect(demand(), 'every perp ticker still streams beside the named option').toEqual([CALL]);
    viewer(['BTCUSDT', PUT]);
    await settle();
    expect(demand()).toEqual([PUT]);
    viewer([]);
    await settle();
    expect(demand(), 'no option named: every ticker, as before').toEqual([]);
  });

  it('still narrows perps when every demand names its perps', async () => {
    const { account, demand } = provider(['BTCUSDT']);
    account()(['BTCUSDT', CALL]);
    await settle();
    expect(demand()).toEqual(['BTCUSDT', CALL]);
  });
});
