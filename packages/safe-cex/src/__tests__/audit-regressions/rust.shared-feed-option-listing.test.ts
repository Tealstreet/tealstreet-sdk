import type { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import type { Market } from '../../types';

import { MessageChannel } from 'node:worker_threads';

import { afterEach, expect, it, vi } from 'vitest';

import { RustPublicFeedClient, rustPublicFeedIdentity, RustPublicFeedProvider } from '../../exchanges/rust/publicFeed';
import { nativeStoreFrame } from '../cutover/nativeFixture';

// TEAL-425: option rows list and expire mid-session. The shared provider re-announces a
// catalogue that only gained or dropped option rows; every other change still fails closed.
const cleanups: Array<() => void> = [];
afterEach(() => {
  while (cleanups.length) cleanups.pop()!();
});

const settle = () => new Promise((resolve) => setTimeout(resolve, 10));

const perp = {
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  active: true,
  contractSize: 1,
  isSpot: false,
  isPerpetual: true,
  isInverse: false,
  isExpiring: false,
} as Market;
const option = (symbol: string, strike: number) =>
  ({
    id: symbol,
    symbol,
    active: true,
    contractSize: 1,
    isSpot: false,
    isPerpetual: false,
    isInverse: false,
    isExpiring: true,
    option: {
      underlying: 'BTC',
      expiry: 1798185600000,
      strike,
      right: 'call',
      style: 'european',
      settlement: 'cash',
      premiumAsset: 'USDT',
      settleAsset: 'USDT',
      chain: 'BTCUSDT',
      index: 'BTC',
      settlementPrice: null,
    },
  }) as Market;

const harness = (markets: Market[]) => {
  const store = {
    loaded: { markets: true, tickers: true },
    markets,
    marketsBySymbol: Object.fromEntries(markets.map((market) => [market.symbol, market])),
    tickers: [{ symbol: 'BTCUSDT', last: 100 }],
  };
  let updated: (catalogChanged: boolean) => void = () => {};
  const listenOrderBookForFeed = vi.fn(() => () => {});
  const setActiveTickerSymbols = vi.fn();
  const snapshotOrderBook = vi.fn(() => undefined);
  const source = {
    name: 'bybit',
    options: { enableOptionMarkets: true },
    hasStarted: true,
    isDisposed: false,
    isPublicDataOnly: true,
    publicFeedMode: 'direct',
    store,
    snapshotFrame: () => nativeStoreFrame({}),
    getActiveTickerSymbols: () => [],
    setActiveTickerSymbols,
    observePublicFeed: (observer: { updated(changed: boolean): void }) => {
      updated = observer.updated;
      return () => {};
    },
    listenOrderBookForFeed,
    snapshotOrderBook,
  } as unknown as RustEngineExchange;
  const provider = new RustPublicFeedProvider(source);
  const channel = new MessageChannel();
  cleanups.push(() => {
    provider.dispose();
    channel.port1.close();
    channel.port2.close();
  });
  provider.attach(channel.port1 as unknown as MessagePort);
  // A second account on the same source, attached only when a test asks for it.
  const attachAnother = () => {
    const another = new MessageChannel();
    cleanups.push(() => {
      another.port1.close();
      another.port2.close();
    });
    provider.attach(another.port1 as unknown as MessagePort);
    return another.port2;
  };
  const replies: Array<{ op: string; markets?: Array<{ symbol: string }>; message?: string }> = [];
  channel.port2.on('message', (reply) => replies.push(reply));
  const relist = (next: Market[]) => {
    store.markets = next;
    store.marketsBySymbol = Object.fromEntries(next.map((market) => [market.symbol, market]));
    updated(true);
  };
  return {
    account: channel.port2,
    attachAnother,
    replies,
    relist,
    listenOrderBookForFeed,
    setActiveTickerSymbols,
    snapshotOrderBook,
  };
};

const hello = { op: 'hello', identity: rustPublicFeedIdentity('bybit', { enableOptionMarkets: true } as never) };
const readies = (replies: Array<{ op: string; markets?: Array<{ symbol: string }> }>) =>
  replies.filter((reply) => reply.op === 'ready').map((reply) => reply.markets!.map((market) => market.symbol));

it('re-announces a catalogue that appended or dropped option rows, without failing the account', async () => {
  const listed = option('BTC-25DEC26-100000-C-USDT', 100000);
  const { account, replies, relist } = harness([perp, listed]);
  account.postMessage(hello);
  await settle();
  relist([perp, listed, option('BTC-25DEC26-110000-C-USDT', 110000)]);
  relist([perp, option('BTC-25DEC26-110000-C-USDT', 110000)]);
  await settle();
  expect(readies(replies)).toEqual([
    ['BTCUSDT', 'BTC-25DEC26-100000-C-USDT'],
    ['BTCUSDT', 'BTC-25DEC26-100000-C-USDT', 'BTC-25DEC26-110000-C-USDT'],
    ['BTCUSDT', 'BTC-25DEC26-110000-C-USDT'],
  ]);
  expect(replies.some((reply) => reply.op === 'error')).toBe(false);
});

it.each([
  ['a perp is listed', [perp, { ...perp, id: 'ETHUSDT', symbol: 'ETHUSDT' } as Market]],
  ['a perp is dropped', []],
  ['an existing perp changes identity', [{ ...perp, contractSize: 10 } as Market]],
  ['an existing option changes terms', null],
])('still fails closed when %s', async (_label, next) => {
  const listed = option('BTC-25DEC26-100000-C-USDT', 100000);
  const { account, replies, relist } = harness([perp, listed]);
  account.postMessage(hello);
  await settle();
  relist(next ? [...next, listed] : [perp, option('BTC-25DEC26-100000-C-USDT', 90000)]);
  await settle();
  expect(replies.at(-1)).toEqual({
    op: 'error',
    message: 'Shared public feed catalog changed; restart provider and accounts',
  });
});

it('holds a book request for an option the source has not listed until its listing arrives', async () => {
  const { account, replies, relist, listenOrderBookForFeed } = harness([perp]);
  account.postMessage(hello);
  await settle();
  const fresh = option('BTC-25DEC26-110000-C-USDT', 110000);
  account.postMessage({ op: 'book', symbol: fresh.symbol, subscribe: true });
  await settle();
  expect(listenOrderBookForFeed).not.toHaveBeenCalled();
  expect(replies.some((reply) => reply.op === 'error')).toBe(false);
  relist([perp, fresh]);
  await settle();
  expect(listenOrderBookForFeed).toHaveBeenCalledOnce();
  expect(listenOrderBookForFeed.mock.calls[0]).toContain(fresh.symbol);
});

it.each([false, true])('revalidates a deferred option identity when its provider lists it (mismatch=%s)', async (mismatch) => {
  const fresh = option('BTC-25DEC26-110000-C-USDT', 110000);
  const { account, relist } = harness([perp]);
  const ingest = vi.fn(async () => {});
  const failed = vi.fn();
  const client = new RustPublicFeedClient(account as unknown as MessagePort, hello.identity, ingest, failed);
  cleanups.push(() => client.dispose());
  await client.connect();
  await settle();
  client.validateMarkets([perp, fresh]);
  ingest.mockClear();
  relist([perp, { ...fresh, contractSize: mismatch ? 10 : 1 }]);
  await settle();
  if (mismatch) {
    expect(failed).toHaveBeenCalledOnce();
    expect(failed.mock.calls[0][0].message).toContain('catalog/product mismatch');
    expect(ingest).not.toHaveBeenCalled();
  } else {
    expect(failed).not.toHaveBeenCalled();
    expect(ingest).toHaveBeenCalled();
  }
});

it('gives no new subscriber the frozen book of an expired option, and keeps the request waiting', async () => {
  const listed = option('BTC-25DEC26-100000-C-USDT', 100000);
  const { account, attachAnother, relist, listenOrderBookForFeed, snapshotOrderBook } = harness([perp, listed]);
  account.postMessage(hello);
  account.postMessage({ op: 'book', symbol: listed.symbol, subscribe: true });
  await settle();
  expect(listenOrderBookForFeed).toHaveBeenCalledOnce();
  relist([perp, { ...listed, active: false } as Market]);
  const late = attachAnother();
  late.postMessage(hello);
  late.postMessage({ op: 'book', symbol: listed.symbol, subscribe: true });
  await settle();
  expect(listenOrderBookForFeed).toHaveBeenCalledOnce();
  expect(snapshotOrderBook).toHaveBeenCalledOnce();
  relist([perp, listed]);
  await settle();
  expect(listenOrderBookForFeed).toHaveBeenCalledTimes(2);
});

it('streams an option ticker requested before its listing once the source lists it', async () => {
  const { account, relist, setActiveTickerSymbols } = harness([perp]);
  const fresh = option('BTC-25DEC26-110000-C-USDT', 110000);
  account.postMessage(hello);
  account.postMessage({ op: 'tickerSymbols', symbols: [fresh.symbol] });
  await settle();
  expect(setActiveTickerSymbols).toHaveBeenLastCalledWith([]);
  relist([perp, fresh]);
  await settle();
  expect(setActiveTickerSymbols).toHaveBeenLastCalledWith([fresh.symbol]);
});
