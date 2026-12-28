import { describe, expect, it, vi } from 'vitest';
import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import { routeCommands } from './router';

// Do not mock executeCommand: actual BuyCommand -> executor catch -> worker
// router is where structured errors used to become only a string.
describe('normal CLI worker command failure attribution', () => {
  it.each(['COMMAND_TIMEOUT', 'ENGINE_DISPOSED', 'ENGINE_DEAD'])(
    'preserves %s and caller IDs from a real buy command',
    async (code) => {
      const error = Object.assign(new Error('placement interrupted'), {
        code,
        command: 'placeOrders',
        outcome: 'unknown',
        timeoutMs: 120000,
        clientOrderIds: ['caller-1', 'caller-2'],
      });
      const { exchange, emit, placeOrder } = fixture(error);
      await routeCommands(exchange, 'BTCUSDT', 'buy 100$', 'request-1');
      expect(placeOrder).toHaveBeenCalledTimes(1);
      const replies = emit.mock.calls.filter(([event]) => event === 'exec-result');
      expect(replies).toHaveLength(1);
      expect(replies[0][1]).toMatchObject({
        reqId: 'request-1',
        handled: true,
        success: false,
        error: 'placement interrupted',
        errorReported: true,
        errorDetails: {
          message: 'placement interrupted',
          code,
          command: 'placeOrders',
          outcome: 'unknown',
          timeoutMs: 120000,
          clientOrderIds: ['caller-1', 'caller-2'],
        },
      });
      expect(structuredClone(replies[0][1])).toEqual(replies[0][1]);
    },
  );

  it('reports an actual buy rejection once when no reqId was requested', async () => {
    const { exchange, emit, placeOrder } = fixture(
      Object.assign(new Error('write interrupted'), {
        code: 'COMMAND_TIMEOUT',
        command: 'placeOrders',
        outcome: 'unknown',
        clientOrderId: 'caller',
      }),
    );
    await routeCommands(exchange, 'BTCUSDT', 'buy 100$');
    expect(placeOrder).toHaveBeenCalledTimes(1);
    const logs = emit.mock.calls.filter(([event]) => event === 'exec-log');
    expect(logs).toEqual([['exec-log', { message: 'Error: Command failed: write interrupted' }]]);
    expect(emit.mock.calls.some(([event]) => event === 'exec-result')).toBe(false);
  });

  it('preserves acknowledged partial IDs as known rejection without claiming all writes are unknown', async () => {
    const error = Object.assign(new Error('second leg rejected'), {
      code: 'ORDER_REJECTED',
      partialOrderIds: ['venue-1'],
      partialOrderCount: 1,
      totalOrderCount: 2,
      failedOrderIndex: 1,
    });
    const { exchange, emit, placeOrder } = fixture(error);
    await routeCommands(exchange, 'BTCUSDT', 'buy 100$', 'partial');
    expect(placeOrder).toHaveBeenCalledTimes(1);
    const result = emit.mock.calls.find(([event]) => event === 'exec-result')?.[1];
    expect(result).toMatchObject({
      reqId: 'partial',
      success: false,
      error: 'second leg rejected. Placed: ID venue-1.',
      errorDetails: {
        code: 'ORDER_REJECTED',
        partialOrderIds: ['venue-1'],
        partialOrderCount: 1,
        totalOrderCount: 2,
        failedOrderIndex: 1,
      },
    });
    expect(result.errorDetails).not.toHaveProperty('outcome');
    expect(result.errorDetails).not.toHaveProperty('clientOrderIds');
  });

  it('raises one error event for a lost order of any command', async () => {
    const { exchange, emit } = fixture(Object.assign(new Error('lost'), { outcome: 'unknown' }));
    await routeCommands(exchange, 'BTCUSDT', 'buy 100$');
    expect(emit.mock.calls.filter(([event]) => event === 'error')).toEqual([['error', 'lost']]);
  });

  it.each([
    ['nope; buy', undefined, 'notSent'],
    ['buy; buy', undefined, 'notSent'],
    ['buy 100$; buy', { outcome: 'notSent' }, 'notSent'],
    ['buy 100$; buy', { outcome: 'rejected' }, 'rejected'],
    ['buy 100$; buy', { outcome: 'unknown' }, 'unknown'],
    ['buy 100$; buy', {}, 'unknown'],
    ['buy 100$; buy', 'accepted', 'rejected'],
    ['@buy 100$; buy', 'accepted', 'unknown'],
  ])('answers "%s" after %o as %s', async (command, first, outcome) => {
    const { exchange, emit, placeOrder } = fixture(Object.assign(new Error('no'), first));
    if (first === 'accepted') placeOrder.mockResolvedValue(['a']);
    await routeCommands(exchange, 'BTCUSDT', command, 'chain');
    const result = emit.mock.calls.find(([event]) => event === 'exec-result')?.[1];
    expect(result).toMatchObject({ success: false, errorDetails: { outcome } });
  });

  it.each([
    ['one accepted and one lost', [['a'], { outcome: 'unknown' }], 1],
    ['one accepted and one refused', [['a'], { outcome: 'rejected' }], 0],
  ])('shows a macro swarm with %s to a caller that reads no reply', async (_name, answers, shown) => {
    const { exchange, emit, placeOrder } = fixture(new Error('unused'));
    for (const answer of answers) {
      if (Array.isArray(answer)) placeOrder.mockResolvedValueOnce(answer);
      else placeOrder.mockRejectedValueOnce(Object.assign(new Error('no'), answer));
    }
    await routeCommands(exchange, 'BTCUSDT', 'swarm buy 1000$ into 2');
    expect(placeOrder).toHaveBeenCalledTimes(2);
    const errors = emit.mock.calls.filter(([event]) => event === 'error');
    expect(errors).toHaveLength(shown);
    if (shown) expect(errors[0][1]).toMatch(/1 placed \(order IDs a\), 1 BTCUSDT buy .*We couldn’t confirm this order\./);
  });
});

function fixture(error: Error) {
  const emit = vi.fn();
  const placeOrder = vi.fn().mockRejectedValue(error);
  const exchange = {
    name: 'binance',
    store: {
      markets: [{ id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 } }],
      tickers: [{ symbol: 'BTCUSDT', last: 50000 }],
      orders: [],
      positions: [],
    },
    emitter: { emit, on: vi.fn(), off: vi.fn() },
    placeOrder,
  } as unknown as Exchange;
  return { exchange, emit, placeOrder };
}
