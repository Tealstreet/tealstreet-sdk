// TEAL-429: option tickers stream only for what is held, worked or on screen.
// @vitest-environment node
import type { Transport, WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';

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
import { nativeStoreFrame } from '../cutover/nativeFixture';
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

/** A started Bybit engine whose `setTickerSymbols` commands are recorded. */
async function started() {
  vi.useFakeTimers();
  vi.spyOn(console, 'warn').mockImplementation(() => {});
  const tickerSymbols: string[][] = [];
  const idle = () => '[]';
  const native: WasmEngineLike = {
    capabilities: () => engineCapabilities('bybit'),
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
      if (command.op === 'setTickerSymbols') tickerSymbols.push(command.symbols);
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
    'bybit',
    { key: '', secret: '', publicDataOnly: true, enableOptionMarkets: true, tuning: { consoleLogging: false } },
    store,
  );
  accounts.push(exchange);
  const startup = exchange.start();
  await vi.advanceTimersByTimeAsync(250);
  await startup;
  tickerSymbols.length = 0;
  const sent = async () => {
    await vi.advanceTimersByTimeAsync(0);
    return tickerSymbols.at(-1);
  };
  return { exchange, tickerSymbols, sent };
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
