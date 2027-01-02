import { describe, expect, it, vi } from 'vitest';
import type { CommandContext } from '../Command';
import type { ExchangeLike } from '../../types';
import type { Market, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import { DeriveTrading } from '@tealstreet/safe-cex/src/__tests__/reference/derive/derive.trading';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { BreakevenCommand } from './BreakevenCommand';
import { StopCommand } from './StopCommand';

const market = {
  id: 'ETH-PERP',
  symbol: 'ETHUSDC',
  base: 'ETH',
  quote: 'USDC',
  active: true,
  precision: { amount: 0.001, price: 0.01 },
  limits: { amount: { min: 0.01, max: 10_000 }, leverage: { min: 1, max: 15 } },
} as Market;

type Built = { params: Record<string, unknown> };

/** Runs a command; on Derive its order goes through the Derive order builder, which throws on a refusal. */
const run = async (command: StopCommand | BreakevenCommand, raw: string, side = PositionSide.Long, name = 'derive') => {
  const isLong = side === PositionSide.Long;
  const store = {
    // the exchange's own list, read after each order
    hasOrdersReadCover: () => true,
    // loaded, with no proof that the list is complete
    loaded: { positions: true },
    markets: [market],
    tickers: [{ symbol: 'ETHUSDC', last: 3000, mark: 3000, index: 3000 }],
    orders: [
      {
        id: 'old',
        symbol: 'ETHUSDC',
        status: OrderStatus.Open,
        type: OrderType.StopLoss,
        side: isLong ? OrderSide.Sell : OrderSide.Buy,
        price: isLong ? 2700 : 3300,
        amount: 0.5,
      },
    ],
    positions: [{ symbol: 'ETHUSDC', side, entryPrice: 2900, contracts: 0.5, positionMode: PositionMode.OneWay }],
  };
  const trading = new DeriveTrading({
    store,
    subaccountId: () => 9,
    instrument: () => ({ maker_fee_rate: '0.0001', taker_fee_rate: '0.0003', base_fee: '0.01' }),
    bounds: () => [2940, 3060],
  } as never) as unknown as { build: (m: Market, o: PlaceOrderOpts, labels: Set<string>) => Built };
  const sent: Record<string, unknown>[] = [];
  const placeOrder = vi.fn(async (order: PlaceOrderOpts) => {
    sent.push(name === 'derive' ? trading.build(market, order, new Set()).params : { ...order });
    store.orders = [...store.orders, { ...order, id: 'new', status: OrderStatus.Open } as (typeof store.orders)[0]];
    return ['new'];
  });
  const cancelOrders = vi.fn(async (orders: { id: string }[]) => {
    store.orders = store.orders.filter(({ id }) => !orders.some((order) => order.id === id));
  });
  const updateOrder = vi.fn(async () => {
    throw new Error('Derive amends only open limit orders');
  });
  const printSuccess = vi.fn();
  const args = raw.split(' ');
  const result = await command.execute({
    raw,
    args: { _: args },
    symbol: 'ETHUSDC',
    accountName: 'a',
    exchange: {
      name,
      store,
      placeOrder,
      cancelOrders,
      // Derive edits limit orders only; the whole-stop venues are covered in BreakevenCommand.test.ts
      ...(name === 'derive' ? { updateOrder } : {}),
      requestOrdersRead: vi.fn(async () => 'read'),
    } as unknown as ExchangeLike,
    adapter: { print: vi.fn(), printInfo: vi.fn(), printError: vi.fn(), printSuccess },
  } as unknown as CommandContext);
  return { sent, result, said: JSON.stringify(printSuccess.mock.calls), left: store.orders.map(({ id }) => id) };
};

describe('Derive stops from the CLI (TEAL-1145)', () => {
  const stop = { order_type: 'market', reduce_only: true, trigger_price_type: 'mark' };

  it.each([
    ['stop 2800', PositionSide.Long, { direction: 'sell', trigger_type: 'stoploss', trigger_price: '2800' }],
    ['stop 3200', PositionSide.Long, { direction: 'sell', trigger_type: 'takeprofit', trigger_price: '3200' }],
    ['stop buy 3200', PositionSide.Short, { direction: 'buy', trigger_type: 'stoploss', trigger_price: '3200' }],
  ])('`%s` places a trigger for what the position holds', async (raw, side, expected) => {
    const { sent, result, said } = await run(new StopCommand(), raw, side);
    expect(result.success).toBe(true);
    expect(sent).toHaveLength(1);
    expect(sent[0]).toMatchObject({ ...stop, ...expected, amount: '0.5' });
    expect(sent[0]).not.toHaveProperty('time_in_force');
    expect(said).toContain('It covers the 0.5 you hold now');
    expect(said.includes('take profit order, not a stop')).toBe(expected.trigger_type === 'takeprofit');
  });

  it('keeps a size the trader named', async () => {
    const { sent, said } = await run(new StopCommand(), 'stop $560 at 2800');
    expect(sent[0]).toMatchObject({ ...stop, amount: '0.2', trigger_price: '2800' });
    expect(said).not.toContain('you hold now');
  });

  it('`be` moves the stop to break-even at the position size', async () => {
    const { sent, result, said, left } = await run(new BreakevenCommand(), 'be');
    expect(result.success).toBe(true);
    expect(sent[0]).toMatchObject({ ...stop, amount: '0.5', trigger_type: 'stoploss', trigger_price: '2900' });
    expect(left).toEqual(['new']);
    expect(said).toContain('It covers the 0.5 you hold now');
  });

  it('refuses a limit price, which Derive would drop, and a side with nothing to close', async () => {
    const limit = await run(new StopCommand(), 'stop at 2790 trigger 2800');
    expect(limit.sent).toEqual([]);
    expect(limit.result.error).toContain("can't take a limit price");
    const flat = await run(new StopCommand(), 'stop buy 3200');
    expect(flat.sent).toEqual([]);
    expect(flat.result.error).toContain('No short position found');
  });

  it('leaves other venues their whole-position stop, and those without one the same refusal', async () => {
    for (const [command, raw] of [
      [new StopCommand(), 'stop 2800'],
      [new BreakevenCommand(), 'be'],
    ] as const) {
      const { sent, said } = await run(command, raw, PositionSide.Long, 'binance');
      expect(sent[0]).toMatchObject({ amount: 0, reduceOnly: true });
      expect(sent[0]).not.toHaveProperty('timeInForce');
      expect(said).not.toContain('you hold now');
      await expect(run(command, raw, PositionSide.Long, 'weex')).rejects.toThrow('does not support Full (Infinity)');
    }
  });
});
