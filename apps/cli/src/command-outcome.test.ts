import { expect, it, vi } from 'vitest';

import { executeCommand } from '../../../packages/cli-core/src/commands/CommandExecutor';
import { MemoryPreprocessStore, preprocessCommand } from '../../../packages/cli-core/src/preprocess';
import { clearTriggers, listTriggers } from '../../../packages/cli-core/src/triggers/triggerRegistry';
import type { ExchangeLike } from '../../../packages/cli-core/src/types';
import { WorkerPlatformAdapter } from '../../../packages/cli-core/src/worker-host/WorkerPlatformAdapter';
import { commandResultError, runCommandWithRetries } from './command-outcome';

it.each(['COMMAND_TIMEOUT', 'ENGINE_DISPOSED', 'ENGINE_DEAD', 'COMMAND_DEADLINE_FAILED', 'ENGINE_PROTOCOL_ERROR'])(
  'preserves real buy-command attribution and refuses retry after %s with unknown outcome', async (code) => {
    const interrupted = Object.assign(new Error('Reconcile before retrying'), {
      code, command: 'placeOrders', outcome: 'unknown', clientOrderIds: ['caller-parent', 'caller-child'],
    });
    const { exchange, placeOrder } = fixture(interrupted);
    const run = async () => {
      const result = await executeCommand('buy 100$', 'BTCUSDT', undefined, exchange, new WorkerPlatformAdapter(exchange));
      if (result.success === false) throw commandResultError(result);
    };
    const failure = await runCommandWithRetries(run, 3).catch((error: unknown) => error);
    expect(placeOrder).toHaveBeenCalledTimes(1);
    expect(failure).toMatchObject({
      message: 'Reconcile before retrying', code, command: 'placeOrders', outcome: 'unknown',
      clientOrderIds: ['caller-parent', 'caller-child'], alreadyReported: true,
    });
  },
);

it('keeps accepted partial order IDs through the actual CLI and refuses to repeat the whole placement', async () => {
  const rejected = Object.assign(new Error('Second order rejected'), {
    partialOrderIds: ['accepted-native-id'], partialOrderCount: 1, totalOrderCount: 2, failedOrderIndex: 1,
  });
  const { exchange, placeOrder } = fixture(rejected);
  const failure = await runCommandWithRetries(async () => {
    const result = await executeCommand('buy 100$', 'BTCUSDT', undefined, exchange, new WorkerPlatformAdapter(exchange));
    if (result.success === false) throw commandResultError(result);
  }, 3).catch((error: unknown) => error);
  expect(placeOrder).toHaveBeenCalledTimes(1);
  expect(failure).toMatchObject({
    // The words now name the placed order too (TEAL-1173); the fields a script reads are unchanged.
    message: 'Second order rejected. Placed: ID accepted-native-id.', partialOrderIds: ['accepted-native-id'],
    partialOrderCount: 1, totalOrderCount: 2, failedOrderIndex: 1, alreadyReported: true,
  });
  expect(failure).not.toHaveProperty('outcome');
});

it('allows the requested retries while nothing was sent and preserves terminal metadata', async () => {
  const refused = Object.assign(new Error('Order not sent'), { outcome: 'notSent', code: 400, alreadyReported: true });
  const run = vi.fn().mockRejectedValue(refused);
  const failure = await runCommandWithRetries(run, 2).catch((error: unknown) => error);
  expect(run).toHaveBeenCalledTimes(3);
  expect(failure).toMatchObject({
    message: '(after 2 retries) Order not sent', code: 400, outcome: 'notSent', alreadyReported: true,
  });
});

it('stops retrying as soon as a refusal before sending is followed by success', async () => {
  const run = vi.fn()
    .mockRejectedValueOnce(Object.assign(new Error('Price not available, try again'), { outcome: 'notSent' }))
    .mockResolvedValue(undefined);
  await expect(runCommandWithRetries(run, 3)).resolves.toBeUndefined();
  expect(run).toHaveBeenCalledTimes(2);
});

it.each([
  ['a rejection', { outcome: 'rejected' }],
  ['a rejection with a code', { outcome: 'rejected', code: 400, kind: 'insufficientBalance' }],
  ['an unknown outcome', { outcome: 'unknown' }],
  ['no outcome', {}],
  ['no outcome but a code', { code: 400 }],
])('never repeats a command that ended with %s', async (_name, fields) => {
  const error = Object.assign(new Error('Order failed'), fields);
  const run = vi.fn().mockRejectedValue(error);
  await expect(runCommandWithRetries(run, 3)).rejects.toBe(error);
  expect(run).toHaveBeenCalledTimes(1);
});

it.each([
  ['buy', 2], // refused before anything was sent
  ['buy 100$', 1], // refused by the exchange
  ['nuke', 1], // failed after it started, and the command returned the error
  ['swarm buy 100$ into 2', 1],
])('retries the real command "%s" only when nothing was sent', async (command, runs) => {
  const { exchange } = fixture(Object.assign(new Error('no'), { outcome: 'rejected' }));
  Object.assign(exchange, { nuke: vi.fn().mockRejectedValue(Object.assign(new Error('lost'), { outcome: 'unknown' })) });
  const run = vi.fn(async () => {
    const result = await executeCommand(command, 'BTCUSDT', undefined, exchange, new WorkerPlatformAdapter(exchange));
    if (result.success === false) throw commandResultError(result);
  });
  await expect(runCommandWithRetries(run, 1)).rejects.toThrow();
  expect(run).toHaveBeenCalledTimes(runs);
});

it.each([
  ['lost', { outcome: 'unknown' }],
  ['missing', {}],
])('never sets a second trigger when the answer to "retry N when" is %s', async (_name, fields) => {
  const { exchange } = fixture(new Error('unused'));
  const adapter = Object.assign(new WorkerPlatformAdapter(exchange), { runChain: vi.fn() });
  const { steps } = preprocessCommand('retry 3 when (price >= 60000) (buy 100$)', {
    symbol: 'BTCUSDT', exchange, store: new MemoryPreprocessStore(),
  });
  expect(steps).toMatchObject([{ command: 'when (price >= 60000) (buy 100$)', retry: 3 }]);
  const lost = Object.assign(new Error('No answer'), fields);
  const run = vi.fn(async () => {
    const result = await executeCommand(steps[0].command, 'BTCUSDT', undefined, exchange, adapter);
    if (result.success === false) throw commandResultError(result);
    throw lost;
  });
  clearTriggers();
  try {
    await expect(runCommandWithRetries(run, steps[0].retry!)).rejects.toBe(lost);
    expect(run).toHaveBeenCalledTimes(1);
    expect(listTriggers()).toHaveLength(1);
  } finally {
    clearTriggers();
  }
});

it('does not require an ID array to respect a positive known accepted count', async () => {
  const error = Object.assign(new Error('One accepted order'), { partialOrderCount: 1 });
  const run = vi.fn().mockRejectedValue(error);
  await expect(runCommandWithRetries(run, 3)).rejects.toBe(error);
  expect(run).toHaveBeenCalledTimes(1);
});

it.each([
  ['a write the engine left unclassified', { command: 'placeOrders' }],
  ['a protective edit that lost its stop', { outcome: 'rejected', protection: 'unprotected' }],
  ['an amend applied beside a refused one', {
    outcome: 'rejected',
    elements: [
      { index: 0, status: 'applied', effect: 'amend', targetOrderId: 'moved' },
      { index: 1, status: 'notSent', error: { message: 'refused', outcome: 'notSent' } },
    ],
  }],
])('never repeats %s', async (_name, details) => {
  const error = Object.assign(new Error('failed'), details);
  const run = vi.fn().mockRejectedValue(error);
  await expect(runCommandWithRetries(run, 3)).rejects.toBe(error);
  expect(run).toHaveBeenCalledTimes(1);
});

it.each([-1, 11, NaN, Infinity, 1.5])('refuses an invalid retry count %s before dispatch', async (retries) => {
  const run = vi.fn();
  await expect(runCommandWithRetries(run, retries)).rejects.toThrow('Retry count must be from 0 to 10');
  expect(run).not.toHaveBeenCalled();
});

function fixture(error: Error) {
  const placeOrder = vi.fn().mockRejectedValue(error);
  const exchange = {
    name: 'binance', store: {
      markets: [{ symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 } }],
      tickers: [{ symbol: 'BTCUSDT', last: 50000 }], orders: [], positions: [],
    },
    emitter: { emit: vi.fn(), on: vi.fn(), off: vi.fn() }, placeOrder,
  } as unknown as ExchangeLike;
  return { exchange, placeOrder };
}
