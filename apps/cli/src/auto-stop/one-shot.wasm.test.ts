import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import * as engine from '@tealstreet/safe-cex-wasm/node';
import type { ExchangeLike } from '@tealstreet/cli-core';
import { prepareCliOrder } from '@tealstreet/cli-core/src/order/prepareCliOrder';
import { gateCliAlgoStart, resetCliEnforcedRiskLedgers } from '@tealstreet/cli-core/src/order/enforcedRisk/gate';
import { setCliEnforcedRiskHost } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import { setEnforcedRiskPolicy, withEnforcedRiskDefaults } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { OrderSide, OrderType, type Order } from '@tealstreet/safe-cex/src/types';
import { wrapWasmMaintainer, type WasmAutoStopMaintainerClass } from './core';
import { createOneShotAutoStop } from './one-shot';

/** The gate and the one-shot rules on the real crate (node wasm build): what a `tealstreet buy ...` sends under Auto
 * SL. The max loss is 0.5% of the balance: 500 now, and 300 when the open side was frozen. Run with SAFE_CEX_WASM_TESTS=1. */

const wasm = engine as unknown as {
  AutoStopMaintainer: WasmAutoStopMaintainerClass;
  enforcedRiskCall: (op: string, input: string) => string;
};

const market = {
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  reduceOnlyMarket: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 1_000 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  isInverse: false,
  takerFee: 0.0005,
};

const long = {
  id: 'p',
  symbol: 'BTCUSDT',
  side: 'long',
  entryPrice: 60_000,
  notional: 18_000,
  contracts: 0.3,
  leverage: 10,
  positionMode: 'oneway',
  unrealizedPnl: 0,
  realizedPnl: 0,
  liquidationPrice: 30_000,
  lastUpdate: 0,
};

const stopAt = (price: number): Order =>
  ({
    id: 'own',
    status: 'open',
    symbol: 'BTCUSDT',
    type: 'stop_market',
    side: 'sell',
    price,
    amount: 0,
    filled: 0,
    remaining: 0,
    reduceOnly: true,
    lastUpdate: 0,
  }) as Order;

const exchangeWith = (positions: unknown[], orders: Order[]) => {
  const placeOrder = vi.fn(async (_order: unknown) => ['e-1']);
  const exchange = {
    name: 'bybit',
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder,
    updateOrder: vi.fn(),
    cancelOrders: vi.fn(),
    readPositions: vi.fn(async () => ({ open: positions, skipped: [] })),
    requestPositionsRead: vi.fn(async () => undefined),
    store: {
      orders,
      positions,
      markets: [market],
      tickers: [{ symbol: 'BTCUSDT', last: 60_000, bid: 60_000, ask: 60_000 }],
      balance: { total: 100_000, free: 100_000, used: 0, upnl: 0 },
      loaded: { orders: true, positions: true, positionsComplete: true, balance: true, markets: true, tickers: true },
    },
  };
  return { exchange: exchange as unknown as ExchangeLike, placeOrder };
};

const maxLoss = { kind: 'percentOfAdjustedBalance', value: 0.5 };
const persistOwned = vi.fn(async (_record: unknown) => undefined);

beforeEach(() => {
  persistOwned.mockClear();
  resetCliEnforcedRiskLedgers();
  setEnforcedRiskPolicy((op, input) => wasm.enforcedRiskCall(op, input));
  const settings = withEnforcedRiskDefaults({
    enabled: true,
    autoStopLoss: true,
    bufferBps: 0,
    maxLoss,
  });
  const frozen = { main: { BTCUSDT: { long: { value: 300, from: maxLoss } } } };
  const oneShot = createOneShotAutoStop({
    createCore: (state) => wrapWasmMaintainer(wasm.AutoStopMaintainer, state),
    readSettings: () => ({ settings, excluded: {}, owned: {}, frozen, plannedStops: {} }),
    settingsCurrent: () => true,
    settingsProblem: () => '',
    refreshSettings: async () => undefined,
    persistOwned,
  });
  setCliEnforcedRiskHost({
    readSettings: () => ({ status: 'known', settings, plannedStops: {} }),
    accountOf: () => 'main',
    report: vi.fn(),
    autoStop: {
      active: oneShot.active,
      tightenThenAdmit: oneShot.admit,
      noteOwnEntry: oneShot.noteOwnEntry,
      algoStart: (_exchange, _account, input) => oneShot.algoStart(input),
    },
  });
});

afterEach(() => {
  setCliEnforcedRiskHost(undefined);
  setEnforcedRiskPolicy(undefined);
});

const buy = async (exchange: ExchangeLike, amount: number) => {
  const order = { symbol: 'BTCUSDT', side: OrderSide.Buy, type: OrderType.Market, amount };
  // `placeOrder` is read after preparing, as the commands do: the gate installs its wrapper there
  const prepared = prepareCliOrder(exchange, order, () => undefined);
  return exchange.placeOrder!(prepared);
};

const sentBy = (placeOrder: ReturnType<typeof exchangeWith>['placeOrder']) =>
  placeOrder.mock.calls[0]![0] as { stopLoss: number; amount: number };

describe('a one-shot opening on the real crate', () => {
  it('opens a new position with Auto SL’s stop at the current max loss, and records the stop as its own', async () => {
    const { exchange, placeOrder } = exchangeWith([], []);
    await buy(exchange, 0.5);
    // 500 over 0.5 is 1,000 below the entry, a little nearer for the fees
    expect(sentBy(placeOrder).amount).toBe(0.5);
    expect(sentBy(placeOrder).stopLoss).toBeGreaterThan(59_000);
    expect(sentBy(placeOrder).stopLoss).toBeLessThan(59_200);
    await vi.waitFor(() => expect(persistOwned).toHaveBeenCalledTimes(1));
  });

  it('adds where the position with its stop, and the add with its own, stay within the frozen max loss', async () => {
    const { exchange, placeOrder } = exchangeWith([long], [stopAt(59_500)]);
    await buy(exchange, 0.1);
    expect(sentBy(placeOrder).amount).toBe(0.1);
    // 0.4 against the frozen 300, not the 500 it would be now: under 750 away
    expect(sentBy(placeOrder).stopLoss).toBeGreaterThan(59_250);
  });

  it('refuses an add that fits only once the stop moves, and says what moves it', async () => {
    // 0.3 with its stop 950 away uses nearly all of the frozen 300; it would fit the 500 of now
    const { exchange, placeOrder } = exchangeWith([long], [stopAt(59_050)]);
    await expect(buy(exchange, 0.1)).rejects.toThrow(
      /^Not sent\. With the stops in place now, .*max loss of 300 USDT\. Auto SL can move the stop only while the interactive CLI is running/,
    );
    expect(placeOrder).not.toHaveBeenCalled();
    expect(exchange.updateOrder).not.toHaveBeenCalled();
  });

  it.each(['chase', 'TWAP'] as const)('starts no opening %s, and lets a closing one start', (kind) => {
    const { exchange } = exchangeWith([long], [stopAt(59_500)]);
    const input = { symbol: 'BTCUSDT', side: OrderSide.Buy, nativeSize: 0.1, reduceOnly: false, kind };
    expect(() => gateCliAlgoStart(exchange, input)).toThrow(/only the interactive CLI does that/);
    expect(gateCliAlgoStart(exchange, { ...input, side: OrderSide.Sell, reduceOnly: true })).toBe(0.1);
  });
});
