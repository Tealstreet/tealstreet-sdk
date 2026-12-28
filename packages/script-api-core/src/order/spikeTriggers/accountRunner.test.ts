import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { SpikeEngine } from './engine';
import type { SpikePriceReceipt } from './host';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { hasSpikeRulesFor, runSpikeAccount, SPIKE_RESTART_MS } from './accountRunner';
import { armSpikeRule } from './rules';
import { spikeRule } from './testRule';
import { createWasmSpikeEngine } from './wasmEngine';

const flush = () => vi.advanceTimersByTimeAsync(0);

const setup = (
  load?: () => Promise<never>,
  venue = 'bybit',
  engineCapabilities: { fillHistory: boolean } | undefined = { fillHistory: true },
) => {
  const calls: { op: string; last?: number | null; symbol?: string; rules?: unknown[] }[] = [];
  const state = { broken: false };
  const free = vi.fn();
  const engine = (): SpikeEngine =>
    createWasmSpikeEngine({
      call: (text: string) => {
        if (state.broken) throw new Error('unreachable');
        calls.push(JSON.parse(text).call);
        return JSON.stringify({ steps: [], nextWake: null, watchedSymbols: ['BTCUSDT'], unfinished: [] });
      },
      free,
    });
  let onFrame!: () => void;
  let onReceipts!: (rows: readonly SpikePriceReceipt[]) => void;
  const unsubscribe = vi.fn();
  const store = {
    socketHealth: { publicCloseCountTotal: 0 },
    loaded: { orders: true, positions: true },
    orders: [],
    subscribe: (listener: () => void) => ((onFrame = listener), unsubscribe),
    subscribeTickerReceipts: (listener: typeof onReceipts) => ((onReceipts = listener), unsubscribe),
  };
  const exchange = {
    name: venue,
    engineCapabilities,
    capabilities: { fillHistory: true },
    store,
    setTickerReceipts: vi.fn(),
  };
  const reportFailure = vi.fn();
  const unlisten = vi.fn();
  const streamTrades = vi.fn(() => unlisten);
  const election = { read: () => 'holder', leadsBrowser: () => true, noteFrame: vi.fn(), release: vi.fn() };
  const deps = {
    accountKey: 'asl:key',
    createExecutor: () => ({ send: vi.fn(), cancel: vi.fn(), dispose: vi.fn() }),
    election,
    readSettings: () => ({ rules: [armSpikeRule(spikeRule(), 1_000)], current: true, revision: 1 }),
    positionsCurrent: () => true,
    requestSettingsRead: vi.fn(),
    readView: () => ({}),
    claim: vi.fn(),
    readFirings: vi.fn(async () => ({})),
    onFirings: vi.fn(),
    onEvent: vi.fn(),
    saveUnfinished: vi.fn(),
    reportLeftBehind: () => true,
  };
  const start = vi.fn(load ?? (async () => ({ engine: engine(), deps: deps as never })));
  const stop = runSpikeAccount({
    exchange: exchange as unknown as Exchange,
    start: start as never,
    subscribeSettings: () => unsubscribe,
    streamTrades,
    reportFailure,
  });
  const trade = (last: number) => onReceipts([{ symbol: 'BTCUSDT', last, lastIsTrade: true, lastReported: true }]);
  return {
    calls,
    state,
    free,
    election,
    store,
    exchange,
    unlisten,
    streamTrades,
    reportFailure,
    start,
    stop,
    trade,
    frame: () => onFrame(),
  };
};

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

it('finds an account by its key or its label, and passes over what names neither', () => {
  const rule = spikeRule();
  expect(hasSpikeRulesFor([rule], 'Other', 'asl:key')).toBe(true);
  expect(hasSpikeRulesFor([rule], 'Main', 'asl:rotated')).toBe(true);
  expect(hasSpikeRulesFor([rule, null, 'x', {}], 'Other', 'asl:other')).toBe(false);
});

it('asks for the prices its engine watches, and streams trades only where the last price needs them', async () => {
  const run = setup(undefined, 'hyperliquid');
  await flush();
  run.trade(100);
  await flush();
  expect(run.exchange.setTickerReceipts).toHaveBeenCalledWith(['BTCUSDT']);
  expect(run.streamTrades).toHaveBeenCalledExactlyOnceWith('BTCUSDT');
  run.stop();
  expect(run.unlisten).toHaveBeenCalledTimes(1);

  const other = setup();
  await flush();
  expect(other.streamTrades).not.toHaveBeenCalled();
});

it.each([
  [true, 1],
  [false, 0],
])('hands the engine a rule with several actions only where fills can be proven: %o', async (fillHistory, count) => {
  const { calls } = setup(undefined, 'bybit', { fillHistory });
  await flush();
  expect(calls.find(({ op }) => op === 'configure')?.rules).toHaveLength(count);
});

it('holds such a rule back until the exchange has reported its record, whatever its methods suggest', async () => {
  const { calls, exchange, frame } = setup();
  Object.assign(exchange, { engineCapabilities: undefined });
  await flush();
  const handed = () => calls.filter(({ op }) => op === 'configure').at(-1)?.rules;
  expect(handed()).toEqual([]);
  Object.assign(exchange, { engineCapabilities: { fillHistory: true } });
  frame();
  await flush();
  expect(handed()).toHaveLength(1);
});

describe('what the store feeds it', () => {
  it('waits for the frame to be applied, then passes its prices before the account', async () => {
    const { calls, trade, frame } = setup();
    await flush();
    calls.length = 0;
    frame();
    trade(100);
    trade(101);
    expect(calls).toEqual([]);
    await flush();
    expect(calls.filter(({ op }) => op === 'observe' || op === 'onAccount')).toEqual([
      { op: 'observe', symbol: 'BTCUSDT', last: 100 },
      { op: 'observe', symbol: 'BTCUSDT', last: 101 },
      { op: 'onAccount' },
    ]);
  });

  it('drops the windows when the price stream closed, before the first price after it', async () => {
    const { calls, store, trade } = setup();
    await flush();
    calls.length = 0;
    store.socketHealth = { publicCloseCountTotal: 1 };
    trade(100);
    await flush();
    expect(calls.map(({ op }) => op).filter((op) => op === 'resetSymbol' || op === 'observe')).toEqual([
      'resetSymbol',
      'observe',
    ]);
  });
});

it('reports an engine that cannot load once, and keeps trying', async () => {
  const { start, reportFailure } = setup(async () => {
    throw new Error('offline');
  });
  await flush();
  await vi.advanceTimersByTimeAsync(SPIKE_RESTART_MS * 3);
  expect(start).toHaveBeenCalledTimes(3);
  expect(reportFailure).toHaveBeenCalledTimes(1);
});

it('replaces an engine that broke', async () => {
  const { state, trade, start, free, reportFailure } = setup();
  await flush();
  state.broken = true;
  trade(100);
  await flush();
  expect(free).toHaveBeenCalledTimes(1);
  expect(reportFailure).toHaveBeenCalledTimes(1);
  state.broken = false;
  await vi.advanceTimersByTimeAsync(SPIKE_RESTART_MS);
  expect(start).toHaveBeenCalledTimes(2);
});

it('stops for good, also while its engine is still loading', async () => {
  const running = setup();
  await flush();
  running.stop();
  running.calls.length = 0;
  running.trade(100);
  await vi.advanceTimersByTimeAsync(10_000);
  expect(running.calls).toEqual([]);
  expect(running.free).toHaveBeenCalledTimes(1);
  expect(running.exchange.setTickerReceipts).toHaveBeenLastCalledWith([]);

  const loading = setup();
  loading.stop();
  await flush();
  expect(loading.calls).toEqual([]);
  expect(loading.free).toHaveBeenCalledTimes(1);
  expect(loading.election.release).toHaveBeenCalledTimes(1);
});
