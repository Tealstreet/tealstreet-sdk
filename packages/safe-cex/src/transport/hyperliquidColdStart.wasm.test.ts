// @vitest-environment node
import type { EngineEvent, HttpPacket, Transport } from '@tealstreet/safe-cex-wasm/host';

import { setImmediate } from 'node:timers';
import { deflateRawSync } from 'node:zlib';

import { IDBFactory } from 'fake-indexeddb';
import { afterEach, expect, it, vi } from 'vitest';

import { EngineHost } from '@tealstreet/safe-cex-wasm/host';
import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { prepareRecordedHttp } from '../__tests__/support/managedHttp';
import { loadNodeEngine } from '../exchanges/rust/loadNodeEngine';
import { FrameStore } from '../store/frameStore';
import { withRequestsLog } from './requestsLog';

// Ordinary account reads the venue stages before creating their HTTP context.
const STAGED_TYPES = new Set(['userRole', 'userAbstraction', 'clearinghouseState', 'frontendOpenOrders', 'userFees']);
// One shared 1,200-weight/min egress refills about 20 s per engine census; measured
// fake-timer completion was 55.5 s, 153 s and 239 s, positions 8.6 s, 34.5 s and 58.8 s.
const COMPLETE_WITHIN_MS: Record<number, number> = { 4: 60_000, 8: 165_000, 12: 255_000 };
const POSITIONS_WITHIN_MS: Record<number, number> = { 8: 40_000, 12: 65_000 };
const DEXES = ['xyz', 'flx', 'vntl', 'hyna', 'km', 'abcd', 'cash', 'para', 'mkts', 'io'];
const hosts: EngineHost[] = [];
const transports: Transport[] = [];
afterEach(async () => {
  hosts.splice(0).forEach((host) => host.dispose());
  transports.splice(0).forEach((transport) => transport.dispose?.());
  await flushDatabase();
  vi.useRealTimers();
  vi.unstubAllGlobals();
}, 30_000);
let pendingDatabaseTasks = 0;
const flushDatabase = async () => {
  // Settle fake IDB's real tasks before advancing virtual deadlines; a fixed
  // number of turns imposes artificial storage latency on a large read wave.
  let quietTurns = 0;
  for (let i = 0; i < 10_000; i++) {
    await new Promise<void>((resolve) => setImmediate(resolve));
    quietTurns = pendingDatabaseTasks === 0 ? quietTurns + 1 : 0;
    if (quietTurns === 2) return;
  }
  throw new Error('IndexedDB task queue did not settle');
};
const state = (account = 0, dex = '') => ({
  assetPositions: [
    {
      position: {
        coin: dex ? `${dex}:BTC` : 'BTC',
        szi: '2',
        entryPx: '100',
        positionValue: '200',
        unrealizedPnl: '0',
        liquidationPx: '50',
        marginUsed: '20',
        leverage: { type: 'cross', value: 10 },
      },
    },
  ],
  marginSummary: { accountValue: String(1000 + account), totalMarginUsed: '0' },
  time: Date.now(),
});

it.each<[number, number, boolean, boolean]>([
  [4, 0, false, true],
  [4, 8000, false, true],
  [8, 0, false, false],
  [8, 0, true, false],
  [8, 0, true, true],
  [12, 0, false, false],
  [12, 0, true, false],
])(
  '%i cold engines complete every private scope (%i ms role response; candle=%s; amend=%s)',
  async (engineCount, roleLatencyMs, withCandle, withAmend) => {
    vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
    vi.setSystemTime(1_000_000);
    vi.stubGlobal('indexedDB', new IDBFactory());
    pendingDatabaseTasks = 0;
    vi.stubGlobal('setImmediate', (callback: (...args: unknown[]) => void, ...args: unknown[]) => {
      pendingDatabaseTasks += 1;
      return setImmediate(() => {
        try {
          callback(...args);
        } finally {
          pendingDatabaseTasks -= 1;
        }
      });
    });
    const { WasmEngine } = await loadNodeEngine();
    const startedAt = Date.now();
    const stores: FrameStore[] = [];
    const events: EngineEvent[] = [];
    const loadedAt = Array<number>(engineCount).fill(0);
    const connectCounts = Array<number>(engineCount).fill(0);
    const sends: Array<{
      account: number;
      type: string;
      dex: string;
      at: number;
      readClass?: HttpPacket['readClass'];
    }> = [];
    const completed: typeof sends = [];
    const deliveries: Array<(frame: unknown) => void> = [];
    let amendAt: number | undefined;
    let amendIndex = 0;
    let amendResult: unknown;
    // The stops the first account has open: a move keeps the old one until a list shows the new one (TEAL-1158).
    const stops = new Map<number, { triggerPx: string; cloid?: string }>();
    let amendError: unknown;
    let candleError: unknown;
    let candleDone = false;
    // Shared staging is observed at the host seam: calls, held grants and the cross-engine peak.
    const issuanceCalls = Array<number>(engineCount).fill(0);
    const heldSlots = Array<number>(engineCount).fill(0);
    const unstagedSends: string[] = [];
    let activeSlots = 0;
    let peakSlots = 0;
    for (let account = 0; account < engineCount; account++) {
      // Separate module state models account worker realms sharing only IndexedDB.
      vi.resetModules();
      const { createEngineTransport } = await import('./engine');
      const key =
        account === 0 ? '0x7e5f4552091a69125d5dfcb7b8c2659029395bdf' : `0x${(account + 1).toString(16).repeat(40)}`;
      const store = new FrameStore();
      stores.push(store);
      const applier = store;
      const raw: Transport = {
        now: () => Date.now(),
        setTimeout: (callback, ms) => setTimeout(callback, ms),
        clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
        prepareHttp: prepareRecordedHttp,
        async request(request) {
          request.signal?.throwIfAborted();
          if (request.url.endsWith('/exchange')) {
            const { action } = JSON.parse(request.body!);
            sends.push({
              account,
              type: action.type,
              dex: '',
              at: Date.now() - startedAt,
              readClass: request.readClass,
            });
            if (action.type === 'order') {
              const [{ c: cloid, t }] = action.orders;
              stops.set(10, { triggerPx: t.trigger.triggerPx, cloid });
            }
            if (action.type === 'cancel') action.cancels.forEach((row: { o: number }) => stops.delete(row.o));
            return {
              status: 200,
              headers: '',
              body: new TextEncoder().encode(
                JSON.stringify({
                  status: 'ok',
                  response: {
                    type: action.type,
                    data: { statuses: action.type === 'cancel' ? ['success'] : [{ resting: { oid: 10 } }] },
                  },
                }),
              ),
            };
          }
          expect(request.url).toBe('https://api.hyperliquid.xyz/info');
          const { type, dex = '' } = JSON.parse(request.body!);
          sends.push({ account, type, dex, at: Date.now() - startedAt, readClass: request.readClass });
          if (STAGED_TYPES.has(type) && request.readClass !== 'critical' && heldSlots[account] === 0)
            unstagedSends.push(`${account}/${type}/${dex}`);
          let body: unknown;
          switch (type) {
            case 'metaAndAssetCtxs':
              body = [
                { universe: [{ name: dex ? `${dex}:BTC` : 'BTC', szDecimals: 5, maxLeverage: 20 }] },
                [{ midPx: '100', markPx: '100', oraclePx: '100', prevDayPx: '90' }],
              ];
              break;
            case 'perpDexs':
              body = [null, ...DEXES.map((name) => ({ name }))];
              break;
            case 'userRole':
              if (roleLatencyMs) await new Promise<void>((resolve) => setTimeout(resolve, roleLatencyMs));
              body = { role: 'user' };
              break;
            case 'userAbstraction':
              body = 'disabled';
              break;
            case 'userFees':
              body = { userCrossRate: '0.00045', userAddRate: '0.00015' };
              break;
            case 'maxBuilderFee':
              body = 30;
              break;
            case 'referral':
              body = { referredBy: { referrer: '0xb2f44d7297312f52e599591b0038d702d3248c3e', code: 'TEALSTREET' } };
              break;
            case 'clearinghouseState':
              expect(JSON.parse(request.body!).user).toBe(key);
              body = state(account, dex);
              break;
            case 'orderStatus':
              // Full REST orderStatus rows include child/grouping proof, unlike WsBasicOrder:
              // https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#query-order-status
              body = {
                status: 'order',
                order: {
                  order: {
                    coin: 'BTC',
                    oid: 9,
                    side: 'A',
                    limitPx: '80',
                    origSz: '1',
                    sz: '1',
                    orderType: 'Stop Market',
                    triggerPx: '80',
                    reduceOnly: true,
                    children: [],
                    isPositionTpsl: false,
                    isTrigger: true,
                  },
                  status: 'open',
                },
              };
              break;
            case 'frontendOpenOrders':
              expect(JSON.parse(request.body!).user).toBe(key);
              body = [
                {
                  coin: dex ? `${dex}:BTC` : 'BTC',
                  oid: 10_000 + account * 100 + ['', ...DEXES].indexOf(dex),
                  side: 'B',
                  limitPx: '90',
                  origSz: '0.1',
                  sz: '0.1',
                  orderType: 'Limit',
                  tif: 'Gtc',
                },
                ...(account === 0 && !dex ? [...stops] : []).map(([oid, { triggerPx, cloid }]) => ({
                  coin: 'BTC',
                  oid,
                  cloid,
                  side: 'A',
                  limitPx: triggerPx,
                  triggerPx,
                  origSz: '1',
                  sz: '1',
                  reduceOnly: true,
                  orderType: 'Stop Market',
                  isTrigger: true,
                  isPositionTpsl: false,
                  children: [],
                })),
              ];
              break;
            default:
              throw new Error(`Unexpected startup read ${type}`);
          }
          request.signal?.throwIfAborted();
          completed.push({ account, type, dex, at: Date.now() - startedAt });
          return { status: 200, headers: '', body: new TextEncoder().encode(JSON.stringify(body)) };
        },
        connect(_url, handlers) {
          connectCounts[account] += 1;
          let closed = false;
          const deliver = (value: unknown) => {
            if (!closed) handlers.onMessage(JSON.stringify(value));
          };
          deliveries[account] = deliver;
          let publicTimer: ReturnType<typeof setTimeout>;
          const markFrame = {
            channel: 'fastAssetCtxs',
            data: deflateRawSync(JSON.stringify({ BTC: { midPx: '100', markPx: '100' } })).toString('base64'),
          };
          const publicPulse = () => {
            if (closed) return;
            deliver({ channel: 'allMids', data: { mids: { BTC: '100' } } });
            deliver(markFrame);
            publicTimer = setTimeout(publicPulse, 5000);
          };
          queueMicrotask(() => {
            if (!closed) handlers.onOpen();
            publicPulse();
          });
          return {
            close: () => {
              closed = true;
              clearTimeout(publicTimer);
            },
            send(text) {
              const sent = JSON.parse(text);
              queueMicrotask(() => {
                if (sent.method === 'subscribe') {
                  deliver({ channel: 'subscriptionResponse', data: sent });
                  if (sent.subscription.type === 'clearinghouseState')
                    deliver({
                      channel: 'clearinghouseState',
                      data: {
                        dex: sent.subscription.dex ?? '',
                        clearinghouseState: state(account, sent.subscription.dex ?? ''),
                      },
                    });
                } else if (sent.method === 'ping') {
                  deliver({ channel: 'pong' });
                  deliver({ channel: 'allMids', data: { mids: { BTC: '100' } } });
                }
              });
            },
          };
        },
      };
      const transport = withRequestsLog(
        createEngineTransport('hyperliquid', { key, secret: '' }, raw),
        'hyperliquid',
        () => undefined,
      );
      const issue = transport.backgroundReadAdmission!;
      transport.backgroundReadAdmission = async (url, weight, core, abort) => {
        issuanceCalls[account] += 1;
        const slot = await issue(url, weight, core, abort);
        activeSlots += 1;
        heldSlots[account] += 1;
        peakSlots = Math.max(peakSlots, activeSlots);
        let held = true;
        return {
          remainingMs: () => slot.remainingMs(),
          release: () => {
            if (held) {
              held = false;
              activeSlots -= 1;
              heldSlots[account] -= 1;
            }
            return slot.release();
          },
        };
      };
      transports.push(transport);
      const host = new EngineHost(
        new WasmEngine(
          'hyperliquid',
          JSON.stringify({ key, ...(account === 0 ? { secret: '0x' + '0'.repeat(63) + '1' } : {}) }),
        ),
        transport,
        {
          onFrame: (buffer) => applier.apply(new Frame(buffer)),
          onEvent: (event) => events.push(event),
        },
        { ownsEngine: true },
      );
      hosts.push(host);
      host.start();
    }
    const { createEngineTransport } = await import('./engine');
    const publicTransport = withCandle
      ? createEngineTransport(
          'hyperliquid',
          { key: '', secret: '', publicDataOnly: true },
          {
            connect() {
              throw new Error('Unexpected candle transport socket');
            },
            now: () => Date.now(),
            setTimeout: (callback, ms) => setTimeout(callback, ms),
            clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
            prepareHttp: prepareRecordedHttp,
            async request() {
              return { status: 200, headers: '', body: new TextEncoder().encode('[]') };
            },
          },
        )
      : undefined;
    if (publicTransport) transports.push(publicTransport);
    for (let elapsed = 0; elapsed < COMPLETE_WITHIN_MS[engineCount]; elapsed += 100) {
      await flushDatabase();
      if (withCandle && elapsed === 30_000) {
        void publicTransport!
          .request({
            request: 9999,
            method: 'POST',
            url: 'https://api.hyperliquid.xyz/info',
            headers: {},
            body: JSON.stringify({
              type: 'candleSnapshot',
              req: { coin: 'BTC', interval: '1m', startTime: 0, endTime: 60_000 },
            }),
            timeoutMs: 2000,
            readClass: 'bulk',
            requestClass: 'read',
          })
          .then(
            () => {
              candleDone = true;
            },
            (error) => {
              candleError = error;
            },
          );
      }
      if (withAmend && elapsed === 20_000) {
        expect(completed.filter((row) => row.type === 'frontendOpenOrders').length).toBeLessThan(engineCount * 11);
        stops.set(9, { triggerPx: '80' });
        deliveries[0]({
          channel: 'orderUpdates',
          data: [
            {
              order: {
                coin: 'BTC',
                oid: 9,
                side: 'A',
                limitPx: '80',
                triggerPx: '80',
                origSz: '1',
                sz: '1',
                reduceOnly: true,
                orderType: 'Stop Market',
              },
              status: 'open',
            },
          ],
        });
        amendAt = Date.now() - startedAt;
        amendIndex = sends.length;
        void hosts[0].command({ op: 'amendOrder', id: '9', price: 75 }).then(
          (value) => {
            amendResult = value;
          },
          (error) => {
            amendError = error;
          },
        );
      }
      await vi.advanceTimersByTimeAsync(100);
      hosts.forEach((host) => host.flush());
      stores.forEach((store, i) => {
        if (!loadedAt[i] && Object.values(store.loaded).every(Boolean)) loadedAt[i] = Date.now() - startedAt;
      });
      const allScopesRead = stores.every((_, account) =>
        ['clearinghouseState', 'frontendOpenOrders'].every(
          (type) =>
            new Set(completed.filter((row) => row.account === account && row.type === type).map((row) => row.dex))
              .size === 11,
        ),
      );
      const ancillaryComplete = ['userFees', 'maxBuilderFee'].every(
        (type) => completed.filter((row) => row.type === type).length === engineCount,
      );
      if (allScopesRead && ancillaryComplete && stores.every((store) => Object.values(store.loaded).every(Boolean)))
        break;
    }
    if (withCandle) {
      expect(candleError).toBeUndefined();
      expect(candleDone).toBe(true);
    }
    expect(connectCounts).toEqual(Array(engineCount).fill(1));
    expect(unstagedSends).toEqual([]);
    expect(peakSlots).toBeGreaterThan(0);
    expect(peakSlots).toBeLessThanOrEqual(12);
    // Every engine stages its own census, and returned or expired grants stay bounded.
    for (const calls of issuanceCalls) expect(calls).toBeGreaterThanOrEqual(STAGED_TYPES.size);
    const staged = sends.filter((row) => STAGED_TYPES.has(row.type) && row.readClass !== 'critical').length;
    expect(issuanceCalls.reduce((sum, calls) => sum + calls, 0)).toBeLessThanOrEqual(staged * 2);
    if (withAmend) {
      const nextRead = sends[amendIndex];
      expect(nextRead?.type).toBe('orderStatus');
      expect(nextRead?.readClass).toBe('critical');
      expect(nextRead!.at - amendAt!).toBeLessThan(1500);
      expect(amendError).toBeUndefined();
      expect(amendResult).toBeDefined();
      expect([...stops.keys()]).toEqual([10]);
      expect(stops.get(10)!.triggerPx).toBe('75');
      // A move reads the order list of its own exchange only: eleven would hold up every account's startup.
      const placed = sends.findIndex((row) => row.type === 'order');
      const fenced = sends.slice(placed).filter((row) => row.account === 0 && row.readClass === 'critical');
      expect(fenced.filter((row) => row.type === 'frontendOpenOrders' && row.dex)).toEqual([]);
    }
    expect(sends.length).toBeGreaterThan(0);
    expect(stores.map((store) => store.loaded)).toEqual(
      // Every private scope's census completed cleanly, so each account proves its positions.
      Array.from({ length: engineCount }, () => ({
        markets: true,
        tickers: true,
        balance: true,
        orders: true,
        positions: true,
        positionsComplete: true,
      })),
    );
    // The initial financial census may spend the critical reserve; fees and builder may not.
    for (let account = 0; account < engineCount; account++) {
      for (const type of ['clearinghouseState', 'frontendOpenOrders']) {
        for (const dex of ['', ...DEXES]) {
          const first = sends.find((row) => row.account === account && row.type === type && row.dex === dex)!;
          expect(first.readClass, `${account}/${type}/${dex}`).toBe('reconciliation');
          const reply = completed.find((row) => row.account === account && row.type === type && row.dex === dex)!;
          expect(reply.at, `${account}/${type}/${dex}`).toBeLessThan(COMPLETE_WITHIN_MS[engineCount]);
          const symbol = dex ? `${dex.toUpperCase()}|BTC-PERP` : 'BTC-PERP';
          if (type === 'clearinghouseState')
            expect(stores[account].positions.some((row) => row.symbol === symbol && row.contracts === 2)).toBe(true);
          else
            expect(
              stores[account].orders.some(
                (row) =>
                  row.symbol === symbol && row.id === String(10_000 + account * 100 + ['', ...DEXES].indexOf(dex)),
              ),
            ).toBe(true);
        }
      }
    }
    for (const row of sends.filter(
      (row) =>
        ![
          'clearinghouseState',
          'frontendOpenOrders',
          'userRole',
          'userAbstraction',
          'orderStatus',
          'cancel',
          'order',
        ].includes(row.type),
    ))
      expect(row.readClass).toBe('normal');
    expect(Math.max(...loadedAt)).toBeLessThan(POSITIONS_WITHIN_MS[engineCount] ?? roleLatencyMs + 10_000);
    expect(Date.now() - startedAt).toBeLessThan(COMPLETE_WITHIN_MS[engineCount]);
    expect(stores.map((store) => store.balance.total)).toEqual(Array.from({ length: engineCount }, (_, i) => 1000 + i));
    expect(sends.filter((row) => row.type === 'metaAndAssetCtxs' || row.type === 'perpDexs')).toHaveLength(12);
    for (let account = 0; account < engineCount; account++) {
      const sent = sends.filter((row) => row.account === account);
      expect(sent.filter((row) => row.type === 'userRole')).toHaveLength(1);
      expect(sent.filter((row) => row.type === 'userAbstraction')).toHaveLength(1);
      for (const type of ['userFees', 'maxBuilderFee'])
        expect(completed.filter((row) => row.account === account && row.type === type)).toHaveLength(1);
      for (const type of ['clearinghouseState', 'frontendOpenOrders'])
        expect(
          new Set(completed.filter((row) => row.account === account && row.type === type).map((row) => row.dex)),
        ).toEqual(new Set(['', ...DEXES]));
    }
    expect(
      events.filter(
        (event) => event.code === 'http.request_failed' || event.code === 'request.failed' || event.level === 'error',
      ),
    ).toEqual([]);
  },
  30_000,
);

it('a candle read on the same engine dispatches while staged account reads wait for issuance', async () => {
  vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
  vi.setSystemTime(1_000_000);
  vi.stubGlobal('indexedDB', new IDBFactory());
  pendingDatabaseTasks = 0;
  const { WasmEngine } = await loadNodeEngine();
  vi.resetModules();
  const { createEngineTransport } = await import('./engine');
  const address = '0x7e5f4552091a69125d5dfcb7b8c2659029395bdf';
  const store = new FrameStore();
  const sends: Array<{ type: string; readClass?: HttpPacket['readClass'] }> = [];
  const issuanceWaits: boolean[] = [];
  const raw: Transport = {
    now: () => Date.now(),
    setTimeout: (callback, ms) => setTimeout(callback, ms),
    clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
    prepareHttp: prepareRecordedHttp,
    async request(request) {
      const { type } = JSON.parse(request.body!);
      sends.push({ type, readClass: request.readClass });
      const bodies: Record<string, unknown> = {
        metaAndAssetCtxs: [
          { universe: [{ name: 'BTC', szDecimals: 5, maxLeverage: 20 }] },
          [{ midPx: '100', markPx: '100', oraclePx: '100', prevDayPx: '90' }],
        ],
        perpDexs: [null],
        userRole: { role: 'user' },
        userAbstraction: 'disabled',
        candleSnapshot: [{ t: 0, T: 59_999, s: 'BTC', i: '1m', o: '1', c: '2', h: '3', l: '1', v: '4', n: 5 }],
      };
      if (!(type in bodies)) throw new Error(`Unexpected unstaged read ${type}`);
      return { status: 200, headers: '', body: new TextEncoder().encode(JSON.stringify(bodies[type])) };
    },
    connect(_url, handlers) {
      queueMicrotask(() => handlers.onOpen());
      return { close() {}, send() {} };
    },
  };
  const transport = createEngineTransport('hyperliquid', { key: address, secret: '' }, raw);
  // Shared headroom never frees up, so every staged account read keeps waiting.
  transport.backgroundReadAdmission = (_url, _weight, core) => {
    issuanceWaits.push(core);
    return new Promise(() => undefined);
  };
  transports.push(transport);
  const host = new EngineHost(
    new WasmEngine('hyperliquid', JSON.stringify({ key: address, secret: '0x' + '0'.repeat(63) + '1' })),
    transport,
    { onFrame: (buffer) => store.apply(new Frame(buffer)) },
    { ownsEngine: true },
  );
  hosts.push(host);
  host.start();
  for (let elapsed = 0; elapsed < 10_000 && !issuanceWaits.length; elapsed += 100) {
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(100);
    host.flush();
  }
  expect(store.loaded.markets).toBe(true);
  expect(issuanceWaits).toContain(true);
  let candles: unknown;
  let candleError: unknown;
  void host.command({ op: 'fetchCandles', symbol: 'BTC-PERP', interval: '1m', limit: 1, from: 0, to: 60_000 }).then(
    (value) => {
      candles = value;
    },
    (error) => {
      candleError = error;
    },
  );
  for (let elapsed = 0; elapsed < 2_000 && candles === undefined && candleError === undefined; elapsed += 100) {
    await flushDatabase();
    await vi.advanceTimersByTimeAsync(100);
    host.flush();
  }
  expect(candleError).toBeUndefined();
  expect(candles).toHaveLength(1);
  expect(sends.filter((row) => row.type === 'candleSnapshot')).toEqual([{ type: 'candleSnapshot', readClass: 'bulk' }]);
  expect(sends.some((row) => ['clearinghouseState', 'frontendOpenOrders'].includes(row.type))).toBe(false);
}, 30_000);
