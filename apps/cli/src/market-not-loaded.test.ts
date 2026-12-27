import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { setCliEnforcedRiskHost, type CLIPlatformAdapter, type ExchangeLike } from '@tealstreet/cli-core';
import { setEnforcedRiskPolicy } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';

import type { ExchangeManager } from './exchange-manager';
import { createStandaloneCoreAdapter } from './script-adapter';

// TEAL-1250: a script runs while the ticker is there and the market is not. A chase started, sized as if a contract
// were a coin and never checked by enforced risk mode; on Bybit Demo its order went out once the market arrived.
const SYMBOL = 'BTCUSDT';
const NOT_LOADED = `Markets have not loaded yet, so an order on ${SYMBOL} cannot be checked; try again in a moment`;

const setup = (enabled: boolean, markets: unknown[] = []) => {
  const printed: string[] = [];
  const say = (text: string) => void printed.push(text);
  const placeOrder = vi.fn(async () => ['venue-1']);
  const placeOrders = vi.fn(async () => ['venue-1']);
  const exchange = {
    name: 'binance',
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    store: {
      markets,
      tickers: [{ symbol: SYMBOL, last: 100, bid: 99, ask: 101 }],
      positions: [],
      orders: [],
      loaded: { positions: true, orders: true, balance: true },
    },
    placeOrder,
    placeOrders,
  } as unknown as ExchangeLike;
  setCliEnforcedRiskHost({
    readSettings: () => ({ status: 'known', settings: { enabled }, plannedStops: {} }),
    accountOf: () => 'acct',
    report: say,
  });
  const platform = { printError: say, printSuccess: say, printWarning: say, printInfo: say };
  const adapter = createStandaloneCoreAdapter(
    { getExchange: () => exchange, getAll: () => [] } as unknown as ExchangeManager,
    { currentExchange: exchange, currentAccountName: 'acct', currentSymbol: SYMBOL },
    platform as unknown as CLIPlatformAdapter,
  );
  return { adapter, placeOrder, placeOrders, printed };
};

const order = { symbol: SYMBOL, side: OrderSide.Buy, type: OrderType.Market, amount: 1 };

let started: ReturnType<typeof vi.spyOn>;
beforeEach(() => {
  setEnforcedRiskPolicy(() => JSON.stringify({ error: 'not reached' }));
  started = vi.spyOn(chaserOrderManagerInstance, 'add').mockImplementation(() => undefined);
});
afterEach(() => {
  setCliEnforcedRiskHost(undefined);
  setEnforcedRiskPolicy(undefined);
  vi.restoreAllMocks();
});

describe.each([
  ['on', true],
  ['off', false],
])('a script order on a market that has not loaded, enforced risk mode %s', (_name, enabled) => {
  it('starts no chase and says why', async () => {
    const { adapter, printed } = setup(enabled);
    const result = await adapter.runCommand('chase buy $100', { account: 'acct', depth: 1 });
    expect(result.ok).toBe(false);
    expect(printed).toEqual([NOT_LOADED]);
    expect(started).not.toHaveBeenCalled();
  });

  it('sends nothing from placeOrder, placeOrders or a command, with the same cause', async () => {
    const { adapter, placeOrder, placeOrders } = setup(enabled);
    await expect(adapter.placeOrder(order as never, 'acct')).rejects.toThrow(NOT_LOADED);
    await expect(adapter.placeOrders([order] as never, 'acct')).rejects.toThrow(NOT_LOADED);
    const result = await adapter.runCommand('buy $100', { account: 'acct', depth: 1 });
    expect(result).toMatchObject({ ok: false, error: NOT_LOADED });
    expect(placeOrder).not.toHaveBeenCalled();
    expect(placeOrders).not.toHaveBeenCalled();
  });
});

it('still calls a symbol unknown once the markets are there', async () => {
  const { adapter } = setup(true, [{ id: 'ETHUSDT', symbol: 'ETHUSDT', base: 'ETH', quote: 'USDT' }]);
  await expect(adapter.placeOrder(order as never, 'acct')).rejects.toThrow(`unknown market '${SYMBOL}'`);
});
