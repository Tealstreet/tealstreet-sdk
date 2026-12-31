import { EventEmitter } from 'events';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { Market, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { TwapInstance } from '@tealstreet/safe-cex/src/webworker/twap/TwapInstance';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import type { CommandContext } from '../Command';
import type { ExchangeLike, TwapTaskParams } from '../../types';
import { TwapCommand } from './TwapCommand';
import { twapTaskParamsToOptions } from './twapOptions';

// TEAL-193: these cross the whole CLI seam, TwapCommand -> task params ->
// twapTaskParamsToOptions -> TwapInstance -> the order each slice sends. Each
// half was tested on its own before, which is how a merge dropped the seam.

const market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.01 },
  limits: { amount: { min: 0.001, max: 1000 }, leverage: { min: 1, max: 100 } },
} as Market;

function makeExchange() {
  const placeOrder = vi.fn(async (_order: PlaceOrderOpts) => ['id']);
  const exchange = {
    name: 'binance',
    store: {
      markets: [market],
      tickers: [{ symbol: 'BTCUSDT', last: 50_000, bid: 49_999, ask: 50_001 }],
      orders: [],
      positions: [],
      balance: { used: 0, free: 1_000_000, total: 1_000_000, upnl: 0 },
    },
    emitter: new EventEmitter(),
    placeOrder,
  };
  return { exchange, placeOrder };
}

function ctx(command: string, exchange: unknown): CommandContext {
  const args = command.split(' ');
  return {
    raw: command,
    args: { _: args },
    symbol: 'BTCUSDT',
    accountName: 'a',
    exchange: exchange as ExchangeLike,
    adapter: { printInfo: vi.fn(), printError: vi.fn(), printSuccess: vi.fn(), printWarning: vi.fn(), print: vi.fn() },
  } as unknown as CommandContext;
}

/** What repl.ts does with a `twap` taskAction. */
async function startFromCommand(command: string) {
  const { exchange, placeOrder } = makeExchange();
  const result = await new TwapCommand().execute(ctx(command, exchange));
  expect(result.success).toBe(true);
  const task = result.taskAction!.params as unknown as { side: OrderSide; params: TwapTaskParams };
  const options = twapTaskParamsToOptions(task.params, { accountName: 'a', market, side: task.side });
  const twap = new TwapInstance(exchange as unknown as Exchange, { postMessage: vi.fn() }, options, vi.fn());
  twapManager.add(twap);
  return { twap, options, placeOrder };
}

describe('CLI TWAP seam (TEAL-193)', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    for (const twap of [...twapManager.runningTwaps.values()]) twap.terminate?.();
    twapManager.runningTwaps.clear();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('converts the task duration from ms to the minutes TwapInstance paces by', async () => {
    const { options } = await startFromCommand('twap sell $100 into 2 over 1 reduce');
    expect(options.duration).toBe(1);
    expect(options.ordersCount).toBe(2);
  });

  it('sends every market slice reduce-only, on the parsed interval', async () => {
    const { twap, placeOrder } = await startFromCommand('twap sell $100 into 2 over 1 reduce');
    await twap.start();
    expect(placeOrder).toHaveBeenCalledTimes(1);
    // 1 minute / 2 slices: the second slice is due 30s later, not 30,000 minutes.
    await vi.advanceTimersByTimeAsync(30_000);
    expect(placeOrder).toHaveBeenCalledTimes(2);
    for (const [order] of placeOrder.mock.calls) {
      expect(order).toMatchObject({
        symbol: 'BTCUSDT',
        side: OrderSide.Sell,
        type: OrderType.Market,
        reduceOnly: true,
      });
    }
  });

  it('leaves slices opening when `reduce` is absent', async () => {
    const { twap, placeOrder } = await startFromCommand('twap buy $100 into 2 over 1');
    await twap.start();
    expect(placeOrder.mock.calls[0][0].reduceOnly).toBe(false);
  });

  it('starts every `twap chase … reduce` slice as a reduce-only chaser', async () => {
    const add = vi.spyOn(chaserOrderManagerInstance, 'add').mockImplementation(() => undefined as never);
    const { twap, placeOrder } = await startFromCommand('twap chase sell $100 into 2 over 1 reduce');
    await twap.start();
    await vi.advanceTimersByTimeAsync(30_000);
    expect(add).toHaveBeenCalledTimes(2);
    for (const [chaser] of add.mock.calls) expect(chaser.options.reduceOnly).toBe(true);
    expect(placeOrder).not.toHaveBeenCalled();
  });

  it('sends a timed-out chaser slice remainder reduce-only', async () => {
    vi.spyOn(chaserOrderManagerInstance, 'add').mockImplementation(() => undefined as never);
    const { twap, placeOrder } = await startFromCommand('twap chase sell $100 into 2 over 1 reduce');
    await (twap as unknown as { fireMarketRemainder(size: number): Promise<void> }).fireMarketRemainder(0.001);
    expect(placeOrder).toHaveBeenCalledWith(expect.objectContaining({ amount: 0.001, reduceOnly: true }));
  });
});
