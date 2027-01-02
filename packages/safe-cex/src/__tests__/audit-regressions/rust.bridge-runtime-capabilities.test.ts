import type { EngineCapabilities } from '@tealstreet/safe-cex-wasm/host';
import type { ExchangeName } from '../../types';

import { afterEach, expect, it, vi } from 'vitest';

import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { LOADED_FLAG } from '@tealstreet/safe-cex-wasm/wire';
import { CandleCache } from '../../candleCache/CandleCache';
import {
  attachedStopStartsWhenWhole,
  closingOrdersOnlyClose,
  closingSizedStopsOnlyClose,
  closingStopsOnlyClose,
  enforcesReduceOnly,
  linkedSellExits,
  linksRestingExits,
  refusesRestingEntryLegs,
} from '../../exchanges/base';
import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderType } from '../../types';
import { adoptEngineCapabilities, BYBIT_OPTION_CAPABILITIES } from '../fixtures/engineCapabilities';

vi.mock('../../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('../reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../../exchanges/rust/betaVenues')>());
});

const running: RustEngineExchange[] = [];
afterEach(() => {
  running.splice(0).forEach((exchange) => exchange.dispose());
  vi.restoreAllMocks();
});
const order = { symbol: 'BTCUSDT', type: OrderType.Limit, side: OrderSide.Buy, amount: 1, price: 100 };
const make = (name: ExchangeName, capabilities: Partial<EngineCapabilities>) => {
  const exchange = new RustEngineExchange(name, { key: 'fixture', secret: 'fixture' }, new FrameStore());
  const command = vi.fn().mockResolvedValue([]);
  // Markets loaded, as a running engine's are: candle reads wait for them first.
  Object.assign(exchange, { host: { command, dispose: vi.fn() }, nativeLoaded: LOADED_FLAG.MARKETS });
  adoptEngineCapabilities(exchange, capabilities);
  running.push(exchange);
  return { exchange, command };
};

it.each(['mode', 'txflow'] as const)(
  '%s pre-start operations reject visibly once with typed method-specific errors',
  async (name) => {
    vi.spyOn(console, 'trace').mockImplementation(() => {});
    for (const [method, call] of [
      ['fetchHistoricalOrders', (exchange: RustEngineExchange) => exchange.fetchHistoricalOrders({ orderId: '42' })],
      ['fetchHistoricalFills', (exchange: RustEngineExchange) => exchange.fetchHistoricalFills({ from: 1 })],
      [
        'fetchHistoricalPositions',
        (exchange: RustEngineExchange) => exchange.fetchHistoricalPositions({ account: 'fixture' }),
      ],
      ['fetchStpMode', (exchange: RustEngineExchange) => exchange.fetchStpMode()],
      ['changeStpMode', (exchange: RustEngineExchange) => exchange.changeStpMode('EXPIRE_TAKER')],
      ['placeOrders', (exchange: RustEngineExchange) => exchange.placeOrders([order])],
    ] as const) {
      const exchange = new RustEngineExchange(name, { key: '', secret: '' }, new FrameStore());
      running.push(exchange);
      const errors = vi.fn();
      exchange.on('error', errors);
      const start = vi.spyOn(exchange, 'start');
      const load = vi.spyOn(exchange, 'loadCapabilities');
      const failure = await call(exchange).then(
        () => undefined,
        (error: unknown) => error,
      );
      expect(failure).toBeInstanceOf(ExchangeError);
      expect(failure).toMatchObject({
        kind: 'invalidInput',
        outcome: 'notSent',
        errorReported: true,
        message: expect.stringContaining(`${name}.${method}: exchange has not started`),
      });
      expect(errors, method).toHaveBeenCalledOnce();
      expect(errors.mock.calls[0][0]).toBe((failure as Error).message);
      expect(errors.mock.calls[0][1]).toMatchObject({ classified: { kind: 'invalidInput', outcome: 'notSent' } });
      expect(start).not.toHaveBeenCalled();
      expect(load).not.toHaveBeenCalled();
      expect(exchange.engineCapabilities).toBeUndefined();
    }
  },
);

it.each([
  ['asProvided', -1, 1_000_000_000_000, -1, 1_000_000_000_000],
  ['secondsOrMilliseconds', 1.25, 1_000_000_000_000, 1250, 1_000_000_000_000_000],
  ['nonnegativeSecondsOrMilliseconds', -1, 1_000_000_000_000, undefined, 1_000_000_000_000],
] as const)(
  'uses %s history units independently of venue names',
  async (fillHistoryTime, from, to, expectedFrom, expectedTo) => {
    const { exchange, command } = make('binance', { fillHistoryTime });
    await exchange.fetchHistoricalFills({ from, to });
    expect(command).toHaveBeenCalledExactlyOnceWith({ op: 'fetchFills', from: expectedFrom, to: expectedTo });
  },
);

// 'unknown' is the frame reader's name; a server's JSON record carries its own newer one.
it.each(['unknown', 'aNewerRule'])('refuses to read fills under the %s time rule with its own engine, unsent', async (rule) => {
  const { exchange, command } = make('binance', {
    fillHistoryTime: rule as EngineCapabilities['fillHistoryTime'],
  });
  const refusal = { kind: 'unsupported', outcome: 'notSent', message: expect.stringMatching(/older than the server/) };
  await expect(exchange.fetchHistoricalFills({ from: 1, to: 2 })).rejects.toMatchObject(refusal);
  await expect(exchange.fetchHistoricalFills({})).rejects.toMatchObject(refusal);
  expect(command).not.toHaveBeenCalled();
  await exchange.fetchHistoricalOrders({ from: 1, to: 2 });
  expect(command).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ op: 'fetchOrderHistory' }));
});

it("reads a newer server's position history reader as unsupported", async () => {
  const { exchange, command } = make('bybit', { positionHistory: 'aNewerReader' as 'unsupported' });
  const { exchange: known } = make('bybit', { positionHistory: 'unsupported' });
  const read = (from: RustEngineExchange) =>
    from.fetchHistoricalPositions({ account: 'fixture' }).then(
      (records) => ({ records }),
      (error: Error) => ({ error: error.message }),
    );
  expect(await read(exchange)).toEqual(await read(known));
  expect(command).not.toHaveBeenCalled();
});

it('refuses account greeks from a source only a newer server knows, unsent', async () => {
  const { exchange, command } = make('bybit', {
    options: true,
    optionCapabilities: { ...BYBIT_OPTION_CAPABILITIES, accountGreeks: 'aNewerSource' as 'none' },
  });
  expect(exchange.capabilities.accountGreeks).toBe(false);
  expect(exchange.capabilities.optionChain).toBe(true);
  await expect(exchange.fetchAccountGreeks()).rejects.toThrow('this app is older than the server');
  expect(command).not.toHaveBeenCalled();
});

it.each([
  ['fillsAccount', false],
  ['fillsSymbol', true],
] as const)('selects the %s journal from the record', async (positionHistory, symbolScoped) => {
  const { exchange } = make('txflow', { positionHistory });
  const fold = vi
    .spyOn(
      exchange as unknown as { foldClosedPositionRecords: (...args: unknown[]) => Promise<unknown[]> },
      'foldClosedPositionRecords',
    )
    .mockResolvedValue([]);
  await exchange.fetchHistoricalPositions({ account: 'fixture' });
  expect(fold).toHaveBeenCalledExactlyOnceWith({ account: 'fixture' }, { symbolScoped });
});

it('rejects unsupported history filters from the record before dispatch', async () => {
  const { exchange, command } = make('binance', { rejectOrderHistoryFilters: true });
  await expect(exchange.fetchHistoricalOrders({ orderId: '42' })).rejects.toThrow(
    'does not support orderId or status filters',
  );
  expect(command).not.toHaveBeenCalled();
});

it('enforces finite command numbers and history bounds from the record', async () => {
  const { exchange, command } = make('woo', { finiteCommandNumbers: true, finiteHistoryBounds: true });
  await expect(exchange.fetchOHLCV({ symbol: 'BTCUSDT', interval: '1m', from: NaN })).rejects.toThrow(
    'command numbers must be finite',
  );
  await expect(exchange.fetchHistoricalFills({ from: Infinity })).rejects.toThrow('history bounds must be finite');
  expect(command).not.toHaveBeenCalled();
});

it.each([
  { name: 'coinbase', finiteCommandNumbers: true },
  { name: 'hyperliquid', finiteCommandNumbers: false },
] as const)('lets the record decide a non-finite CandleCache window: %j', async ({ name, finiteCommandNumbers }) => {
  const { exchange, command } = make(name, { finiteCommandNumbers });
  const read = new CandleCache().fetchWithExchange({
    exchange,
    symbol: 'BTCUSDT',
    useWorker: false,
    cacheKey: `${name}-BTCUSDT-1m`,
    interval: '1m',
    fromMs: NaN,
    toMs: 1_700_000_060_000,
    limit: 2,
    usePersistentBackend: false,
  });
  if (finiteCommandNumbers) await expect(read).rejects.toThrow('command numbers must be finite');
  else await expect(read).resolves.toEqual([]);
  expect(command).not.toHaveBeenCalled();
});

it('reads a zero candle bound as unset rather than an inverted window', async () => {
  const { exchange, command } = make('binance', {});
  await exchange.fetchOHLCV({ symbol: 'BTCUSDT', interval: '1m', from: 1_700_000_000_000, to: 0 });
  expect(command).toHaveBeenCalledOnce();
  expect(command.mock.calls[0]?.[0]).toMatchObject({ op: 'fetchCandles' });
});

it('uses execution-control and client-slippage policies independently of the venue name', async () => {
  const refused = make('bybit', { bybitExecutionControls: false });
  const controlledOrder = { ...order, bybitBbo: {} };
  await expect(refused.exchange.placeOrders([controlledOrder])).rejects.toThrow('does not support Bybit BBO');
  expect(refused.command).not.toHaveBeenCalled();
  const strict = make('binance', { bybitExecutionControls: true, rejectClientSlippage: true });
  await expect(strict.exchange.placeOrders([{ ...order, maxSlippagePct: 0.1 }])).rejects.toThrow(
    'HyroTrader does not support client-defined slippage',
  );
  expect(strict.command).not.toHaveBeenCalled();
});

it('selects STP support from the record and retains the engine-reported version guard', async () => {
  const { exchange, command } = make('binance', { stpControls: true });
  Object.assign(exchange, { constructionRecord: { asterdexApiVersion: 'v3' } });
  await exchange.changeStpMode('EXPIRE_TAKER');
  expect(command).toHaveBeenCalledExactlyOnceWith({ op: 'setStpMode', mode: 'EXPIRE_TAKER' });
});

it.each(['phemex', 'binance', 'binancepm'] as const)(
  '%s exposes the native per-symbol order-history requirement to collectors',
  (name) => {
    const { exchange } = make(name, { orderHistoryNeedsSymbol: true });
    expect(exchange.engineCapabilities?.orderHistoryNeedsSymbol).toBe(true);
    expect(exchange.capabilities).toMatchObject({ orderHistoryNeedsSymbol: true });
  },
);

it.each([true, false])('preserves the complete authoritative capability record with flags=%s', (enabled) => {
  const { exchange } = make('phemex', {
    orderHistoryNeedsSymbol: enabled,
    freshPositions: enabled,
    nukeAccountCancel: enabled,
    symbolCancelMissesUnseen: enabled,
    orderReadCovers: enabled,
    enforcesReduceOnly: enabled,
    refusesRestingEntryLegs: enabled,
    attachedStopStartsWhenWhole: enabled,
    linkedSellExits: enabled,
    linksRestingExits: enabled,
    closingOrdersOnlyClose: enabled,
    closingStopsOnlyClose: enabled,
    closingSizedStopsOnlyClose: enabled,
    finiteHistoryBounds: enabled,
  });
  for (const [key, value] of Object.entries(exchange.engineCapabilities!)) {
    expect(exchange.capabilities, key).toHaveProperty(key, value);
  }
});

it('keeps native policy unknown before a record arrives and retains the base method capabilities', () => {
  const exchange = new RustEngineExchange('phemex', { key: 'fixture', secret: 'fixture' }, new FrameStore());
  running.push(exchange);
  expect(exchange.engineCapabilities).toBeUndefined();
  expect(exchange.capabilities).not.toHaveProperty('orderHistoryNeedsSymbol');
  expect(exchange.capabilities).toHaveProperty('startup', true);
  expect(exchange.capabilities).toMatchObject({ optionChain: false, optionChains: false, accountGreeks: false });
});

it('reads venue reduce-only enforcement as false until a record says otherwise (TEAL-486)', () => {
  const unloaded = new RustEngineExchange('bybit', { key: 'fixture', secret: 'fixture' }, new FrameStore());
  running.push(unloaded);
  expect(enforcesReduceOnly(unloaded.capabilities)).toBe(false);
  expect(enforcesReduceOnly(undefined)).toBe(false);
  expect(unloaded.capabilities.reduceOnlyMarket).toBeUndefined();
  expect(make('bybit', { reduceOnlyMarket: true }).exchange.capabilities.reduceOnlyMarket).toBe(true);
  // An older engine's record has no such flag.
  expect(enforcesReduceOnly({ orderReadCovers: true })).toBe(false);
  expect(enforcesReduceOnly(make('bybit', { enforcesReduceOnly: false }).exchange.capabilities)).toBe(false);
  expect(enforcesReduceOnly(make('bybit', { enforcesReduceOnly: true }).exchange.capabilities)).toBe(true);
});

it('reads closing orders as able to open until a record says otherwise (TEAL-1409)', () => {
  expect(closingOrdersOnlyClose(undefined)).toBe(false);
  expect(closingOrdersOnlyClose({ orderReadCovers: true })).toBe(false);
  for (const [enforces, closes] of [
    [false, false],
    [false, true],
    [true, false],
  ] as const) {
    const { capabilities } = make('phemex', {
      enforcesReduceOnly: enforces,
      closingOrdersOnlyClose: closes,
      // Phemex's own record declares it.
      closingStopsOnlyClose: false,
    }).exchange;
    expect(closingOrdersOnlyClose(capabilities)).toBe(enforces || closes);
    // The narrower answer never stands in for the whole one.
    expect(enforcesReduceOnly(capabilities)).toBe(enforces);
    expect(closingStopsOnlyClose(capabilities)).toBe(enforces || closes);
    expect(closingSizedStopsOnlyClose(capabilities)).toBe(enforces || closes);
  }
  expect(closingStopsOnlyClose(undefined)).toBe(false);
  const { capabilities: stops } = make('phemex', { closingStopsOnlyClose: true }).exchange;
  expect(closingStopsOnlyClose(stops)).toBe(true);
  expect(closingOrdersOnlyClose(stops)).toBe(false);
  expect(closingSizedStopsOnlyClose(stops)).toBe(true);
  expect(closingSizedStopsOnlyClose(undefined)).toBe(false);
  const { capabilities: sized } = make('bitunix', { closingSizedStopsOnlyClose: true }).exchange;
  expect(closingSizedStopsOnlyClose(sized)).toBe(true);
  expect(closingStopsOnlyClose(sized)).toBe(false);
});

it('reads linked exits as false until a record says otherwise (TEAL-1285)', () => {
  for (const read of [linkedSellExits, linksRestingExits]) {
    expect(read(undefined)).toBe(false);
    expect(read({ orderReadCovers: true })).toBe(false);
  }
  for (const links of [false, true]) {
    const { capabilities } = make('phemex', { linkedSellExits: links, linksRestingExits: links }).exchange;
    expect([linkedSellExits(capabilities), linksRestingExits(capabilities)]).toEqual([links, links]);
  }
});

it('reads a refusal of legs on a resting entry as false until a record says otherwise (TEAL-1181)', () => {
  expect(refusesRestingEntryLegs(undefined)).toBe(false);
  expect(refusesRestingEntryLegs({ orderReadCovers: true })).toBe(false);
  for (const refuses of [false, true])
    expect(refusesRestingEntryLegs(make('paradex', { refusesRestingEntryLegs: refuses }).exchange.capabilities)).toBe(
      refuses,
    );
});

it('reads a stop that starts late as false until a record says otherwise (TEAL-1267)', () => {
  expect(attachedStopStartsWhenWhole(undefined)).toBe(false);
  expect(attachedStopStartsWhenWhole({ orderReadCovers: true })).toBe(false);
  for (const late of [false, true]) {
    const { exchange } = make('hyperliquid', { attachedStopStartsWhenWhole: late });
    expect(attachedStopStartsWhenWhole(exchange.capabilities)).toBe(late);
  }
});

it('asks for no stop only when the trader cancels anyway (TEAL-1267)', async () => {
  const { exchange, command } = make('hyperliquid', {});
  const resting = { id: '9', symbol: 'BTC-PERP', type: OrderType.Limit } as Parameters<
    typeof exchange.cancelOrders
  >[0][number];
  await exchange.cancelOrders([resting]);
  expect(command.mock.calls[0]?.[0]).not.toHaveProperty('withoutStop');
  await exchange.cancelOrders([resting], null, { withoutStop: true });
  expect(command.mock.calls[1]?.[0]).toMatchObject({ op: 'cancelOrders', ids: ['9'], withoutStop: true });
});

it('asks the engine which filled parts are due and sends one cover, reporting neither failure itself (TEAL-1292)', async () => {
  const { exchange, command } = make('hyperliquid', {});
  const errors = vi.fn();
  exchange.on('error', errors);
  const answer = { due: [{ id: '9', again: false }], next: null };
  command.mockResolvedValueOnce(answer);
  await expect(exchange.filledPartsDue()).resolves.toEqual(answer);
  expect(command.mock.calls[0]?.[0]).toEqual({ op: 'filledPartsDue' });
  await exchange.coverFilledPart('9');
  expect(command.mock.calls[1]?.[0]).toEqual({ op: 'coverFilledPart', id: '9' });
  command.mockRejectedValueOnce(new Error('unknown'));
  await expect(exchange.coverFilledPart('9')).rejects.toThrow('unknown');
  expect(errors).not.toHaveBeenCalled();
});
