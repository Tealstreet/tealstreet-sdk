import type { ExchangeLike } from '../../types';

import {
  OrderSide,
  OrderStatus,
  OrderType,
  PositionMode,
  PositionSide,
  type PlaceOrderOpts,
} from '@tealstreet/safe-cex/src/types';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { executeCommand } from '../CommandExecutor';

const market = (symbol: string) => ({
  reduceOnlyMarket: false,
  symbol,
  base: symbol.slice(0, -4),
  quote: 'USDT',
  precision: { amount: 1, price: 0.0001 },
  limits: { amount: { min: 1, max: 1e9 } },
});
const long = (symbol: string, contracts = 100) => ({
  symbol,
  side: PositionSide.Long,
  contracts,
  positionMode: PositionMode.Hedged,
});
const limit = (amount: number) => ({
  id: 'limit',
  symbol: 'XLMUSDT',
  type: OrderType.Limit,
  side: OrderSide.Sell,
  price: 0.2,
  amount,
  filled: 0,
  status: OrderStatus.Open,
  reduceOnly: true,
});

/** `fill` is how much of an accepted order the exchange really fills, 50 ms later. */
const fixture = ({
  positions = [long('XLMUSDT')],
  orders = [] as unknown[],
  mode = 'uta' as 'uta' | 'classic',
  fill = (amount: number) => amount,
  refuse = {} as Record<string, unknown>,
} = {}) => {
  const store = {
    markets: ['XLMUSDT', 'ADAUSDT'].map(market),
    tickers: ['XLMUSDT', 'ADAUSDT'].map((symbol) => ({ symbol, last: 0.12, mark: 0.12 })),
    orders,
    positions,
  };
  const placeOrder = vi.fn(async (order: PlaceOrderOpts) => {
    if (refuse[order.symbol]) throw refuse[order.symbol];
    setTimeout(() => {
      store.positions = store.positions
        .map((p) => (p.symbol === order.symbol ? { ...p, contracts: p.contracts - fill(order.amount) } : p))
        .filter((p) => p.contracts > 0);
    }, 50);
    return [`${order.symbol}-id`];
  });
  const exchange = {
    name: 'bitget',
    bitgetAccountMode: mode,
    store,
    placeOrder,
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
  } as unknown as ExchangeLike;
  const printed: string[] = [];
  const print = (text: string | string[]) => printed.push(...[text].flat());
  const adapter = {
    print,
    printInfo: print,
    printError: print,
    printSuccess: print,
    printWarning: print,
  } as unknown as Parameters<typeof executeCommand>[4];
  return {
    placeOrder,
    run: async (command: string) => {
      const running = executeCommand(command, 'XLMUSDT', 'account', exchange, adapter);
      await vi.runAllTimersAsync();
      return { result: await running, printed: printed.join('\n') };
    },
  };
};

// TEAL-1174: `close` said "Positions closed" with half the position still open.
describe('close claims success only when the position is gone', () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  it.each(['close', 'close 100%', 'close all'])('%s sends the whole position past a resting limit', async (command) => {
    const { run, placeOrder } = fixture({ orders: [limit(50)] });
    const { result } = await run(command);
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 100 }));
    expect(result.success).toBe(true);
  });

  it.each(['close', 'close all'])('%s fails, naming what is open, when a hold cuts the order', async (command) => {
    const { run, placeOrder } = fixture({ orders: [limit(50)], mode: 'classic' });
    const { result, printed } = await run(command);
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 50 }));
    expect(printed).toContain('Reduced from 100 to 50: 50 of your XLMUSDT position is reserved by 1 open close order');
    expect(printed).not.toMatch(/Positions closed|Closing 1/);
    expect(result).toMatchObject({
      success: false,
      error: expect.stringContaining('50 of 100 XLMUSDT long is still open'),
      errorDetails: { outcome: 'rejected', partialOrderIds: ['XLMUSDT-id'], partialOrderCount: 1 },
    });
  });

  it('fails when the exchange fills less than it accepted', async () => {
    const { result } = await fixture({ fill: () => 60 }).run('close');
    expect(result.success).toBe(false);
    expect(result.error).toContain('40 of 100 XLMUSDT long is still open');
  });

  it('is unknown, never retryable, when no fill is seen', async () => {
    const { run, placeOrder } = fixture({ fill: () => 0 });
    const { result } = await run('close');
    expect(result.error).toContain('100 of 100 XLMUSDT long may still be open');
    expect(result.errorDetails).toMatchObject({ outcome: 'unknown', partialOrderIds: ['XLMUSDT-id'] });
    expect(placeOrder).toHaveBeenCalledOnce();
  });

  it('shows a cut partial close, and still places it', async () => {
    const { run, placeOrder } = fixture({ orders: [limit(50)] });
    const { result, printed } = await run('close 70%');
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 50 }));
    expect(printed).toContain('Reduced from 70 to 50');
    expect(result.success).toBe(true);
  });

  it.each([
    [{ outcome: 'rejected' }, 'rejected'],
    [{}, 'unknown'],
  ])('a sweep with one refused leg (%o) is not a success', async (details, outcome) => {
    const { run } = fixture({
      positions: [long('XLMUSDT'), long('ADAUSDT')],
      refuse: { ADAUSDT: Object.assign(new Error('refused'), details) },
    });
    const { result } = await run('close all');
    expect(result).toMatchObject({ success: false, errorDetails: { outcome, partialOrderCount: 1 } });
  });

  it('a sweep nothing left is notSent', async () => {
    const { run, placeOrder } = fixture({ orders: [limit(100)], mode: 'classic' });
    const { result } = await run('close all');
    expect(placeOrder).not.toHaveBeenCalled();
    expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'notSent' } });
  });
});
