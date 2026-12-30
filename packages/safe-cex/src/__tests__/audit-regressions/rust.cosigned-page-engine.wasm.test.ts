// @vitest-environment node
import type { Transport } from '@tealstreet/safe-cex-wasm/host';
import type { ExchangeOptions } from '../../types';

import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { gunzipSync } from 'node:zlib';

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderType } from '../../types';
import { stubTabStorage } from '../fixtures/tabStorage';
import { prepareRecordedHttp } from '../support/managedHttp';

// COSIGNED end to end with the real Bybit wasm: the page engine the web builds
// (a worker mirror that turns frame-fed) takes the server's SCXF frames, holds
// the account's orders and positions, and sends a manual write itself.
type Row = { type: string; method?: string; url?: string; status?: number; headers?: string; body?: string };
const recorded = new Map<string, Row>();
for (const line of gunzipSync(
  readFileSync(resolve(__dirname, '../../../../../sdk-rs/harness/fixtures/bybit-public.jsonl.gz')),
)
  .toString()
  .trim()
  .split('\n')) {
  const row = JSON.parse(line) as Row;
  if (row.type === 'http' && row.url && !recorded.has(row.url)) recorded.set(row.url, row);
}

const live: RustEngineExchange[] = [];
beforeAll(() => setWasmEngineLoader(loadNodeEngine));
afterEach(() => {
  live.splice(0).forEach((exchange) => exchange.dispose());
  setRustEngineTransport();
});

/** One per test: what a test leaves unanswered is not the next one's. */
let account = 0;
beforeEach(() => void (account += 1));

type PageOptions = { losePlacement?: boolean; pendingPlacement?: boolean; loseCancel?: boolean } & Partial<ExchangeOptions>;
const pageEngine = ({ losePlacement = false, pendingPlacement = false, loseCancel = false, ...changed }: PageOptions = {}) => {
  const sent: { method: string; url: string }[] = [];
  const sockets: string[] = [];
  const transport: Transport = {
    now: () => Date.now(),
    prepareHttp: prepareRecordedHttp,
    request: async (request) => {
      sent.push({ method: request.method, url: request.url });
      // The placement reached the venue, but its response never came back.
      if (losePlacement && new URL(request.url).pathname === '/v5/order/create-batch')
        throw new Error('socket hang up');
      if (pendingPlacement && new URL(request.url).pathname === '/v5/order/create-batch') return new Promise(() => {});
      if (loseCancel && new URL(request.url).pathname === '/v5/order/cancel-batch')
        throw new Error('cancel response lost');
      const row = recorded.get(request.url);
      const body =
        row?.body ??
        (new URL(request.url).pathname === '/v5/order/create-batch'
          ? JSON.stringify({
              retCode: 0,
              retMsg: 'OK',
              result: {
                list: [
                  {
                    category: 'linear',
                    symbol: 'BTCUSDT',
                    orderId: 'page-1',
                    orderLinkId: '',
                    createAt: `${Date.now()}`,
                  },
                ],
              },
              retExtInfo: { list: [{ code: 0, msg: 'OK' }] },
              time: Date.now(),
            })
          : ['/v5/position/set-leverage', '/v5/position/switch-mode'].includes(new URL(request.url).pathname)
            ? JSON.stringify({ retCode: 0, retMsg: 'OK', result: {}, time: Date.now() })
            : JSON.stringify({ retCode: 10001, retMsg: `unrecorded ${request.url}` }));
      return { status: row?.status ?? 200, headers: '', body: new TextEncoder().encode(body) };
    },
    connect: (url) => {
      sockets.push(url);
      throw new Error('a page engine opens no venue socket');
    },
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (id) => clearTimeout(id as ReturnType<typeof setTimeout>),
  };
  setRustEngineTransport(() => transport);
  const options = { key: `page-key-${account}`, secret: 'page-mac-key', accountId: `acct-${account}`, workerMirror: true, ...changed } as ExchangeOptions;
  const exchange = new RustEngineExchange('bybit', options, new FrameStore());
  live.push(exchange);
  // The hosted bridge: what the controller wires to the exchange-server facade.
  const calls: string[] = [];
  const asks: { method: string; args: unknown[] }[] = [];
  exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
    calls.push(event.method);
    asks.push({ method: event.method, args: event.args });
    exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: true, result: null });
  });
  return { exchange, sent, sockets, calls, asks };
};

// The server: a real keyed Bybit engine started from the recorded private tape.
// Its snapshot frame is what the exchange server sends; the hosted client hands
// those exact bytes to the page engine's ingestSourceFrame.
const BTC = 'BTCUSDT';
const privateTape = () => {
  const dir = mkdtempSync(join(tmpdir(), 'bybit-tape-'));
  const out = join(dir, 'bybit-private.jsonl');
  execFileSync(process.execPath, [
    resolve(__dirname, '../../../../../sdk-rs/harness/private-tape-bybit.mjs'),
    '--out',
    out,
  ]);
  const rows = readFileSync(out, 'utf8')
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line) as Row);
  rmSync(dir, { recursive: true });
  return new Map(rows.filter((row) => row.type === 'http' && row.method === 'GET').map((row) => [row.url!, row]));
};

const serverReads: string[] = [];
const serverEngine = async () => {
  const tape = privateTape();
  const transport: Transport = {
    now: () => Date.now(),
    prepareHttp: prepareRecordedHttp,
    request: async (request) => {
      serverReads.push(`${request.method} ${new URL(request.url).pathname}`);
      const row = tape.get(request.url) ?? recorded.get(request.url);
      if (!row) throw new Error(`server read not on the tape: ${request.method} ${request.url}`);
      return { status: row.status ?? 200, headers: row.headers ?? '', body: new TextEncoder().encode(row.body ?? '') };
    },
    // Its private stream is not needed for the snapshot the REST reconcile builds.
    connect: () => ({ send() {}, close() {} }),
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (id) => clearTimeout(id as ReturnType<typeof setTimeout>),
  };
  setRustEngineTransport(() => transport);
  const server = new RustEngineExchange(
    'bybit',
    { key: 'server-key', secret: 'server-mac-key' } as ExchangeOptions,
    new FrameStore(),
  );
  live.push(server);
  await server.start();
  setRustEngineTransport();
  return server;
};

const settled = () => new Promise((resolve) => setTimeout(resolve, 600));

it('an unknown plain page cancel asks the real Bybit source once and never replays', async () => {
  const server = await serverEngine();
  const { exchange, asks, sent } = pageEngine({ loseCancel: true });
  await expect(exchange.frameFedReady).resolves.toBe(true);
  exchange.ingestSourceFrame(server.snapshotFrame()!, true);
  await settled();
  sent.splice(0);
  const target = exchange.store.orders[0];
  expect(target).toBeDefined();
  await expect(exchange.cancelOrders([target!])).rejects.toMatchObject({ outcome: 'unknown' });
  await settled();
  const orderAsks = asks.filter((ask) => ask.method === 'refreshAccountOrders');
  expect(orderAsks).toEqual([{ method: 'refreshAccountOrders', args: [] }]);
  expect(sent.map((r) => `${r.method} ${new URL(r.url).pathname}`)).toEqual(['POST /v5/order/cancel-batch']);
  serverReads.splice(0);
  await server.refreshAccountOrders();
  await settled();
  expect(serverReads.some((path) => path === 'GET /v5/order/realtime')).toBe(true);
  expect(serverReads.every((path) => path.startsWith('GET '))).toBe(true);
  exchange.ingestSourceFrame(server.snapshotFrame()!, true);
  await settled();
  expect(asks.filter((ask) => ask.method === 'refreshAccountOrders')).toHaveLength(1);
  expect(sent).toHaveLength(1);
});

it('the COSIGNED page engine holds server state, writes in one request, and survives a snapshot reset', async () => {
  const server = await serverEngine();
  const serverOrders = server.store.orders.map((o) => o.id).sort();
  const serverPositions = server.store.positions.map((p) => p.symbol).sort();
  expect(serverOrders.length).toBeGreaterThan(0);
  expect(serverPositions.length).toBeGreaterThan(0);
  const snapshot = server.snapshotFrame()!;
  const { exchange, sent, sockets, calls } = pageEngine();
  await expect(exchange.frameFedReady).resolves.toBe(true);
  expect(exchange.isFrameFed).toBe(true);
  await settled();
  const startup = sent.splice(0);
  expect(startup.every((r) => r.method === 'GET' && r.url.includes('/v5/market/'))).toBe(true);

  exchange.ingestSourceFrame(snapshot, true);
  await settled();
  expect(exchange.store.orders.map((o) => o.id).sort()).toEqual(serverOrders);
  expect(exchange.store.positions.map((p) => p.symbol).sort()).toEqual(serverPositions);

  // A manual write: one venue request from the page engine, nothing over the hosted socket.
  await expect(
    exchange.placeOrder({ symbol: BTC, type: OrderType.Limit, side: OrderSide.Buy, amount: 0.01, price: 95_000 }),
  ).resolves.toEqual(['page-1']);
  expect(sent.map((r) => `${r.method} ${new URL(r.url).pathname}`)).toEqual(['POST /v5/order/create-batch']);
  expect(calls).toEqual([]);

  // A settings write goes out from the page engine too; Bybit holds its position
  // mode (settings.held) and the page asks the server to re-read it.
  sent.splice(0);
  await exchange.callMethodInWorker('setLeverage', BTC, 5);
  expect(sent.map((r) => `${r.method} ${new URL(r.url).pathname}`)).toEqual(['POST /v5/position/set-leverage']);
  sent.splice(0);
  await exchange.changePositionMode(true, BTC);
  expect(sent.map((r) => `${r.method} ${new URL(r.url).pathname}`)).toEqual(['POST /v5/position/switch-mode']);
  await settled();
  expect(calls).toContain('refreshAccountSettings');
  expect(calls).not.toContain('setLeverage');
  expect(calls).not.toContain('changePositionMode');

  // A server reconnect re-sends a snapshot: the same page engine re-feeds without blanking.
  const blanked: number[] = [];
  const unsubscribe = exchange.store.subscribe((data) => blanked.push(data.orders.length));
  exchange.ingestSourceFrame(server.snapshotFrame()!, true);
  await settled();
  unsubscribe?.();
  expect(blanked).not.toContain(0);
  expect(exchange.store.orders.map((o) => o.id).sort()).toEqual(serverOrders);
  expect(exchange.store.positions.map((p) => p.symbol).sort()).toEqual(serverPositions);
  expect(sockets).toEqual([]);
});

// Bravulasco: a page placement whose response was lost fences BTCUSDT, and the server, which
// never saw it, never sends the orders that lift a fence. The page engine names the held
// symbol; the page asks the server; the server's engine reads that symbol's orders afresh.
it('a lost page placement asks the server for a fresh read of the held symbol', async () => {
  const server = await serverEngine();
  const { exchange, asks } = pageEngine({ losePlacement: true });
  await expect(exchange.frameFedReady).resolves.toBe(true);
  exchange.ingestSourceFrame(server.snapshotFrame()!, true);
  await settled();

  await expect(
    exchange.placeOrder({ symbol: BTC, type: OrderType.Limit, side: OrderSide.Buy, amount: 0.01, price: 95_000 }),
  ).rejects.toMatchObject({ outcome: 'unknown' });
  await settled();
  expect(asks.filter((ask) => ask.method === 'refreshAccountOrders')).toEqual([]);
  // The source clock is measured from its frames, so the engine's 3 s grace applies, plus 500 ms.
  await new Promise((resolve) => setTimeout(resolve, 3_500));
  const orderAsks = asks.filter((ask) => ask.method === 'refreshAccountOrders');
  expect(orderAsks).toEqual([{ method: 'refreshAccountOrders', args: [[BTC]] }]);

  // That answer brought no list, so the engine still holds the symbol and the page asks again.
  await new Promise((resolve) => setTimeout(resolve, 5_000));
  expect(asks.filter((ask) => ask.method === 'refreshAccountOrders')).toEqual([orderAsks[0], orderAsks[0]]);
  expect(exchange.holdsUncertainWrites).toBe(true);

  serverReads.splice(0);
  await server.refreshAccountOrders(...(orderAsks[0].args as [string[]]));
  await settled();
  expect(serverReads).toContain('GET /v5/order/realtime');

  // The list from that read frees the symbol, and the question ends with it.
  exchange.ingestSourceFrame(server.snapshotFrame()!, true);
  expect(exchange.holdsUncertainWrites).toBe(false);
  expect(exchange.hasUnsettledWrites).toBe(false);
}, 30_000);

// A page engine that replaces another one: an order without an answer is still remembered.
describe('a page engine that replaces one with an unanswered order', () => {
  const order = { symbol: BTC, type: OrderType.Limit, side: OrderSide.Buy, amount: 0.01, price: 95_000 };
  type Page = ReturnType<typeof pageEngine>;
  const placed = ({ sent }: Page) => sent.filter((r) => new URL(r.url).pathname === '/v5/order/create-batch').length;
  const take = async (page: Page, source: RustEngineExchange) => {
    await page.exchange.frameFedReady;
    page.exchange.ingestSourceFrame(source.snapshotFrame()!, true);
    await settled();
  };
  const pageWithLostOrder = async (source: RustEngineExchange) => {
    const page = pageEngine({ losePlacement: true });
    page.exchange.on('error', () => {});
    await take(page, source);
    await expect(page.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'unknown' });
    return page;
  };

  let tab: ReturnType<typeof stubTabStorage>;
  beforeEach(() => void (tab = stubTabStorage()));
  afterEach(() => vi.unstubAllGlobals());

  // A page load closes nothing: the old page is simply gone.
  const loadPage = () => {
    tab.endPages();
    return pageEngine();
  };
  const replacements: Record<string, (old: Page) => Page> = {
    'a full page load': loadPage,
    'an engine rebuilt because it never got ready': (old) => {
      old.exchange.dispose();
      return pageEngine();
    },
    'a page engine that died': (old) => {
      (old.exchange as any).receiveEngineFailure(new Error('engine gone'));
      return pageEngine();
    },
    'changed credentials': (old) => {
      old.exchange.dispose();
      return pageEngine({ key: `new-page-key-${account}` });
    },
    'changed account settings, the old engine closed last': (old) => {
      const page = pageEngine({ builderFeeExempt: true });
      void page.exchange.frameFedReady.then(() => old.exchange.dispose());
      return page;
    },
  };
  const sources = ['a server that kept running (Cosigned)', 'a new worker (Local)'];
  const cases = Object.keys(replacements).flatMap((how) => sources.map((source) => [how, source] as const));

  it.each(cases)('after %s, %s: the first list frees nothing', async (how, source) => {
    const server = await serverEngine();
    const old = await pageWithLostOrder(server);
    const page = replacements[how](old);
    await take(page, source === sources[0] ? server : await serverEngine());
    await expect(page.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });
    expect(placed(page)).toBe(0);
  }, 30_000);

  it('an account added again can still close and cancel on the coin, and a read frees the rest', async () => {
    const server = await serverEngine();
    const old = await pageWithLostOrder(server);
    old.exchange.dispose();
    const addAgain = () => pageEngine({ accountId: `acct-${account}-again` });
    const page = addAgain();
    page.exchange.on('error', () => {});
    await take(page, server);
    const resting = page.exchange.store.orders.find((row) => row.symbol === BTC)!;
    /** Where a write went; the fixture venue's answer to it does not matter here. */
    const sentBy = async (write: Promise<unknown>) => {
      const before = page.sent.length;
      await write.catch(() => {});
      return page.sent.slice(before).map((r) => new URL(r.url).pathname);
    };
    const { exchange } = page;
    const reduce = { symbol: BTC, side: OrderSide.Sell, amount: 0.01, reduceOnly: true };
    expect(await sentBy(exchange.placeOrder(order))).toEqual([]);
    expect(await sentBy(exchange.placeOrder({ ...reduce, type: OrderType.Market }))).toEqual(['/v5/order/create-batch']);
    const stop = exchange.placeOrder({ ...reduce, type: OrderType.StopLoss, price: 80_000 });
    expect(await sentBy(stop)).toEqual(['/v5/position/trading-stop']);
    expect(await sentBy(exchange.cancelOrders([resting]))).toEqual(['/v5/order/cancel-batch']);

    await new Promise((resolve) => setTimeout(resolve, 4_000));
    await server.refreshAccountOrders([BTC]);
    await settled();
    await take(page, server);
    expect(exchange.holdsUncertainWrites).toBe(false);
    exchange.dispose();
    const rebuilt = addAgain();
    await take(rebuilt, server);
    expect(rebuilt.exchange.holdsUncertainWrites).toBe(false);
    await expect(rebuilt.exchange.placeOrder(order)).resolves.toEqual(['page-1']);
  }, 30_000);

  it.each(sources)('with %s, a list read after the load frees the coin, for later pages too', async (source) => {
    const server = await serverEngine();
    await pageWithLostOrder(server);
    const page = loadPage();
    await page.exchange.frameFedReady;
    const feed = source === sources[0] ? server : await serverEngine();
    await take(page, feed);
    await new Promise((resolve) => setTimeout(resolve, 4_000));
    // An old list sent again is still an old list.
    await take(page, feed);
    expect(page.exchange.holdsUncertainWrites).toBe(true);
    expect(page.asks).toContainEqual({ method: 'refreshAccountOrders', args: [[BTC]] });
    await feed.refreshAccountOrders([BTC]);
    await settled();
    await take(page, feed);
    expect(page.exchange.holdsUncertainWrites).toBe(false);
    await expect(page.exchange.placeOrder(order)).resolves.toEqual(['page-1']);
    const next = loadPage();
    await take(next, server);
    expect(next.exchange.holdsUncertainWrites).toBe(false);
  }, 30_000);

  it('the hold lasts until a read sent after the write’s own wait', async () => {
    const server = await serverEngine();
    const old = pageEngine({ pendingPlacement: true, extra: { rustCommandTimeoutMs: 6_000 } });
    old.exchange.on('error', () => {});
    await take(old, server);
    const sentAt = Date.now();
    void old.exchange.placeOrder(order).catch(() => {});
    await new Promise((resolve) => setTimeout(resolve, 500));
    expect(placed(old)).toBe(1);
    const page = loadPage();
    await take(page, server);
    const readAt = async (after: number) => {
      await new Promise((resolve) => setTimeout(resolve, sentAt + after - Date.now()));
      await server.refreshAccountOrders([BTC]);
      await settled();
      await take(page, server);
      return page.exchange.holdsUncertainWrites;
    };
    expect(await readAt(5_000)).toBe(true);
    await expect(page.exchange.placeOrder(order)).rejects.toMatchObject({ outcome: 'notSent' });
    expect(await readAt(9_500)).toBe(false);
    expect(placed(page)).toBe(0);
  }, 30_000);
});
