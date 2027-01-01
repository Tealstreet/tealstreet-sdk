import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import type { SpikeEngineHostClass } from '@tealstreet/script-api-core/src/order/spikeTriggers/wasmEngine';
import type { GatewayFrame, GatewaySocket, GatewayStatus } from '../auto-stop/gateway';

import { rmSync } from 'node:fs';

import * as engine from '@tealstreet/safe-cex-wasm/node';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('../auth', () => ({
  getAuthState: vi.fn(() => ({ state: 'signed_in', userId: 'user-1' })),
  getProxyTokenFromConfig: vi.fn(() => 'proxy-token'),
  getTealstreetApiBaseUrl: vi.fn(() => 'http://localhost:3000'),
}));

import { MemoryPreprocessStore } from '@tealstreet/cli-core';
import { setEnforcedRiskPolicy } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { priceGapMs } from '@tealstreet/script-api-core/src/order/spikeTriggers/priceAge';
import { armSpikeRule, saveSpikeDraft } from '@tealstreet/script-api-core/src/order/spikeTriggers/rules';
import { autoStopLeaseKey } from '../auto-stop/lease';
import {
  __resetEnforcedRiskSettingsForTest,
  confirmEnforcedRiskSettings,
  enforcedRiskSettingsConfirmed,
  refreshEnforcedRiskSettings,
} from '../enforced-risk-settings';
import { getStoragePath, selectStorageOwner } from '../storage-context';
import { setSpikeEngineHostClass } from './core';
import { spikeStandings, startSpikeTriggers } from './index';

/** One rule end to end on the real Rust engine: price in, claim, order out. Run with SAFE_CEX_WASM_TESTS=1. */

const wasm = engine as unknown as {
  SpikeEngineHost: SpikeEngineHostClass;
  enforcedRiskCall: (op: string, input: string) => string;
};

const CLI = 'cli-device';
const accountConfig = { exchange: 'bybit', name: 'main', apiKey: 'AbCdEf123', apiSecret: 's' } as ExchangeAccountConfig;
const accountKey = autoStopLeaseKey(accountConfig)!;

const fakeGateway = (holder: string) => {
  const frames = new Set<(frame: GatewayFrame) => void>();
  return {
    send: (frame: GatewayFrame) => {
      if (frame.type === 'lease.claim')
        setTimeout(() => {
          for (const listener of [...frames])
            listener({ type: 'lease.state', account: frame.account, holder, expiresInMs: 8_000 });
        }, 20);
      return true;
    },
    subscribeFrames: (_prefix: string, listener: (frame: GatewayFrame) => void) => {
      frames.add(listener);
      return () => frames.delete(listener);
    },
    subscribeStatus: () => () => undefined,
    status: (): GatewayStatus => 'authed',
    restart: () => undefined,
  } as unknown as GatewaySocket;
};

const market = {
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 1_000 } },
  contractSize: 1,
};

const fakeVenue = (engineCapabilities: { fillHistory: boolean }) => {
  type Receipt = { symbol: string; last: number; lastIsTrade: boolean; lastReported: boolean };
  const listeners = new Set<() => void>();
  const receipts = new Set<(rows: Receipt[]) => void>();
  const store = {
    orders: [] as unknown[],
    positions: [
      { symbol: 'BTCUSDT', side: 'long', entryPrice: 100, notional: 100, contracts: 1, positionMode: 'oneway' },
    ],
    markets: [market],
    marketsBySymbol: { BTCUSDT: market },
    tickers: [{ symbol: 'BTCUSDT', last: 100, bid: 99.9, ask: 100.1 }],
    balance: { total: 10_000, free: 10_000, used: 0, upnl: 0 },
    options: { isHedged: false },
    loaded: { orders: true, positions: true, positionsComplete: true, balance: true, markets: true, tickers: true },
    socketHealth: {
      publicHealthy: true,
      privateHealthy: true,
      publicInitialized: true,
      privateInitialized: true,
      publicCloseCountTotal: 0,
    },
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    subscribeTickerReceipts: (listener: (rows: Receipt[]) => void) => {
      receipts.add(listener);
      return () => receipts.delete(listener);
    },
  };
  const placeOrder = vi.fn(async (_order: Record<string, unknown>) => ['o1']);
  const exchange = {
    name: 'bybit',
    engineCapabilities,
    store,
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder,
    cancelOrders: vi.fn(async () => undefined),
    setTickerReceipts: vi.fn(),
  };
  return {
    exchange: exchange as unknown as ExchangeLike,
    placeOrder,
    price: (last: number) => {
      store.tickers = [{ symbol: 'BTCUSDT', last, bid: last - 0.1, ask: last + 0.1 }];
      for (const listener of receipts) listener([{ symbol: 'BTCUSDT', last, lastIsTrade: true, lastReported: true }]);
      for (const listener of listeners) listener();
    },
  };
};

const armedRule = (count = 1) =>
  armSpikeRule(
    saveSpikeDraft(
      {
        account: 'main',
        symbol: 'BTCUSDT',
        trigger: { windowMs: 30_000, threshold: { kind: 'percent', value: 1 }, direction: 'either' },
        repeat: { mode: 'once' },
        actions: Array.from({ length: count }, () => ({
          kind: 'close' as const,
          percent: 50,
          side: 'any' as const,
          execution: { style: 'market' as const },
        })),
      },
      accountKey,
      Date.now(),
    ),
    Date.now(),
  );

const originalFetch = global.fetch;
let stop: (() => void) | undefined;

beforeEach(() => {
  vi.useFakeTimers();
  selectStorageOwner('user-1');
  rmSync(getStoragePath('enforced-risk.json'), { force: true });
  __resetEnforcedRiskSettingsForTest();
  setEnforcedRiskPolicy((op, input) => wasm.enforcedRiskCall(op, input));
  setSpikeEngineHostClass(wasm.SpikeEngineHost);
});
afterEach(() => {
  stop?.();
  stop = undefined;
  setSpikeEngineHostClass(undefined);
  setEnforcedRiskPolicy(undefined);
  global.fetch = originalFetch;
  vi.useRealTimers();
});

const run = async ({ holder = CLI, claim = 'landed', simulating = false, actions = 1, fillHistory = true } = {}) => {
  const rule = armedRule(actions);
  const claims: { ruleId: string; host: string }[] = [];
  global.fetch = vi.fn(async (url: string, init?: RequestInit) => {
    if (url.endsWith('/claim')) {
      const body = JSON.parse(String(init?.body));
      claims.push(body);
      return Response.json({ result: claim });
    }
    if (url.endsWith('/firings'))
      return Response.json({
        firings:
          claims.length > 0 && claim === 'landed'
            ? { [rule.id]: [{ id: 'f1', armedAt: rule.armedAt, firedAt: Date.now(), host: claims[0].host }] }
            : {},
      });
    return Response.json({
      enforcedRiskMode: { enabled: false },
      enforcedRiskPlannedStops: {},
      enforcedRiskAutoStopExcluded: {},
      enforcedRiskAutoStopOwned: {},
      enforcedRiskAutoStopFrozen: {},
      revision: 9,
      spikeTriggers: { rules: [rule] },
    });
  }) as unknown as typeof fetch;
  await refreshEnforcedRiskSettings();
  const venue = fakeVenue({ fillHistory });
  const printed: string[] = [];
  const print = (text: string) => void printed.push(text);
  const limits = new MemoryPreprocessStore();
  if (simulating) limits.setSimulation(true);
  stop = startSpikeTriggers(
    {
      accounts: () => [{ name: 'main', exchange: venue.exchange, accountConfig }],
      out: { printInfo: print, printSuccess: print, printWarning: print },
      limits,
    },
    fakeGateway(holder),
    CLI,
  );
  const hold = async (last: number, seconds: number) => {
    for (let second = 0; second < seconds; second++) {
      venue.price(last);
      await vi.advanceTimersByTimeAsync(1_000);
      if (second % 5 === 4) await refreshEnforcedRiskSettings();
    }
  };
  await hold(100, 10);
  return { venue, printed, claims, hold };
};

describe('a spike rule in the CLI on the real engine', () => {
  it('fires once: one claim, one reduce-only order, however long the move lasts', async () => {
    const { venue, printed, claims, hold } = await run();
    expect(spikeStandings().get('main')).toBe('holder');
    expect(claims).toEqual([]);
    await hold(98.5, 5);
    await hold(97, 40);
    await hold(95, 10);
    expect(claims).toHaveLength(1);
    expect(claims[0].host).toMatch(/^cli-/);
    expect(venue.placeOrder).toHaveBeenCalledTimes(1);
    expect(venue.placeOrder.mock.calls[0][0]).toMatchObject({
      symbol: 'BTCUSDT',
      side: 'sell',
      type: 'market',
      amount: 0.5,
      reduceOnly: true,
    });
    expect(printed.join('\n')).toContain('[main]');
  });

  it('still fires after Auto SL’s own check went unanswered (TEAL-1054)', async () => {
    const { venue, claims } = await run();
    await vi.advanceTimersByTimeAsync(3_000);
    const served = global.fetch;
    global.fetch = vi.fn(async (url: string, init?: RequestInit) => {
      if (!url.endsWith('/claim') && !url.endsWith('/firings')) throw new Error('offline');
      return served(url, init);
    }) as unknown as typeof fetch;
    await confirmEnforcedRiskSettings();
    expect(enforcedRiskSettingsConfirmed()).toBe(false);
    for (let second = 0; second < 6; second++) {
      venue.price(98);
      await vi.advanceTimersByTimeAsync(1_000);
    }
    expect(claims).toHaveLength(1);
    expect(venue.placeOrder).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['another device has already claimed it', { claim: 'claimedElsewhere' }, 1],
    ['the browser runs the account', { holder: 'browser' }, 0],
    ['simulation is on', { simulating: true }, 0],
    ['a rule with several actions is on an exchange that cannot confirm fills', { actions: 2, fillHistory: false }, 0],
  ])('sends nothing when %s', async (_name, over, expectedClaims) => {
    const { venue, claims, hold } = await run(over);
    await hold(98, 10);
    expect(claims).toHaveLength(expectedClaims);
    expect(venue.placeOrder).not.toHaveBeenCalled();
  });

  it('calls its price stalled when the order checks do', async () => {
    const { printed } = await run();
    const stalled = () => printed.filter((text) => text.includes('price')).length;
    const last = priceGapMs(30_000) - 1_000;
    await vi.advanceTimersByTimeAsync(last - 500);
    expect(stalled()).toBe(0);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(stalled()).toBe(1);
  });
});
