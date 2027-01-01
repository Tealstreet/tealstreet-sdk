import type { ExchangeName, Market, Order, PlaceOrderOpts } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderType } from '../../types';
import { nativeOrder } from '../cutover/nativeOrder';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { adoptEngineCapabilities } from '../fixtures/engineCapabilities';

vi.mock('../../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('../reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../../exchanges/rust/betaVenues')>());
});

const names = [
  'phemex',
  'okx',
  'okxeu',
  'okxdemo',
  'okxeudemo',
  'asterdex',
  'bitget',
  'bitgetinverse',
  'bitgetusdc',
  'blofin',
  'bitrue',
] as const;
const market: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 10 }, leverage: { min: 1, max: 100 } },
};
const order = (extra: Partial<PlaceOrderOpts> = {}): PlaceOrderOpts => ({
  symbol: 'BTCUSDT',
  side: OrderSide.Buy,
  type: OrderType.Limit,
  amount: 1,
  price: 100,
  ...extra,
});
const running: RustEngineExchange[] = [];
const setup = (name: ExchangeName) => {
  const store = new FrameStore();
  applyReferenceFixture(
    store,
    { markets: [market] },
    store.markets.map((row) => row.symbol),
  );
  const exchange = new RustEngineExchange(
    name,
    { key: 'fixture', secret: 'fixture', passphrase: 'fixture-presentation' },
    store,
  );
  const command = vi.fn<(command: Record<string, unknown>) => Promise<unknown>>().mockResolvedValue(['native-order']);
  // The cancel of what is left on the account names no coin, so it is apart from the scopes tested here.
  const account = vi.fn<(command: Record<string, unknown>) => Promise<unknown>>().mockResolvedValue([]);
  const send = (input: Record<string, unknown>) => (input.op === 'cancelAccountOrders' ? account : command)(input);
  Object.assign(exchange, { host: { command: send, dispose: vi.fn() } });
  adoptEngineCapabilities(exchange);
  vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => {});
  running.push(exchange);
  return { exchange, command, store, account };
};
afterEach(() => running.splice(0).forEach((exchange) => exchange.dispose()));

describe('Rust cancel-all placement scopes', () => {
  it.each(names)('%s cancels an acknowledged placement before its first store frame', async (name) => {
    const { exchange, command, store } = setup(name);
    await exchange.placeOrder(order());
    expect(store.orders).toEqual([]);
    await exchange.cancelAllOrders();
    expect(command.mock.calls.map(([call]) => call)).toEqual([
      { op: 'placeOrders', orders: [order()] },
      { op: 'cancelSymbolOrders', symbol: 'BTCUSDT' },
    ]);
  });

  it.each(names)('%s dispatches cancel-all while placement is still in flight', async (name) => {
    const { exchange, command } = setup(name);
    let finish!: (ids: string[]) => void;
    const pending = new Promise<string[]>((resolve) => {
      finish = resolve;
    });
    command.mockImplementation((call) => (call.op === 'placeOrders' ? pending : pending.then(() => [])));
    const placed = exchange.placeOrder(order());
    const canceled = exchange.cancelAllOrders();
    expect(command.mock.calls.map(([call]) => call.op)).toEqual(['placeOrders', 'cancelSymbolOrders']);
    let completed = false;
    void canceled.then(() => {
      completed = true;
    });
    await Promise.resolve();
    expect(completed).toBe(false);
    finish(['native-order']);
    await expect(placed).resolves.toEqual(['native-order']);
    await canceled;
    expect(completed).toBe(true);
  });

  it('ends with a cancel of what is left on the account, which keeps new stops (TEAL-1426)', async () => {
    const { exchange, command, account } = setup('okx');
    command.mockRejectedValue(new Error('refused'));
    await expect(exchange.cancelAllOrders(['BTCUSDT'])).rejects.toThrow('refused');
    expect(account).toHaveBeenCalledExactlyOnceWith({ op: 'cancelAccountOrders', keepNewStops: true });
    expect(command.mock.invocationCallOrder[0]).toBeLessThan(account.mock.invocationCallOrder[0]);
  });

  // TEAL-1409: an order without an answer may still arrive, so "all cancelled" would be wrong.
  const unconfirmed = () => {
    const message = 'An earlier order hasn’t been confirmed and may still be open. Check your open orders.';
    return Object.assign(new Error(message), { outcome: 'unknown' });
  };

  it('asks for a coin held since an earlier page, though no order is listed on it', async () => {
    const { exchange, command } = setup('okx');
    Object.assign((exchange as any).host, { unansweredOrders: () => 'BTCUSDT,ETHUSDT' });
    command.mockRejectedValue(unconfirmed());
    await expect(exchange.cancelAllOrders()).rejects.toMatchObject({
      outcome: 'unknown',
      message: unconfirmed().message,
    });
    expect(command.mock.calls.map(([call]) => call.symbol)).toEqual(['BTCUSDT', 'ETHUSDT']);
  });

  it.each([
    ['holds the whole account', () => ''],
    [
      'cannot say what it holds',
      () => {
        throw new Error('no answer');
      },
    ],
  ])('is not confirmed when no coin is known and the engine %s', async (_, unansweredOrders) => {
    const { exchange, command } = setup('okx');
    Object.assign((exchange as any).host, { unansweredOrders });
    await expect(exchange.cancelAllOrders()).rejects.toMatchObject({
      outcome: 'unknown',
      message: unconfirmed().message,
    });
    expect(exchange.emitAndLogError).toHaveBeenCalledOnce();
    expect(command).not.toHaveBeenCalled();
    // The orders it does know are still cancelled.
    await exchange.cancelAllOrders(['BTCUSDT']).catch(() => undefined);
    expect(command.mock.calls.map(([call]) => call)).toEqual([{ op: 'cancelSymbolOrders', symbol: 'BTCUSDT' }]);
  });

  it('is done when nothing is held and nothing is open', async () => {
    const { exchange } = setup('okx');
    Object.assign((exchange as any).host, { unansweredOrders: () => undefined });
    await expect(exchange.cancelAllOrders()).resolves.toBeUndefined();
  });

  it('keeps the outcome unknown beside a coin whose cancel was refused, and names both', async () => {
    const { exchange, command } = setup('okx');
    Object.assign((exchange as any).host, { unansweredOrders: () => 'BTCUSDT,ETHUSDT' });
    command.mockRejectedValueOnce(unconfirmed()).mockRejectedValueOnce(new Error('refused'));
    const error = await exchange.cancelAllOrders().catch((failure: unknown) => failure);
    expect(error).toMatchObject({ outcome: 'unknown' });
    expect(String(error)).toMatch(/cancel-all failed: BTCUSDT: An earlier order.*; ETHUSDT: refused/);
  });

  it('retains rejected or uncertain placement scopes conservatively across later cancel-all calls', async () => {
    const { exchange, command } = setup('phemex');
    command.mockRejectedValueOnce(new Error('placement rejected or response lost'));
    await expect(exchange.placeOrder(order())).rejects.toThrow('placement rejected');
    await exchange.cancelAllOrders();
    await exchange.cancelAllOrders();
    expect(command.mock.calls.slice(1).map(([call]) => call)).toEqual([
      { op: 'cancelSymbolOrders', symbol: 'BTCUSDT' },
      { op: 'cancelSymbolOrders', symbol: 'BTCUSDT' },
    ]);
  });

  it('attempts later acknowledged scopes after an invalid attempted symbol rejects cancellation', async () => {
    const { exchange, command, store } = setup('phemex');
    command.mockImplementation(async (call) => {
      if (call.op === 'placeOrders' && (call.orders as PlaceOrderOpts[])[0].symbol === 'INVALID') {
        throw new Error('unknown placement symbol');
      }
      if (call.op === 'cancelSymbolOrders' && call.symbol === 'INVALID') {
        throw new Error('unknown cancellation symbol');
      }
      return ['native-order'];
    });
    await expect(exchange.placeOrder(order({ symbol: 'INVALID' }))).rejects.toThrow('unknown placement symbol');
    await exchange.placeOrder(order());
    expect(store.orders).toEqual([]);
    await expect(exchange.cancelAllOrders()).rejects.toThrow('INVALID: unknown cancellation symbol');
    expect(
      command.mock.calls.filter(([call]) => call.op === 'cancelSymbolOrders').map(([call]) => call.symbol),
    ).toEqual(['INVALID', 'BTCUSDT']);
    // Failed scopes remain retained; a later call cannot silently forget uncertainty.
    await expect(exchange.cancelAllOrders()).rejects.toThrow('INVALID: unknown cancellation symbol');
    expect(command.mock.calls.filter(([call]) => call.op === 'cancelSymbolOrders')).toHaveLength(4);
  });

  it('reports every cancellation failure after attempting the complete scope set', async () => {
    const { exchange, command } = setup('okx');
    await exchange.placeOrders([order(), order({ symbol: 'ETHUSDT' }), order({ symbol: 'SOLUSDT' })]);
    command.mockImplementation(async (call) => {
      if (call.symbol !== 'SOLUSDT') throw new Error(`rejected ${call.symbol}`);
      return [];
    });
    await expect(exchange.cancelAllOrders()).rejects.toThrow('BTCUSDT: rejected BTCUSDT; ETHUSDT: rejected ETHUSDT');
    expect(command.mock.calls.slice(1).map(([call]) => call.symbol)).toEqual(['BTCUSDT', 'ETHUSDT', 'SOLUSDT']);
  });

  it('unions stored and attempted scopes, deduplicates them, and sends them at once', async () => {
    const { exchange, command, store } = setup('okx');
    applyReferenceFixture(
      store,
      {
        orders: [
          nativeOrder({ id: 'external', symbol: 'ETHUSDT' }),
          nativeOrder({ id: 'existing', symbol: 'BTCUSDT' }),
        ] as Order[],
      },
      store.markets.map((row) => row.symbol),
    );
    await exchange.placeOrders([order(), order({ symbol: 'SOLUSDT' })]);
    let finish!: () => void;
    command.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    const canceled = exchange.cancelAllOrders();
    // One read of the exchange's own list can then serve every coin (TEAL-1215).
    expect(command.mock.calls.slice(1).map(([call]) => call.symbol)).toEqual(['ETHUSDT', 'BTCUSDT', 'SOLUSDT']);
    finish();
    await canceled;
    expect(command.mock.calls.slice(1).map(([call]) => call.symbol)).toEqual(['ETHUSDT', 'BTCUSDT', 'SOLUSDT']);
  });

  it('does not retain placement scopes rejected by wrapper preflight', async () => {
    const phemex = setup('phemex');
    await expect(phemex.exchange.placeOrder(order({ amount: NaN }))).rejects.toThrow('finite');
    await phemex.exchange.cancelAllOrders();
    expect(phemex.command).not.toHaveBeenCalled();
    const aster = setup('asterdex');
    await expect(aster.exchange.placeOrder(order({ clientOrderId: 'caller123' }))).rejects.toThrow(/clientOrderId/);
    await aster.exchange.cancelAllOrders();
    expect(aster.command).not.toHaveBeenCalled();
  });

  it.each(names.filter((name) => name !== 'asterdex'))('%s forwards caller IDs unchanged', async (name) => {
    const { exchange, command } = setup(name);
    const submitted = order({ clientOrderId: 'caller123' });
    await exchange.placeOrder(submitted);
    await exchange.cancelAllOrders();
    expect(command).toHaveBeenNthCalledWith(1, { op: 'placeOrders', orders: [submitted] });
    expect(submitted.clientOrderId).toBe('caller123');
  });

  it('cancels an open-order venue by its native read plus symbols this session placed', async () => {
    const { exchange, command, store } = setup('backpack');
    // Native open orders can lag a placement ack; the placed symbol is cancelled anyway.
    Object.defineProperty(exchange, 'fetchOrders', { value: async () => store.orders });
    await exchange.placeOrder(order());
    await exchange.cancelAllOrders();
    expect(command).toHaveBeenCalledTimes(2);
    expect(command.mock.calls[1][0]).toMatchObject({ op: 'cancelSymbolOrders', symbol: order().symbol });
  });

  it.each(['woo', 'grvt', 'polymarket'] as const)('preserves %s global cancel-all override', async (name) => {
    const { exchange, command } = setup(name);
    await exchange.cancelAllOrders();
    expect(command).toHaveBeenCalledExactlyOnceWith({ op: 'cancelSymbolOrders', symbol: '' });
  });

  it.each(['kodiakfi', 'mode', 'what', 'woofi'] as const)(
    '%s cancels every product through its native global endpoint even with an empty store',
    async (name) => {
      const { exchange, command, store } = setup(name);
      await exchange.cancelAllOrders();
      applyReferenceFixture(
        store,
        { orders: [nativeOrder({ id: 'unrelated', symbol: 'ETHUSDT' })] as Order[] },
        store.markets.map((row) => row.symbol),
      );
      await exchange.cancelAllOrders();
      expect(command.mock.calls.map(([call]) => call)).toEqual([
        { op: 'cancelSymbolOrders', symbol: '' },
        { op: 'cancelSymbolOrders', symbol: '' },
      ]);
    },
  );

  it('skips every remaining scope if the account is disposed during cancellation', async () => {
    const { exchange, command, account } = setup('blofin');
    await exchange.placeOrders([order(), order({ symbol: 'ETHUSDT' })]);
    command.mockImplementationOnce(async () => {
      exchange.dispose();
    });
    await exchange.cancelAllOrders();
    expect(command.mock.calls.slice(1).map(([call]) => call.symbol)).toEqual(['BTCUSDT']);
    expect(account).not.toHaveBeenCalled();
  });
});
