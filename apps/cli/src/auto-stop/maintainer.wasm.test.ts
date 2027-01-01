import { afterEach, describe, expect, it, vi } from 'vitest';

import * as engine from '@tealstreet/safe-cex-wasm/node';
import type { ExchangeAccountConfig, ExchangeLike } from '@tealstreet/cli-core';
import { setEnforcedRiskPolicy, withEnforcedRiskDefaults } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import type { Order } from '@tealstreet/safe-cex/src/types';
import { wrapWasmMaintainer, type WasmAutoStopMaintainerClass } from './core';
import type { GatewayFrame, GatewayStatus } from './gateway';
import { autoStopLeaseKey, createAutoStopLeases } from './lease';
import { createAutoStopDriver } from './maintainer';

/**
 * TEAL-751 end to end on the real crate (node wasm build): the driver runs a round through `AutoStopMaintainer`,
 * the missing stop is placed while this CLI holds the lease, and once another device holds it the next round sends
 * nothing. Run with SAFE_CEX_WASM_TESTS=1 after building the wasm package.
 */

const wasm = engine as unknown as {
  AutoStopMaintainer: WasmAutoStopMaintainerClass;
  enforcedRiskCall: (op: string, input: string) => string;
};

const CLI = 'cli-device';
const accountConfig = { exchange: 'bybit', name: 'main', apiKey: 'AbCdEf123', apiSecret: 's' } as ExchangeAccountConfig;
const leaseKey = autoStopLeaseKey(accountConfig)!;

/** Grants every CLI claim until `holder` names another device; a holder change is pushed with `push`. */
const fakeGateway = () => {
  let holder = CLI;
  const frames = new Set<(frame: GatewayFrame) => void>();
  const deliver = (frame: GatewayFrame) =>
    setTimeout(() => {
      for (const listener of [...frames]) listener(frame);
    }, 20);
  return {
    socket: {
      send: (frame: GatewayFrame) => {
        if (frame.type === 'lease.claim')
          deliver({ type: 'lease.state', account: frame.account, holder, expiresInMs: 8_000 });
        return true;
      },
      subscribeFrames: (_prefix: string, listener: (frame: GatewayFrame) => void) => {
        frames.add(listener);
        return () => frames.delete(listener);
      },
      subscribeStatus: (_listener: (status: GatewayStatus) => void) => () => undefined,
      status: (): GatewayStatus => 'authed',
      restart: () => undefined,
    },
    push: (next: string) => {
      holder = next;
      deliver({ type: 'lease.state', account: leaseKey, holder: next });
    },
  };
};

const market = {
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001 } },
  contractSize: 1,
  takerFee: 0.0005,
};

const fakeExchange = () => {
  const listeners = new Set<() => void>();
  const store = {
    orders: [] as Order[],
    positions: [
      {
        symbol: 'BTCUSDT',
        side: 'long',
        entryPrice: 60_000,
        notional: 60_000,
        contracts: 1,
        positionMode: 'oneway',
        liquidationPrice: 30_000,
      },
    ],
    markets: [market],
    tickers: [{ symbol: 'BTCUSDT', last: 60_000, bid: 59_999, ask: 60_001 }],
    balance: { total: 10_000, free: 10_000, used: 0, upnl: 0 },
    loaded: { orders: true, positions: true, positionsComplete: true, balance: true, markets: true, tickers: true },
    socketHealth: { publicHealthy: true, privateHealthy: true, publicInitialized: true, privateInitialized: true },
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
  };
  const exchange = {
    name: 'bybit',
    store,
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn(async () => ['s1']),
    mintClientOrderId: vi.fn(() => 'tsAbCdEf0123456789'),
    updateOrder: vi.fn(async () => ['s1']),
    cancelOrders: vi.fn(async () => undefined),
  };
  return {
    exchange: exchange as unknown as ExchangeLike & typeof exchange,
    emit: () => listeners.forEach((listener) => listener()),
    change: () => {
      store.positions = [...store.positions];
      listeners.forEach((listener) => listener());
    },
  };
};

afterEach(() => {
  setEnforcedRiskPolicy(undefined);
  vi.useRealTimers();
});

describe('Auto SL driver on the real crate', () => {
  it.each([
    ['maintains a position as sole holder and stops on lease loss', {}],
    ['leaves a position excluded by app activation untouched as sole holder', { main: { BTCUSDT: { long: true } } }],
  ])('%s', async (_description, excluded) => {
    vi.useFakeTimers();
    setEnforcedRiskPolicy((op, input) => wasm.enforcedRiskCall(op, input));
    const settings = withEnforcedRiskDefaults({
      enabled: true,
      autoStopLoss: true,
      maxLoss: { kind: 'amount', value: 500 },
    });
    const gateway = fakeGateway();
    const venue = fakeExchange();
    const leases = createAutoStopLeases({ gateway: gateway.socket, deviceId: () => CLI });
    const warn = vi.fn();
    let rounds = 0;
    const driver = createAutoStopDriver({
      leases,
      // counts the crate's passes, so each case proves a round actually ran
      createCore: (coreSettings) => {
        const core = wrapWasmMaintainer(wasm.AutoStopMaintainer, coreSettings);
        const beginRound = core.beginRound;
        return {
          ...core,
          beginRound: (input) => {
            rounds++;
            return beginRound(input);
          },
        };
      },
      accounts: () => [{ name: 'main', exchange: venue.exchange, accountConfig }],
      readSettings: () => ({ settings, excluded, owned: { fresh: true }, frozen: {}, plannedStops: {} }),
      settingsReadSeq: () => Number.MAX_SAFE_INTEGER,
      requestSettingsRead: () => 0,
      persistFrozen: async () => ({ conflicts: [], frozenRevision: 1, seq: 1 }),
      persistOwned: async () => {},
      persistExcludedForget: async (sides) => ({ forgotten: sides }),
      settingsCurrent: () => true,
      settingsConfirmed: () => true,
      confirmSettings: async () => undefined,
      owner: () => 'user-1',
      lifetime: () => 1,
      sessionCurrent: () => true,
      warn,
    });
    const run = async (ms: number) => {
      for (let elapsed = 0; elapsed < ms; elapsed += 500) {
        venue.emit();
        await vi.advanceTimersByTimeAsync(500);
      }
    };
    try {
      driver.start();
      // granted at 20 ms; the takeover settles at 2,020 ms, the account frame at 2,500 ms ends it, and its round
      // runs one debounce later
      await run(3_500);
      await driver.idle();
      expect(leases.standing('main')).toBe('holder');
      expect(rounds).toBeGreaterThan(0);
      if (Object.keys(excluded).length > 0) {
        expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
        expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
        expect(venue.exchange.cancelOrders).not.toHaveBeenCalled();
        return;
      }
      expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
      const placed = venue.exchange.placeOrder.mock.calls[0] as unknown as [Record<string, unknown>];
      expect(placed[0]).toMatchObject({ symbol: 'BTCUSDT', side: 'sell', reduceOnly: true, amount: 0 });
      // the venue's minted id, carrying the crate's auto stop tag at the same length
      expect(placed[0].clientOrderId).toEqual(expect.any(String));
      expect(placed[0].clientOrderId).not.toBe('tsAbCdEf0123456789');
      expect((placed[0].clientOrderId as string).length).toBe('tsAbCdEf0123456789'.length);
      const price = placed[0].price as number;
      expect(price).toBeGreaterThan(59_000);
      expect(price).toBeLessThan(60_000);

      gateway.push('browser-device');
      await vi.advanceTimersByTimeAsync(50);
      expect(leases.standing('main')).toBe('standby');
      for (let i = 0; i < 10; i++) {
        venue.change();
        await run(3_000);
      }
      await driver.idle();
      expect(venue.exchange.placeOrder).toHaveBeenCalledTimes(1);
      expect(venue.exchange.updateOrder).not.toHaveBeenCalled();
      expect(venue.exchange.cancelOrders).not.toHaveBeenCalled();
      expect(warn).not.toHaveBeenCalledWith(expect.stringMatching(/could not check|did not finish/));
    } finally {
      driver.stop();
      leases.dispose();
    }
  });

  it('names an inverse position whose coin has no balance row, places nothing, then places once it is listed', async () => {
    vi.useFakeTimers();
    setEnforcedRiskPolicy((op, input) => wasm.enforcedRiskCall(op, input));
    const settings = withEnforcedRiskDefaults({
      enabled: true,
      autoStopLoss: true,
      maxLoss: { kind: 'percentOfAdjustedBalance', value: 5 },
    });
    const venue = fakeExchange();
    const { store } = venue.exchange as unknown as { store: Record<string, unknown> };
    store.markets = [{ ...market, symbol: 'BTCUSD', quote: 'USD', isInverse: true }];
    store.tickers = [{ symbol: 'BTCUSD', last: 60_000, bid: 59_999, ask: 60_001 }];
    store.positions = [{ ...(store.positions as object[])[0], symbol: 'BTCUSD', contracts: 60_000 }];
    const row = { total: 1, free: 1, used: 0, upnl: 0 };
    store.balance = { total: 10_000, free: 10_000, used: 0, upnl: 0, currencies: { ETH: row } };
    const leases = createAutoStopLeases({ gateway: fakeGateway().socket, deviceId: () => CLI });
    const warn = vi.fn();
    const info = vi.fn();
    const driver = createAutoStopDriver({
      leases,
      createCore: (coreSettings) => wrapWasmMaintainer(wasm.AutoStopMaintainer, coreSettings),
      accounts: () => [{ name: 'main', exchange: venue.exchange, accountConfig }],
      readSettings: () => ({ settings, excluded: {}, owned: { fresh: true }, frozen: {}, plannedStops: {} }),
      settingsReadSeq: () => Number.MAX_SAFE_INTEGER,
      requestSettingsRead: () => 0,
      persistFrozen: async () => ({ conflicts: [], frozenRevision: 1, seq: 1 }),
      persistOwned: async () => {},
      persistExcludedForget: async (sides) => ({ forgotten: sides }),
      settingsCurrent: () => true,
      settingsConfirmed: () => true,
      confirmSettings: async () => undefined,
      owner: () => 'user-1',
      lifetime: () => 1,
      sessionCurrent: () => true,
      warn,
      info,
    });
    const run = async (ms: number) => {
      for (let elapsed = 0; elapsed < ms; elapsed += 500) {
        venue.emit();
        await vi.advanceTimersByTimeAsync(500);
      }
    };
    try {
      driver.start();
      await run(90_000);
      expect(venue.exchange.placeOrder).not.toHaveBeenCalled();
      expect(warn.mock.calls).toEqual([
        [expect.stringContaining('No stop on BTCUSD long (main): the BTC balance has not loaded.')],
      ]);
      // a position an incomplete list drops still waits, by the crate's own answer
      const { positions } = store;
      const loaded = store.loaded as Record<string, boolean>;
      [store.positions, loaded.positionsComplete] = [[], false];
      expect(driver.status().accounts[0]).toMatchObject({
        waits: [{ symbol: 'BTCUSD', reason: 'balanceUnread', stop: 'none', currency: 'BTC' }],
        unknown: 'positions',
      });
      [store.positions, loaded.positionsComplete] = [positions, true];
      store.balance = { total: 10_000, free: 10_000, used: 0, upnl: 0, currencies: { ETH: row, BTC: row } };
      expect(driver.status().accounts[0].waits).toMatchObject([{ symbol: 'BTCUSD', reason: 'placing' }]);
      await run(31_000);
      expect(venue.exchange.placeOrder).toHaveBeenCalled();
    } finally {
      driver.stop();
      leases.dispose();
    }
  });
});
