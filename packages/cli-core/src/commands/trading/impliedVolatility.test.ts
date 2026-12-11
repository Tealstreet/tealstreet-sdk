import { describe, expect, it, vi } from 'vitest';

import { OrderType } from '@tealstreet/safe-cex/src/types';

import type { CommandContext } from '../Command';
import { executeCommand } from '../CommandExecutor';
import { parseArgs } from '../parseArgs';
import type { CLIPlatformAdapter, ExchangeLike } from '../../types';
import { BuyCommand } from './BuyCommand';
import { SellCommand } from './SellCommand';

const OPTION = 'BTC-26DEC26-100000-C-USDT';

const exchange = (): ExchangeLike =>
  ({
    name: 'bybit',
    store: {
      markets: [
        { symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.1 } },
        {
          symbol: OPTION,
          base: 'BTC',
          quote: 'USDT',
          precision: { amount: 0.01, price: 5 },
          option: { underlying: 'BTC', expiry: 1_798_272_000_000, strike: 100_000, right: 'call' },
        },
      ],
      tickers: [
        { symbol: 'BTCUSDT', last: 90_000 },
        { symbol: OPTION, last: 1_200, bid: 1_150, ask: 1_250, mark: 1_200 },
      ],
      orders: [],
      positions: [],
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn().mockResolvedValue(['order-1']),
  }) as unknown as ExchangeLike;

const run = (command: BuyCommand | SellCommand, line: string, venue: ExchangeLike) =>
  command.execute({
    raw: line,
    args: parseArgs(line),
    symbol: OPTION,
    accountName: 'bybit-main',
    exchange: venue,
    adapter: { print: vi.fn(), printInfo: vi.fn(), printError: vi.fn(), printSuccess: vi.fn(), printWarning: vi.fn() },
  } as unknown as CommandContext);

describe('--iv on order commands', () => {
  it('sends a fraction as impliedVolatility on an option limit order', async () => {
    const venue = exchange();
    const result = await run(new BuyCommand(), `buy ${OPTION} $120 at 1200 --iv 0.62`, venue);
    expect(result.success).toBe(true);
    expect(venue.placeOrder).toHaveBeenCalledWith(
      expect.objectContaining({ symbol: OPTION, type: OrderType.Limit, impliedVolatility: 0.62 }),
    );
  });

  it('reads a percent as a fraction', async () => {
    const venue = exchange();
    await run(new SellCommand(), `sell ${OPTION} $120 at 1200 --iv 62%`, venue);
    expect(venue.placeOrder).toHaveBeenCalledWith(expect.objectContaining({ impliedVolatility: 0.62 }));
  });

  it('leaves impliedVolatility off an order without --iv', async () => {
    const venue = exchange();
    await run(new BuyCommand(), `buy ${OPTION} $120 at 1200`, venue);
    expect(vi.mocked(venue.placeOrder!).mock.calls[0][0]).not.toHaveProperty('impliedVolatility');
  });

  it('refuses --iv on a market order before anything is sent', async () => {
    const venue = exchange();
    await expect(run(new BuyCommand(), `buy ${OPTION} $120 --iv 0.62`, venue)).rejects.toThrow(/limit order/);
    expect(venue.placeOrder).not.toHaveBeenCalled();
  });

  it.each(['0', '-0.5', 'high'])('refuses --iv %s', async (value) => {
    const venue = exchange();
    await expect(run(new BuyCommand(), `buy ${OPTION} $120 at 1200 --iv=${value}`, venue)).rejects.toThrow(
      /--iv must be a positive volatility/,
    );
    expect(venue.placeOrder).not.toHaveBeenCalled();
  });

  it('refuses a bare --iv that reads as a percent', async () => {
    const venue = exchange();
    await expect(run(new BuyCommand(), `buy ${OPTION} $120 at 1200 --iv 62`, venue)).rejects.toThrow(
      /write --iv 62% if you meant 62%/,
    );
    expect(venue.placeOrder).not.toHaveBeenCalled();
  });

  it('refuses --iv on a market that is not an option', async () => {
    const venue = exchange();
    await expect(run(new BuyCommand(), 'buy BTCUSDT $900 at 90000 --iv 0.62', venue)).rejects.toThrow(
      /applies only to option markets/,
    );
    expect(venue.placeOrder).not.toHaveBeenCalled();
  });

  /** The executor refuses dash tokens on order commands before dispatch; `--iv` is the one buy/sell flag it lets through. */
  describe('through executeCommand', () => {
    const exec = async (line: string) => {
      const venue = exchange();
      const adapter = new Proxy(
        {},
        { get: (_, key) => (key === 'listAccounts' || key === 'getActiveAccounts' ? () => [] : () => undefined) },
      ) as unknown as CLIPlatformAdapter;
      const result = await executeCommand(line, OPTION, 'bybit-main', venue, adapter);
      return { result, venue };
    };

    it.each([
      `buy ${OPTION} $120 at 1200 --iv 0.62`,
      `b ${OPTION} $120 at 1200 --iv=0.62`,
      `sell ${OPTION} $120 at 1200 --iv 62%`,
    ])('places %s with impliedVolatility', async (line) => {
      const { venue } = await exec(line);
      expect(venue.placeOrder).toHaveBeenCalledWith(expect.objectContaining({ impliedVolatility: 0.62 }));
    });

    it.each([
      [`buy ${OPTION} $120 at 1200 --iv -1`, '--iv'],
      [`buy ${OPTION} $120 at 1200 --iv`, '--iv'],
      [`buy ${OPTION} $120 at 1200 --iv=`, '--iv='],
      [`close --iv 0.5 ${OPTION}`, '--iv'],
    ])('still refuses %s', async (line, token) => {
      const { result, venue } = await exec(line);
      expect((result as { error?: string }).error).toContain(`refusing "${token}"`);
      expect(venue.placeOrder).not.toHaveBeenCalled();
    });
  });
});
