import { describe, expect, it, vi } from 'vitest';

import { serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';

import { runCommandWithRetries, commandResultError } from '../../../../apps/cli/src/command-outcome';
import { executeCommand } from '../commands/CommandExecutor';
import type { CLIPlatformAdapter, ExchangeLike } from '../types';

/**
 * TEAL-1108: a command of several requests answers for all of them, not for one.
 * The hosted twin of these cases is `sdk-rs/algos/exec/tests/multi_order.rs`.
 */
const UNCONFIRMED = 'We couldn’t confirm this order. Check Open Orders and Positions before trying again.';
type Answer = string[] | Error;
const failed = (message: string, outcome?: string) => Object.assign(new Error(message), outcome && { outcome });

const fixture = (command: string, answers: Answer[]) => {
  const side = command.includes('shorts') ? PositionSide.Short : PositionSide.Long;
  const venue = vi.fn(async (request: unknown) => {
    const answer = answers.shift();
    if (answer === undefined) throw new Error('unexpected request');
    if (answer instanceof Error) throw answer;
    // `close` succeeds only once the position is gone from the list.
    const { reduceOnly, symbol } = request as { reduceOnly?: boolean; symbol?: string };
    if (reduceOnly) exchange.store!.positions = exchange.store!.positions.filter((held) => held.symbol !== symbol);
    return answer;
  });
  const order = (id: string) => ({
    id, symbol: 'BTCUSDT', side: OrderSide.Buy, type: OrderType.Limit, status: OrderStatus.Open,
    price: 49000, amount: 1, filled: 0, remaining: 1, reduceOnly: false,
  });
  const exchange: ExchangeLike = {
    name: 'binance',
    store: {
      markets: ['BTC', 'ETH'].map((base) => ({
        id: `${base}USDT`, symbol: `${base}USDT`, base, quote: 'USDT', active: true,
        precision: { amount: 0.001, price: 0.5 },
      })),
      tickers: [{ symbol: 'BTCUSDT', last: 50000 }, { symbol: 'ETHUSDT', last: 2000 }],
      positions: ['BTCUSDT', 'ETHUSDT'].map((symbol) => ({ symbol, side, contracts: 1, entryPrice: 1000 })),
      orders: [order('one'), order('two')],
      loaded: { positions: true, positionsComplete: true },
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: venue,
    updateOrder: venue,
  } as unknown as ExchangeLike;
  const adapter = {
    print: vi.fn(), printInfo: vi.fn(), printError: vi.fn(), printSuccess: vi.fn(), printWarning: vi.fn(),
  } as unknown as CLIPlatformAdapter;
  const run = () => executeCommand(command, 'BTCUSDT', 'main', exchange, adapter);
  return { run, venue, adapter, exchange };
};
const run = (command: string, ...answers: Answer[]) => fixture(command, answers).run();

const ENTRIES = ['buy BTC,ETH $100', 'sell BTC,ETH $100'];
const CLOSES = ['close all', 'close longs', 'close shorts', 'close longs 50%'];

describe.each(ENTRIES)('%s', (command) => {
  it.each(['notSent', 'rejected'])('never reads as not sent when a later order is %s', async (outcome) => {
    const result = await run(command, ['real-1'], failed('no margin', outcome));
    expect(result).toMatchObject({
      success: false,
      error: 'Placed: BTCUSDT (order IDs real-1). Not placed: ETHUSDT (no margin).',
      errorDetails: { outcome: 'rejected', partialOrderIds: ['real-1'], totalOrderCount: 2, failedOrderIndex: 1 },
    });
    // The host's own reader discards a malformed journal whole.
    expect(serializeCommandError(result.errorDetails).elements?.map((row) => row.status)).toEqual(['placed', 'notSent']);
  });

  it.each(['unknown', undefined])('is unknown when a later order is lost (%s)', async (outcome) => {
    expect(await run(command, ['real-1'], failed('lost', outcome))).toMatchObject({
      success: false,
      error: `Placed: BTCUSDT (order IDs real-1). Not confirmed: ETHUSDT (lost). ${UNCONFIRMED}`,
      errorDetails: { outcome: 'unknown', partialOrderIds: ['real-1'] },
    });
  });

  it.each(['notSent', 'rejected', 'unknown'])('stops at a first order that is %s and keeps that outcome', async (outcome) => {
    const { run: execute, venue } = fixture(command, [failed('first', outcome)]);
    const result = await execute();
    expect(venue).toHaveBeenCalledOnce();
    expect(result).toMatchObject({ success: false, errorDetails: { outcome, partialOrderIds: [] } });
    expect(result.error).toContain('BTCUSDT (first)');
    expect(result.error).toContain('ETHUSDT (not attempted)');
  });
});

describe.each(CLOSES)('%s', (command) => {
  it.each([
    ['notSent', false], ['notSent', true], ['rejected', false], ['rejected', true],
  ])('fails, names the open position and keeps the accepted ID when one is %s (first: %s)', async (outcome, first) => {
    const answers: Answer[] = [['real-1'], failed('no', outcome)];
    const { run: execute, venue, adapter } = fixture(command, first ? answers.reverse() : answers);
    expect(await execute()).toMatchObject({
      success: false,
      error: '1 position(s) not closed.',
      errorDetails: { outcome: 'rejected', partialOrderIds: ['real-1'], partialOrderCount: 1 },
    });
    expect(venue).toHaveBeenCalledTimes(2);
    expect(adapter.printError).toHaveBeenCalledWith(`${first ? 'BTCUSDT' : 'ETHUSDT'}: no`);
    expect(adapter.printSuccess).not.toHaveBeenCalled();
  });

  it.each([
    ['accepted', ['real-1']], ['not sent', failed('no', 'notSent')], ['rejected', failed('no', 'rejected')],
  ] as [string, Answer][])('is unknown when one is lost and the other %s', async (_name, other) => {
    for (const answers of [[other, failed('lost', 'unknown')], [failed('lost', 'unknown'), other]]) {
      const result = await run(command, ...answers);
      expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
      expect(result.error).toContain('may still be open');
      expect(result.errorDetails?.partialOrderIds).toEqual(Array.isArray(other) ? other : undefined);
    }
  });

  it.each(['notSent', 'rejected'])('is not sent only when every close was (second: %s)', async (outcome) => {
    const result = await run(command, failed('a', 'notSent'), failed('b', outcome));
    expect(result).toMatchObject({ success: false, errorDetails: { outcome } });
    expect(result.errorDetails?.partialOrderCount).toBeUndefined();
  });
});

it('close of named symbols keeps the first when the second is refused', async () => {
  expect(await run('close BTC,ETH', ['real-1'], failed('no', 'notSent'))).toMatchObject({
    success: false,
    error: '1 position(s) not closed.',
    errorDetails: { outcome: 'rejected', partialOrderIds: ['real-1'] },
  });
});

it('a close whose size cannot be worked out was not sent', async () => {
  const { exchange, run: execute, venue } = fixture('close BTC', []);
  exchange.store!.markets = [];
  await expect(execute()).resolves.toMatchObject({ success: false, errorDetails: { outcome: 'notSent' } });
  expect(venue).not.toHaveBeenCalled();
});

describe('bump', () => {
  it.each([
    ['notSent', false], ['notSent', true], ['rejected', false], ['rejected', true],
  ])('fails and names each order when one is %s (first: %s)', async (outcome, first) => {
    const answers: Answer[] = [[], failed('no', outcome)];
    const [moved, kept] = first ? ['two', 'one'] : ['one', 'two'];
    const result = await run('bump +10', ...(first ? answers.reverse() : answers));
    expect(result).toMatchObject({
      success: false,
      error: `Bumped: ${moved}. Not bumped: ${kept} (no).`,
      errorDetails: { outcome: 'rejected', partialOrderIds: [] },
    });
    expect(serializeCommandError(result.errorDetails).elements?.[first ? 1 : 0]).toEqual({
      index: first ? 1 : 0, status: 'applied', effect: 'amend', targetOrderId: moved,
    });
  });

  it.each([
    ['accepted', []], ['not sent', failed('no', 'notSent')], ['rejected', failed('no', 'rejected')],
  ] as [string, Answer][])('is unknown when one is lost and the other %s', async (_name, other) => {
    for (const answers of [[other, failed('lost', 'unknown')], [failed('lost', 'unknown'), other]]) {
      const result = await run('bump +10', ...answers);
      expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
      expect(result.error).toMatch(new RegExp(`${UNCONFIRMED}$`));
    }
  });

  it.each(['notSent', 'rejected'])('is not sent only when every amend was (second: %s)', async (outcome) => {
    expect(await run('bump +10', failed('a', 'notSent'), failed('b', outcome))).toMatchObject({
      success: false, errorDetails: { outcome },
    });
  });
});

it.each([...ENTRIES, ...CLOSES, 'bump +10'])('%s still succeeds when every request was accepted', async (command) => {
  const result = await run(command, ['a'], ['b']);
  expect(result.success).toBe(true);
  expect(result.errorDetails).toBeUndefined();
});

describe('retry', () => {
  const attempt = async (command: string, ...answers: Answer[]) => {
    const { run: execute, venue } = fixture(command, answers);
    await runCommandWithRetries(async () => {
      const result = await execute();
      if (result.success === false) throw commandResultError(result);
    }, 1).catch(() => undefined);
    return venue.mock.calls.length;
  };

  it.each([...ENTRIES, ...CLOSES, 'bump +10'])('%s is never repeated once part of it was accepted', async (command) => {
    expect(await attempt(command, ['a'], failed('no', 'notSent'), ['again'], ['again'])).toBe(2);
  });

  it.each([...CLOSES, 'bump +10'])('%s may be repeated when nothing was sent', async (command) => {
    expect(await attempt(command, failed('no', 'notSent'), failed('no', 'notSent'), ['a'], ['b'])).toBe(4);
  });
});
