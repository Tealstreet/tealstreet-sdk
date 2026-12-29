import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import type { GatewaySocket } from '../auto-stop/gateway';

import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { MemoryPreprocessStore } from '@tealstreet/cli-core';
import { recordSpikeEvent } from '../audit-log';
import { autoStopLeaseKey } from '../auto-stop/lease';
import { setSpikeEngineHostClass } from './core';
import { startSpikeTriggers } from './index';
import { createSpikeLeftBehind } from './left-behind';

const rule = vi.hoisted(() => ({ id: 'r1', account: 'main', symbol: 'BTCUSDT', armed: true }));
const stop = { id: 'sl-1', symbol: 'BTCUSDT', side: 'sell', type: 'stop_market', status: 'open', reduceOnly: true };
const orders = vi.hoisted(() => ({
  market: vi.fn(async () => ({ ids: ['o1'], sent: 1 })),
  cancel: vi.fn(async () => undefined),
  refusal: () => undefined,
  closeRefusal: () => undefined,
  describeError: (error: Error) => ({ reason: error.message, mayHaveTakenEffect: false }),
}));

vi.mock('../audit-log', async (original) => ({
  ...(await original<typeof import('../audit-log')>()),
  recordSpikeEvent: vi.fn(),
}));
vi.mock('../enforced-risk-settings', async (original) => ({
  ...(await original<typeof import('../enforced-risk-settings')>()),
  enforcedRiskSettingsCurrent: () => true,
  readSpikeSettings: () => ({ spikeTriggers: { rules: [rule] }, revision: 1 }),
  refreshEnforcedRiskSettings: vi.fn(),
}));
vi.mock('./claims', () => ({ claimSpikeFiring: async () => 'landed', readSpikeFirings: async () => ({}) }));
vi.mock('./election', () => ({
  createSpikeElection: () => ({
    read: () => ({ standing: 'holder', takeover: false }),
    noteFrame: () => undefined,
    release: () => undefined,
    leadsBrowser: () => true,
  }),
}));
vi.mock('./orders', () => ({ createCliSpikeOrders: () => orders }));

/** Sends one full close on its first tick, and says nothing itself. */
class OneClose {
  sent = false;
  call(input: string) {
    const { op } = (JSON.parse(input) as { call: { op: string } }).call;
    const action = { kind: 'close', positionSide: 'long', symbol: 'BTCUSDT', side: 'sell', size: 1 };
    const steps =
      op === 'tick' && !this.sent
        ? [
            {
              step: 'send',
              id: 1,
              ruleId: 'r1',
              firingId: 'f1',
              account: 'main',
              action: { ...action, execution: { style: 'market' } },
            },
          ]
        : [];
    if (steps.length > 0) this.sent = true;
    return JSON.stringify({ steps, nextWake: null, watchedSymbols: ['BTCUSDT'], unfinished: [] });
  }
  free() {}
}

const accountConfig = { exchange: 'bybit', name: 'main', apiKey: 'k', apiSecret: 's' } as ExchangeAccountConfig;

const market = { symbol: 'BTCUSDT', precision: { amount: 0.001, price: 0.1 }, limits: { amount: { min: 0.001 } } };
const run = (loaded: object) => {
  const long = { symbol: 'BTCUSDT', side: 'long', contracts: 1, extra: { contractsNative: 1 } };
  const store = {
    orders: [stop],
    positions: [long] as object[],
    markets: [market],
    marketsBySymbol: { BTCUSDT: market },
    tickers: [],
    options: { isHedged: false },
    loaded: { orders: true, positions: true, positionsComplete: true },
    socketHealth: { publicCloseCountTotal: 0 },
    subscribe: () => () => undefined,
    subscribeTickerReceipts: () => () => undefined,
  };
  const exchange = {
    name: 'bybit',
    capabilities: { fillHistory: true },
    engineCapabilities: { fillHistory: true },
    store,
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    setTickerReceipts: vi.fn(),
    fetchHistoricalFills: vi.fn(async () => [{ orderId: 'o1', qty: 1, price: 100 }]),
  };
  orders.market.mockImplementation(async () => {
    Object.assign(store, { positions: [], loaded: { ...store.loaded, ...loaded } });
    return { ids: ['o1'], sent: 1 };
  });
  const warned: string[] = [];
  const ignore = () => undefined;
  const end = startSpikeTriggers(
    {
      accounts: () => [{ name: 'main', exchange: exchange as unknown as ExchangeLike, accountConfig }],
      out: { printInfo: ignore, printSuccess: ignore, printWarning: (text) => void warned.push(text) },
      limits: new MemoryPreprocessStore(),
    },
    {
      send: () => true,
      subscribeFrames: () => ignore,
      subscribeStatus: () => ignore,
      status: () => 'authed',
    } as unknown as GatewaySocket,
    'cli-device',
  );
  return { warned, end, store };
};

beforeEach(() => {
  vi.useFakeTimers();
  vi.clearAllMocks();
  orders.cancel.mockResolvedValue(undefined);
  setSpikeEngineHostClass(OneClose);
});
afterEach(() => {
  setSpikeEngineHostClass(undefined);
  vi.useRealTimers();
});

const says = 'Spike rule: BTCUSDT long: ';

it('prints and logs the market, the side and why when a refused cancel leaves the stops open', async () => {
  orders.cancel.mockRejectedValue(new Error('Order is locked'));
  const { warned, end } = run({});
  await vi.advanceTimersByTimeAsync(30_000);
  end();
  const text = `${says}the position is closed, but its stops couldn’t be cancelled (Order is locked). Cancel them yourself.`;
  expect(orders.cancel).toHaveBeenCalledTimes(1);
  expect(warned).toEqual([`[main] ${text}`]);
  expect(recordSpikeEvent).toHaveBeenCalledExactlyOnceWith('main', text, { ok: false });
});

it('prints and logs that the stops were kept when no list proves the side flat', async () => {
  const { warned, end } = run({ positionsComplete: false });
  await vi.advanceTimersByTimeAsync(30_000);
  end();
  const text = `${says}we couldn’t confirm that the position closed, so its stops were kept. Check your position and open orders.`;
  expect(orders.market).toHaveBeenCalledTimes(1);
  expect(orders.cancel).not.toHaveBeenCalled();
  expect(warned).toEqual([`[main] ${text}`]);
  expect(recordSpikeEvent).toHaveBeenCalledExactlyOnceWith('main', text, { ok: false });
});

it('cancels them and prints nothing once a current list proves it', async () => {
  const { warned, end, store } = run({});
  orders.cancel.mockImplementation(async () => void (store.orders = []));
  await vi.advanceTimersByTimeAsync(30_000);
  end();
  expect(orders.cancel).toHaveBeenCalledExactlyOnceWith([stop]);
  expect(warned).toEqual([]);
});

it('holds what an earlier session left open until a current list of the orders has come', async () => {
  const message = { key: 'trade.kept', params: {}, text: 'kept' };
  createSpikeLeftBehind(autoStopLeaseKey(accountConfig)!, 'cli-earlier').save([
    { firingId: 'f0', claimed: true, message: null, resting: [], stops: { orderIds: ['sl-1'], message } },
  ]);
  const { warned, end, store } = run({});
  orders.market.mockResolvedValue({ ids: [], sent: 1 });
  store.orders = [];
  Object.assign(store.loaded, { ordersStale: true });
  await vi.advanceTimersByTimeAsync(20_000);
  expect(warned).toEqual([]);
  store.orders = [stop];
  Object.assign(store.loaded, { ordersStale: false });
  await vi.advanceTimersByTimeAsync(2_000);
  end();
  expect(warned).toEqual(['[main] kept']);
});
