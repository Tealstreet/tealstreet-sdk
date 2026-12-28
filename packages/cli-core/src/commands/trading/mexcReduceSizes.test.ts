import type { CommandContext } from '../Command';
import type { ExchangeLike } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';
import { OrderSide, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { executeCommand } from '../CommandExecutor';

// 100 DOGE per contract at 0.1 USDT: one contract is $10. MEXC publishes the step and limits in DOGE.
const mexc = () => {
  const placeOrder = vi.fn(async (_order: Record<string, unknown>) => ['id']);
  const market = {
    reduceOnlyMarket: false,
    active: true,
    id: 'DOGE_USDT',
    symbol: 'DOGEUSDT',
    base: 'DOGE',
    quote: 'USDT',
    contractSize: 100,
    precision: { amount: 100, price: 0.00001 },
    limits: { amount: { min: 100, max: 44500000 } },
  };
  const exchange = {
    name: 'mexc',
    placeOrder,
    store: {
      markets: [market],
      positions: [
        {
          symbol: 'DOGEUSDT',
          side: PositionSide.Long,
          contracts: 26100,
          leverage: 1,
          entryPrice: 0.1,
          extra: { contractsNative: 261 },
        },
      ],
      orders: [],
      balance: { free: 100000, total: 100000, used: 0, upnl: 0 },
      loaded: { positions: true, positionsComplete: true },
      tickers: [{ symbol: 'DOGEUSDT', last: 0.1, mark: 0.1, bid: 0.1, ask: 0.1 }],
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
  };
  const adapter = new Proxy(
    {},
    { get: (_, key) => (key === 'listAccounts' || key === 'getActiveAccounts' ? () => [] : () => undefined) },
  ) as unknown as CommandContext['adapter'];
  return {
    placeOrder,
    run: (line: string) => executeCommand(line, 'DOGEUSDT', 'a', exchange as unknown as ExchangeLike, adapter),
  };
};
const sent = (placeOrder: ReturnType<typeof mexc>['placeOrder']) => placeOrder.mock.calls.map(([order]) => order);

describe('MEXC orders that close, sized in dollars or percent (TEAL-1207)', () => {
  afterEach(() => vi.restoreAllMocks());

  // $1308 is 130.8 contracts, so rounding to the nearest would close more than was asked.
  it.each([
    ['reduce-only market', 'sell $1308 reduce', { type: OrderType.Market, amount: 130 }],
    ['reduce-only limit', 'sell $1308 at 0.1 reduce', { type: OrderType.Limit, amount: 130 }],
    ['close', 'close $1308', { type: OrderType.Market, amount: 130 }],
    ['stop', 'stop $1246 at 0.09', { type: OrderType.StopLoss, amount: 138 }],
    ['take profit', 'stop $1308 at 0.11', { type: OrderType.TakeProfit, amount: 118 }],
    ['percent of the position', 'sell 50% reduce', { type: OrderType.Market, amount: 130 }],
    ['percent of the balance', 'sell 1.308%bal reduce', { type: OrderType.Market, amount: 130 }],
    ['an exact number of contracts', 'sell $1300 reduce', { type: OrderType.Market, amount: 130 }],
  ])('rounds down to whole contracts: %s', async (_name, line, order) => {
    const { run, placeOrder } = mexc();
    const result = await run(line);
    expect(result.error ?? '').toBe('');
    expect(sent(placeOrder)).toEqual([
      expect.objectContaining({ symbol: 'DOGEUSDT', side: OrderSide.Sell, reduceOnly: true, ...order }),
    ]);
  });

  it('splits a swarm that closes into whole contracts that add up to the rounded size', async () => {
    const { run, placeOrder } = mexc();
    await run('swarm sell $1308 into 4 reduce');
    const amounts = sent(placeOrder).map(({ amount }) => amount as number);
    expect(amounts.every(Number.isInteger)).toBe(true);
    expect(amounts.reduce((a, b) => a + b, 0)).toBe(130);
  });

  it.each([
    ['reduce', 130],
    ['', 130.8],
  ])('starts a TWAP with whole contracts only when it closes: "%s"', async (reduce, total) => {
    const { run } = mexc();
    const result = await run(`twap sell 1308$ into 10 over 60 ${reduce}`.trim());
    const task = result.taskAction as unknown as { params: { params: { totalSize: number } } };
    expect(task.params.params.totalSize).toBeCloseTo(total);
  });

  // Size 0 would mean the whole position to a stop.
  it.each([
    'sell $9 reduce',
    'sell $9 at 0.1 reduce',
    'close $9',
    'stop $8 at 0.09',
    'stop $9 at 0.11',
    'sell 0.1% reduce',
    'swarm sell $9 into 2 reduce',
  ])('refuses less than one contract and sends nothing: %s', async (line) => {
    const { run, placeOrder } = mexc();
    const result = await run(line);
    expect(result.success).toBe(false);
    expect(result.error).toMatch(/rounds to 0 .*below the venue lot step|floors to 0/);
    expect(placeOrder).not.toHaveBeenCalled();
  });

  it('keeps a stop without a size on the whole position', async () => {
    const { run, placeOrder } = mexc();
    await run('stop 0.09');
    expect(sent(placeOrder)).toEqual([expect.objectContaining({ type: OrderType.StopLoss, amount: 0 })]);
  });

  it('still rounds an opening order to the nearest contract', async () => {
    const { run, placeOrder } = mexc();
    await run('buy $1308');
    expect(sent(placeOrder)).toEqual([expect.objectContaining({ amount: 131 })]);
  });
});
