// Rule 5: pin the calmer message while retaining native outcome and zero-send assertions.
import type { Transport } from '@tealstreet/safe-cex-wasm/host';
import type { RemoteSigner } from '../../types';

import { createHmac } from 'node:crypto';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderType } from '../../types';
import { prepareRecordedHttp } from '../support/managedHttp';

type Kind = 'StopLoss' | 'TakeProfit';
type Scope = 'Full' | 'Partial';
type Owner = { ownerId: string; generation: number } | undefined;
const cleanup: Array<() => void> = [];
let accountsBuilt = 0;
afterEach(() => cleanup.splice(0).forEach((dispose) => dispose()));

async function account(
  kind: Kind,
  scope: Scope = 'Partial',
  localPage = false,
  catalogue?: { entered(): void; resume: Promise<void> },
) {
  const calls: Array<{ role: string; method: string; path: string; query: string; body?: string }> = [];
  let cancelled = false;
  let afterAdd = () => {};
  let heldWrite: { path: string; entered: () => void; resume: Promise<void> } | undefined;
  let beforeWriteReady: { path: string; callback: () => void } | undefined;
  let amendRefused = false;
  let owner: Owner;
  const original = {
    category: 'linear',
    symbol: 'BTCUSDT',
    orderId: 'protective-1',
    side: 'Sell',
    orderType: 'Market',
    orderStatus: 'Untriggered',
    stopOrderType: kind,
    tpslMode: scope,
    qty: scope === 'Full' ? '0' : '7',
    cumExecQty: '0',
    cumExecValue: '0',
    avgPrice: '0',
    price: '0',
    leavesQty: scope === 'Full' ? '0' : '7',
    triggerPrice: kind === 'StopLoss' ? '90' : '110',
    triggerBy: 'MarkPrice',
    reduceOnly: true,
    closeOnTrigger: true,
    positionIdx: 0,
    parentOrderLinkId: '',
    orderLinkId: 'standalone-link',
    createdTime: String(Date.now() - 1000),
  };
  const position = {
    category: 'linear',
    symbol: 'BTCUSDT',
    positionIdx: 0,
    side: 'Buy',
    size: '20',
    avgPrice: '100',
    markPrice: '100',
    leverage: '10',
    unrealisedPnl: '0',
    liqPrice: '50',
    updatedTime: String(Date.now()),
  };
  const list = (rows: unknown[]) => ({ category: 'linear', list: rows, nextPageCursor: '' });
  const transport = (role: string): Transport => ({
    prepareHttp: async function (request) {
      const prepared = await prepareRecordedHttp.call(this, request);
      const writePath = role === 'page' ? new URL(request.url).pathname : '';
      if (heldWrite && writePath.includes(heldWrite.path)) {
        const held = heldWrite;
        heldWrite = undefined;
        held.entered();
        await held.resume;
      }
      return {
        ...prepared,
        bind(packet) {
          const bound = prepared.bind(packet);
          return {
            ...bound,
            ready() {
              if (beforeWriteReady && writePath.includes(beforeWriteReady.path)) {
                const before = beforeWriteReady.callback;
                beforeWriteReady = undefined;
                before();
              }
              return bound.ready();
            },
          };
        },
      };
    },
    now: () => Date.now(),
    connect: (_url, handlers) => {
      queueMicrotask(handlers.onOpen);
      return {
        send: (text) => {
          const message = JSON.parse(text);
          if (message.op === 'auth' || message.op === 'subscribe') {
            queueMicrotask(() =>
              handlers.onMessage(
                JSON.stringify({
                  op: message.op,
                  success: true,
                  ret_msg: '',
                  req_id: message.req_id,
                  conn_id: 'fixture',
                }),
              ),
            );
          }
        },
        close() {},
      };
    },
    request: async ({ method, url, body }) => {
      const parsed = new URL(url);
      const path = parsed.pathname;
      calls.push({ role, method, path, query: parsed.searchParams.toString(), body });
      let result: unknown;
      let retExtInfo: unknown = {};
      switch (path) {
        case '/v5/market/instruments-info':
          if (role === 'page' && catalogue) {
            catalogue.entered();
            await catalogue.resume;
          }
          result = list(
            parsed.searchParams.has('status')
              ? []
              : [
                  {
                    symbol: 'BTCUSDT',
                    status: 'Trading',
                    contractType: 'LinearPerpetual',
                    baseCoin: 'BTC',
                    quoteCoin: 'USDT',
                    settleCoin: 'USDT',
                    priceFilter: { tickSize: '0.1' },
                    lotSizeFilter: { qtyStep: '0.001', minOrderQty: '0.001', maxOrderQty: '120' },
                  },
                ],
          );
          break;
        case '/v5/market/tickers':
          result = list([
            {
              symbol: 'BTCUSDT',
              lastPrice: '100',
              markPrice: '100',
              indexPrice: '100',
              bid1Price: '99.9',
              ask1Price: '100.1',
            },
          ]);
          break;
        case '/v5/account/info':
          result = { marginMode: 'REGULAR_MARGIN', unifiedMarginStatus: 6 };
          break;
        case '/v5/account/wallet-balance':
          result = list([
            {
              accountType: 'UNIFIED',
              totalEquity: '10000',
              totalWalletBalance: '10000',
              totalMarginBalance: '10000',
              totalAvailableBalance: '10000',
              totalInitialMargin: '0',
              totalPerpUPL: '0',
              coin: [],
            },
          ]);
          break;
        case '/v5/account/fee-rate':
          result = list([]);
          break;
        case '/v5/position/list':
          result = list([position]);
          break;
        case '/v5/order/realtime':
          result = list(cancelled ? [] : [original]);
          break;
        case '/v5/order/history':
          result = list([]);
          break;
        case '/v5/order/cancel-batch':
          cancelled = true;
          result = list([{ orderId: original.orderId }]);
          retExtInfo = { list: [{ code: 0, msg: 'OK' }] };
          break;
        case '/v5/position/trading-stop':
          afterAdd();
          result = {};
          break;
        case '/v5/order/amend':
          if (amendRefused) {
            return {
              status: 200,
              body: new TextEncoder().encode(
                JSON.stringify({
                  retCode: 110060,
                  retMsg: 'Under full TP/SL mode, it is not allowed to modify TP/SL',
                  result: {},
                  retExtInfo: {},
                }),
              ),
            };
          }
          original.triggerPrice = JSON.parse(body ?? '{}').triggerPrice;
          result = { orderId: original.orderId, orderLinkId: '' };
          break;
        default:
          throw new Error(`Unexpected fixture request ${method} ${path}`);
      }
      return {
        status: 200,
        body: new TextEncoder().encode(JSON.stringify({ retCode: 0, retMsg: 'OK', result, retExtInfo })),
      };
    },
    setTimeout,
    clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
  });
  let available = true;
  let refusesWriteSigning = false;
  let availabilityChanged: (available: boolean) => void = () => {};
  const signer: RemoteSigner = {
    accountName: 'fixture',
    sign: async (request) => {
      if (!request.wsAuth) throw new Error('Expected a Bybit HMAC signing statement');
      return {
        id: request.id,
        wsAuthSignature: createHmac('sha256', 'fixture-secret').update(request.wsAuth.toSign).digest('hex'),
      };
    },
    isAvailable: () => available,
    onAvailabilityChange: (listener) => {
      availabilityChanged = listener;
      return () => {};
    },
  };
  let transportIndex = 0;
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport(() => transport(transportIndex++ === 0 ? 'source' : 'page'));
  const source = new RustEngineExchange(
    'bybit',
    { key: 'fixture-key', secret: '', remoteSigner: signer },
    new FrameStore(),
  );
  cleanup.push(() => source.dispose());
  await source.start();
  const pageSigner: RemoteSigner = {
    ...signer,
    sign: async (request) =>
      refusesWriteSigning && request.wsAuth?.toSign.includes('"category":"linear"')
        ? { id: request.id, error: 'Signing provider is unavailable' }
        : signer.sign(request),
  };
  const page = new RustEngineExchange(
    'bybit',
    {
      // Its own account, id and key: the same account's next engine still holds an order this one left unanswered.
      accountId: `fixture-${(accountsBuilt += 1)}`,
      key: `fixture-key-${accountsBuilt}`,
      ...(localPage ? { secret: 'fixture-secret' } : { secret: '', remoteSigner: pageSigner }),
      workerMirror: true,
      publicDataOnly: false,
    },
    new FrameStore(),
  );
  cleanup.push(() => {
    source.onFrame = undefined;
    page.dispose();
  });
  await page.frameFedReady;
  source.onFrame = (bytes, snapshot) => page.ingestSourceFrame(bytes, snapshot === true);
  const snapshot = source.snapshotFrame();
  if (!snapshot) throw new Error('Missing source snapshot');
  page.ingestSourceFrame(snapshot, true);
  const rpc: string[] = [];
  page.on('callMethod', (event: { method: string; requestId: string }) => {
    rpc.push(event.method);
    page.emitter.emit('callMethod:done', {
      requestId: event.requestId,
      success: false,
      result: { name: 'Error', message: 'verifying', outcome: 'notSent' },
    });
  });
  await vi.waitFor(() => {
    expect(page.store.orders.some((order) => order.id === original.orderId)).toBe(true);
    expect(page.appliedSections.markets && page.store.loaded.markets).toBe(true);
  });
  const order = page.store.orders.find((row) => row.id === original.orderId);
  if (!order) throw new Error('Missing protective fixture order');
  calls.length = 0;
  return {
    page,
    source,
    rpc,
    calls,
    order,
    edit: () => page.updateOrder({ order, update: { price: kind === 'StopLoss' ? 95 : 115 } }),
    /** Across the price: the stop becomes a take profit, or the other way round. */
    cross: () => page.updateOrder({ order, update: { price: kind === 'StopLoss' ? 115 : 95 } }),
    refuseWriteSigning: () => {
      refusesWriteSigning = true;
    },
    disableSigner: () => {
      available = false;
      availabilityChanged(false);
    },
    afterAdd: (callback: () => void) => {
      afterAdd = callback;
    },
    bindOwner: (value: Owner = { ownerId: 'A', generation: 1 }) => {
      owner = value;
      page.setWorkerOwner(() => owner);
    },
    changeOwner: (value: Owner) => {
      owner = value;
    },
    refuseAmend: () => {
      amendRefused = true;
    },
    pauseWrite: (path: string) => {
      const entered = Promise.withResolvers<void>();
      const resumed = Promise.withResolvers<void>();
      heldWrite = { path, entered: entered.resolve, resume: resumed.promise };
      return { entered: entered.promise, resume: resumed.resolve };
    },
    beforeWriteReady: (path: string, callback: () => void) => {
      beforeWriteReady = { path, callback };
    },
    // Public catalogue startup is independent of the private proof/write path.
    pageCalls: () => calls.filter((call) => call.role === 'page' && !call.path.startsWith('/v5/market/')),
    writes: () => calls.filter((call) => call.role === 'page' && call.method === 'POST'),
  };
}

describe('Bybit frame-fed COSIGNED protective edits (real WASM)', () => {
  it('waits for the page catalogue even when source markets and orders are loaded', async () => {
    let entered = () => {};
    let release = () => {};
    const started = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const resume = new Promise<void>((resolve) => {
      release = resolve;
    });
    const fixture = await account('StopLoss', 'Partial', true, { entered, resume });
    await started;
    let settled = false;
    const result = fixture.edit().then(
      () => {
        settled = true;
        return 'applied';
      },
      (error: unknown) => {
        settled = true;
        return error;
      },
    );
    try {
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(fixture.page.store.loaded.markets).toBe(true);
      expect(settled).toBe(false);
      expect(fixture.writes()).toEqual([]);
    } finally {
      release();
    }
    await expect(result).resolves.toBe('applied');
    expect(fixture.writes().map((call) => call.path)).toEqual(['/v5/order/amend']);
  }, 15_000);

  for (const localPage of [false, true]) {
    const where = `on a ${localPage ? 'local' : 'remote'} page`;
    it(`refuses an initially unavailable owner ${where}`, async () => {
      const fixture = await account('StopLoss', 'Partial', localPage);
      fixture.bindOwner();
      fixture.changeOwner(undefined);
      await expect(fixture.edit()).rejects.toMatchObject({ outcome: 'notSent' });
      expect(fixture.writes()).toEqual([]);
    }, 15_000);
    for (const [edit, path] of [
      ['edit', '/order/amend'],
      ['cross', '/position/trading-stop'],
    ] as const) {
      for (const transition of ['B', 'ABA', 'unavailable', 'unchanged'] as const) {
        it(`fences ${path} preparation across owner ${transition} ${where}`, async () => {
          const fixture = await account('StopLoss', 'Partial', localPage);
          fixture.bindOwner();
          const gate = fixture.pauseWrite(path);
          const result = fixture[edit]().catch((error: unknown) => error);
          try {
            await gate.entered;
            if (transition !== 'unchanged') fixture.changeOwner({ ownerId: 'B', generation: 2 });
            if (transition === 'ABA') fixture.changeOwner({ ownerId: 'A', generation: 3 });
            if (transition === 'unavailable') fixture.changeOwner(undefined);
          } finally {
            gate.resume();
          }
          if (transition === 'unchanged') {
            await expect(result).resolves.toBeInstanceOf(Array);
            expect(fixture.writes()[0]?.path).toBe(`/v5${path}`);
          } else {
            await expect(result).resolves.toMatchObject({ outcome: 'notSent' });
            expect(fixture.writes()).toEqual([]);
            expect(fixture.page.store.orders).toContainEqual(fixture.order);
          }
        }, 15_000);
      }
      it(`rechecks owner after ${path} readiness ${where}`, async () => {
        const fixture = await account('StopLoss', 'Partial', localPage);
        fixture.bindOwner();
        fixture.beforeWriteReady(path, () => fixture.changeOwner({ ownerId: 'B', generation: 2 }));
        await expect(fixture[edit]()).rejects.toMatchObject({ outcome: 'notSent' });
        expect(fixture.writes()).toEqual([]);
      }, 15_000);
    }
    it(`leaves the old stop open when the owner changes after the new order ${where}`, async () => {
      const fixture = await account('StopLoss', 'Partial', localPage);
      fixture.bindOwner();
      fixture.afterAdd(() => fixture.changeOwner({ ownerId: 'B', generation: 2 }));
      await expect(fixture.cross()).rejects.toMatchObject({
        outcome: 'unknown',
        message: expect.stringContaining(
          'Your BTCUSDT stop was not cancelled, because Bybit didn’t confirm the new take profit, which may still be open',
        ),
      });
      expect(fixture.writes().map((call) => call.path)).toEqual(['/v5/position/trading-stop']);
      expect(fixture.page.store.orders).toContainEqual(fixture.order);
      await expect(
        fixture.page.placeOrder({
          symbol: 'BTCUSDT',
          side: OrderSide.Buy,
          type: OrderType.Limit,
          amount: 1,
          price: 100,
        }),
      ).rejects.toThrow('An earlier order hasn’t been confirmed');
    }, 15_000);
  }
  for (const kind of ['StopLoss', 'TakeProfit'] as const) {
    const [moved, crossed] = kind === 'StopLoss' ? ['95', '115'] : ['115', '95'];
    it(`amends a local ${kind} while an unrelated source signer is unavailable`, async () => {
      const fixture = await account(kind, 'Partial', true);
      fixture.disableSigner();
      await expect(fixture.source.readPositions()).rejects.toThrow('Signing provider');
      await expect(fixture.edit()).resolves.toEqual(['protective-1']);
      expect(fixture.pageCalls().map((call) => call.path)).toEqual(['/v5/order/amend']);
      expect(fixture.rpc).toEqual([]);
    }, 15_000);
    it(`refuses a ${kind} edit when signing is unavailable`, async () => {
      const fixture = await account(kind);
      fixture.disableSigner();
      await expect(fixture.edit()).rejects.toMatchObject({ outcome: 'notSent' });
      expect(fixture.writes()).toEqual([]);
    }, 15_000);
    it(`refuses a ${kind} edit when the signer refuses despite advertising availability`, async () => {
      const fixture = await account(kind);
      fixture.refuseWriteSigning();
      await expect(fixture.edit()).rejects.toMatchObject({ outcome: 'notSent' });
      expect(fixture.writes()).toEqual([]);
      expect(fixture.page.store.orders).toContainEqual(fixture.order);
    }, 15_000);
    it(`amends ${kind} in place with one request`, async () => {
      const fixture = await account(kind);
      await expect(fixture.edit()).resolves.toEqual(['protective-1']);
      expect(fixture.pageCalls().map((call) => call.body)).toEqual([
        `{"category":"linear","symbol":"BTCUSDT","orderId":"protective-1","triggerPrice":"${moved}"}`,
      ]);
      expect(fixture.rpc).toEqual([]);
    }, 15_000);
    it(`leaves ${kind} unchanged when Bybit refuses the amend`, async () => {
      const fixture = await account(kind);
      fixture.refuseAmend();
      await expect(fixture.edit()).rejects.toMatchObject({
        outcome: 'rejected',
        venueCode: '110060',
        message: expect.stringContaining(`Your BTCUSDT ${kind === 'StopLoss' ? 'stop' : 'take profit'} is unchanged`),
      });
      expect(fixture.pageCalls().map((call) => call.path)).toEqual(['/v5/order/amend']);
      expect(fixture.page.store.orders).toContainEqual(fixture.order);
    }, 15_000);
    it(`adds the new order before it cancels a ${kind} moved across the price`, async () => {
      const fixture = await account(kind);
      await expect(fixture.cross()).resolves.toBeInstanceOf(Array);
      expect(fixture.pageCalls().map((call) => [call.path, call.body])).toEqual([
        [
          '/v5/position/trading-stop',
          kind === 'StopLoss'
            ? `{"category":"linear","symbol":"BTCUSDT","positionIdx":0,"tpslMode":"Partial","takeProfit":"${crossed}","tpTriggerBy":"LastPrice","tpSize":"7"}`
            : `{"category":"linear","symbol":"BTCUSDT","positionIdx":0,"tpslMode":"Partial","stopLoss":"${crossed}","slTriggerBy":"MarkPrice","slSize":"7"}`,
        ],
        ['/v5/order/cancel-batch', '{"category":"linear","request":[{"symbol":"BTCUSDT","orderId":"protective-1"}]}'],
      ]);
      expect(fixture.rpc).toEqual([]);
    }, 15_000);
  }
  it('leaves the old stop open when the signer is lost after the new order', async () => {
    const fixture = await account('StopLoss');
    fixture.afterAdd(() => fixture.disableSigner());
    await expect(fixture.cross()).rejects.toThrow(
      'Your new BTCUSDT take profit is set, but Bybit didn’t cancel the old stop, which may still be open.',
    );
    expect(fixture.writes().map((call) => call.path)).toEqual(['/v5/position/trading-stop']);
    expect(fixture.page.store.orders).toContainEqual(fixture.order);
  }, 15_000);
  it('sends nothing after the page is retired while the edit is prepared', async () => {
    const fixture = await account('StopLoss');
    const gate = fixture.pauseWrite('/order/amend');
    const result = fixture.edit().catch((error: unknown) => error);
    await gate.entered;
    fixture.page.dispose();
    gate.resume();
    await result;
    expect(fixture.writes()).toEqual([]);
  }, 15_000);
  it('edits Full TP/SL with one trading-stop request', async () => {
    const fixture = await account('StopLoss', 'Full');
    await expect(fixture.edit()).resolves.toEqual([]);
    expect(fixture.pageCalls().map((call) => call.path)).toEqual(['/v5/position/trading-stop']);
  }, 15_000);
});
