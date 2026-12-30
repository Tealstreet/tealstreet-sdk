import type { SpikeAccountView, SpikeEngine, SpikeSendStep, SpikeStep } from './engine';
import type { SpikeAnswer, SpikeSendEnd } from './execute';
import type { SpikeHostDeps, SpikeSettings } from './host';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createSpikeHost, SPIKE_LEFT_BEHIND_WAIT_MS, SPIKE_TICK_MAX_MS } from './host';
import { SPIKE_EVENT_WEIGHT, spikeMessageText } from './messages';
import { armSpikeRule, disarmSpikeRule } from './rules';
import { spikeRule } from './testRule';

const view = {
  venue: 'bybit',
  markets: [],
  positions: [],
  locked: [],
  hedged: false,
  autoStopLabels: [],
} as SpikeAccountView;
const armed = armSpikeRule(spikeRule(), 1_000);
const record: SpikeStep = {
  step: 'record',
  id: 'f1',
  ruleId: 'r1',
  armedAt: 1_000,
  ruleUpdatedAt: 1_001,
  host: 'web-1',
  criticalRevision: 7,
};
const send: SpikeStep = {
  step: 'send',
  id: 1,
  ruleId: 'r1',
  firingId: 'f1',
  account: 'Main',
  action: { kind: 'open', symbol: 'BTCUSDT', side: 'buy', size: 1, execution: { style: 'market' } },
};

const flush = async () => {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
};

const setup = async (over: Partial<SpikeHostDeps> = {}) => {
  const engine = {
    configure: vi.fn(() => []),
    setSettingsCurrent: vi.fn(() => []),
    setStanding: vi.fn(() => []),
    observe: vi.fn(() => []),
    resetSymbol: vi.fn(() => []),
    recordResult: vi.fn(() => []),
    resolve: vi.fn(() => []),
    onAccount: vi.fn(() => []),
    tick: vi.fn(() => []),
    nextWake: vi.fn(() => undefined),
    watchedSymbols: vi.fn(() => ['BTCUSDT']),
    unfinished: vi.fn((): readonly unknown[] => []),
    free: vi.fn(),
  } as { [K in keyof SpikeEngine]: ReturnType<typeof vi.fn> };
  const settings: SpikeSettings = { rules: [armed], current: true, revision: 7 };
  const election = { standing: 'holder' as const, takeover: false };
  const executor = {
    send: vi.fn(async (): Promise<SpikeSendEnd> => undefined),
    cancel: vi.fn(async () => undefined),
    dispose: vi.fn(),
  };
  let answer!: SpikeAnswer;
  const state = { settings, election, wallOffset: 1_000_000, leads: true };
  const deps: SpikeHostDeps = {
    engine: engine as unknown as SpikeEngine,
    accountKey: 'asl:key',
    provesFills: () => true,
    createExecutor: (say) => {
      answer = say;
      return executor;
    },
    election: { read: () => state.election, noteFrame: vi.fn(), release: vi.fn(), leadsBrowser: () => state.leads },
    readSettings: () => state.settings,
    positionsCurrent: () => true,
    requestSettingsRead: vi.fn(),
    readView: vi.fn(() => view),
    claim: vi.fn(async () => 'landed' as const),
    readFirings: vi.fn(async () => ({})),
    onFirings: vi.fn(),
    onEvent: vi.fn(),
    noteOutcome: vi.fn(),
    saveUnfinished: vi.fn(),
    reportLeftBehind: vi.fn(() => true),
    watch: vi.fn(),
    now: () => performance.now(),
    wallNow: () => performance.now() + state.wallOffset,
    onFailed: vi.fn(),
    ...over,
  };
  const host = createSpikeHost(deps);
  await flush();
  return { host, engine, executor, deps, state, answer: ((...args) => answer(...args)) as SpikeAnswer };
};

const price = (last: number, over = {}) => ({
  symbol: 'BTCUSDT',
  last,
  lastIsTrade: true,
  lastReported: true,
  ...over,
});

beforeEach(() => void vi.useFakeTimers());
afterEach(() => void vi.useRealTimers());

it('gives the engine nothing until the firings are read, so a spent rule never looks fresh', async () => {
  let resolve!: (value: { r1: [] }) => void;
  const { host, engine } = await setup({
    readFirings: () => new Promise((done) => (resolve = done as typeof resolve)),
  });
  host.onPrices([price(100)]);
  expect(engine.configure).not.toHaveBeenCalled();
  expect(engine.observe).not.toHaveBeenCalled();
  resolve({ r1: [] });
  await flush();
  expect(engine.configure).toHaveBeenCalledWith([armed], { r1: [] }, view, expect.any(Number));
});

describe('prices', () => {
  it('passes a traded price, and only liveness for any other', async () => {
    const { host, engine } = await setup();
    host.onPrices([price(100)]);
    host.onPrices([price(101, { lastReported: false })]);
    expect(engine.observe.mock.calls.map((call) => call[1])).toEqual([100, 101]);
    host.onPrices([price(102, { lastIsTrade: false })]);
    expect(engine.observe.mock.lastCall?.[1]).toBeNull();
    // the last fell back to a mark: the move between the two was never traded
    expect(engine.resetSymbol).toHaveBeenCalledWith('BTCUSDT', expect.any(Number));
  });

  it('starts over after an interruption and waits for a last the venue sent since', async () => {
    const { host, engine } = await setup();
    host.onPrices([price(100)]);
    host.onPricesInterrupted();
    expect(engine.resetSymbol).toHaveBeenCalledTimes(1);
    host.onPrices([price(100, { lastReported: false })]);
    expect(engine.observe.mock.lastCall?.[1]).toBeNull();
    host.onPrices([price(500)]);
    expect(engine.observe.mock.lastCall?.[1]).toBe(500);
  });

  it('starts over after a sleep its own clock did not see', async () => {
    const { host, engine, state } = await setup();
    host.onPrices([price(100)]);
    state.wallOffset += 60_000;
    host.onPrices([price(500, { lastReported: false })]);
    expect(engine.resetSymbol).toHaveBeenCalledTimes(1);
    expect(engine.observe.mock.lastCall?.[1]).toBeNull();
  });

  it('asks for the watched symbols once', async () => {
    const { host, deps } = await setup();
    host.onPrices([price(100)]);
    expect(deps.watch).toHaveBeenCalledTimes(1);
    expect(deps.watch).toHaveBeenCalledWith(['BTCUSDT']);
  });
});

describe('a firing', () => {
  it('sends nothing until its claim is answered, then hands the answer to the engine', async () => {
    let land!: (value: 'landed') => void;
    const { host, engine, executor } = await setup({ claim: () => new Promise((done) => (land = done)) });
    engine.observe.mockReturnValueOnce([record]);
    engine.recordResult.mockReturnValueOnce([send]);
    host.onPrices([price(100)]);
    await flush();
    expect(executor.send).not.toHaveBeenCalled();
    land('landed');
    await flush();
    expect(engine.recordResult).toHaveBeenCalledWith('f1', 'landed', view, expect.any(Number));
    expect(executor.send).toHaveBeenCalledWith(send);
  });

  it('answers nothing for a claim that may have landed', async () => {
    const { host, engine, executor } = await setup({ claim: async () => undefined });
    engine.observe.mockReturnValueOnce([record]);
    host.onPrices([price(100)]);
    await flush();
    expect(engine.recordResult).not.toHaveBeenCalled();
    expect(executor.send).not.toHaveBeenCalled();
  });

  it('is noted as unsent before its claim goes out, and as sent before its first order does', async () => {
    const order: string[] = [];
    const { host, engine, executor } = await setup({
      claim: async () => {
        order.push('claim');
        return 'landed';
      },
      noteOutcome: ({ id, ruleId }, change) => void order.push(`${ruleId} ${id} ${JSON.stringify(change)}`),
    });
    executor.send.mockImplementation(async () => void order.push('send'));
    engine.observe.mockReturnValueOnce([record]);
    engine.recordResult.mockReturnValueOnce([send]);
    host.onPrices([price(100)]);
    await flush();
    expect(order).toEqual(['r1 f1 {}', 'claim', 'r1 f1 {"sent":true}', 'send']);
  });

  it('says which steps went and which did not when a fill proof comes too late, and sends no later step', async () => {
    const say = (text: string) => ({ key: `trade.${text}`, params: {}, text });
    const { host, engine, executor, deps, answer } = await setup();
    const params = { symbol: 'BTCUSDT', sent: say('nothing'), unconfirmed: say('buy 1'), unsent: say('sell 2') };
    engine.unfinished.mockReturnValue([
      { firingId: 'f1', claimed: true, message: { key: 'closed', params, text: 'closed' }, resting: [] },
    ]);
    engine.observe.mockReturnValueOnce([send]);
    host.onPrices([price(100)]);
    // the engine gave up waiting for the order's answer
    engine.unfinished.mockReturnValue([]);
    engine.tick.mockReturnValueOnce([
      {
        step: 'event',
        kind: 'stopped',
        feed: true,
        ruleId: 'r1',
        firingId: 'f1',
        message: { key: 'k', params: { sent: 0, total: 2, reason: { parenthesized: say('late') } }, text: 'counts' },
      },
    ]);
    vi.advanceTimersByTime(SPIKE_TICK_MAX_MS);
    const message = {
      key: 'trade.spike-trigger-stopped-steps',
      params: {
        reason: { parenthesized: say('late') },
        sent: params.sent,
        unconfirmed: params.unconfirmed,
        unsent: params.unsent,
      },
      text: 'Spike rule stopped (late). Sent: nothing. Not confirmed: buy 1. Not sent: sell 2',
    };
    expect(deps.onEvent).toHaveBeenLastCalledWith(expect.objectContaining({ kind: 'stopped', message }));
    expect(deps.noteOutcome).toHaveBeenLastCalledWith({ id: 'f1', ruleId: 'r1' }, { stopped: message });
    answer(1, { kind: 'placed', orderIds: ['o1'], sent: 1, filled: 1 });
    await flush();
    expect(executor.send).toHaveBeenCalledTimes(1);
  });

  it('keeps the engine’s own stop when no step was left', async () => {
    const { host, engine, deps } = await setup();
    const stopped = {
      step: 'event',
      kind: 'stopped',
      feed: true,
      ruleId: 'r1',
      firingId: 'f1',
      message: { key: 'k', params: {}, text: 't' },
    };
    engine.unfinished.mockReturnValue([{ firingId: 'f1', claimed: true, message: null, resting: [] }]);
    host.onPrices([price(100)]);
    engine.observe.mockReturnValueOnce([stopped]);
    host.onPrices([price(100)]);
    expect(deps.onEvent).toHaveBeenLastCalledWith(stopped);
    expect(deps.noteOutcome).not.toHaveBeenCalled();
  });

  describe('whose close left stops', () => {
    const closing = {
      ...send,
      action: { ...send.action, kind: 'close', positionSide: 'long', side: 'sell' },
    } as SpikeSendStep;
    const wait = { firingId: 'f1', orderIds: ['sl-1'], message: { key: 'trade.kept', params: {}, text: 'kept' } };
    const held = { firingId: 'f1', claimed: true, message: null, resting: [], stops: wait };
    const start = async () => {
      const h = await setup();
      let end!: (value: SpikeSendEnd) => void;
      h.executor.send.mockReturnValueOnce(new Promise((done) => (end = done)));
      h.engine.observe.mockReturnValueOnce([closing]);
      h.host.onPrices([price(100)]);
      h.answer(1, { kind: 'placed', orderIds: ['o1'], sent: 1, filled: 1 }, wait);
      await flush();
      return { ...h, end: async (value: SpikeSendEnd) => (end(value), flush()) };
    };
    const { firingId: _, ...stops } = wait;

    it.each([
      [
        { cause: 'refused', reason: 'Order is locked', mayOpen: false },
        'Spike rule: BTCUSDT long: the position is closed, but its stops couldn’t be cancelled (Order is locked). Cancel them yourself.',
      ],
      [
        { cause: 'unconfirmed', mayOpen: true },
        'Spike rule: BTCUSDT long: the position is closed, but we couldn’t confirm that its stops were cancelled. Check your open orders. At least one of them is not reduce-only, so it can open a new position if it triggers.',
      ],
      [
        { cause: 'unproven', mayOpen: false },
        'Spike rule: BTCUSDT long: we couldn’t confirm that the position closed, so its stops were kept. Check your position and open orders.',
      ],
      [
        { cause: 'open', mayOpen: false },
        'Spike rule: BTCUSDT long: the position is still open, so its stops were kept. Check your position and open orders.',
      ],
      [
        { cause: 'sideUnknown', mayOpen: true },
        'Spike rule: BTCUSDT long: the position is closed. Some stop orders were kept, because we couldn’t tell which position they belong to. Check your open orders. At least one of them is not reduce-only, so it can open a new position if it triggers.',
      ],
    ] as const)('names the market, the side and why: %o', async (left, text) => {
      const { deps, end } = await start();
      expect(deps.onEvent).not.toHaveBeenCalled();
      await end(left);
      expect(deps.onEvent).toHaveBeenCalledExactlyOnceWith({
        step: 'event',
        kind: 'stopsLeft',
        feed: true,
        ruleId: 'r1',
        firingId: 'f1',
        message: expect.objectContaining({ text }),
      });
      const { message } = vi.mocked(deps.onEvent).mock.calls[0][0];
      expect(deps.noteOutcome).toHaveBeenLastCalledWith({ id: 'f1', ruleId: 'r1' }, { stopped: message });
      expect(SPIKE_EVENT_WEIGHT.stopsLeft).toEqual({ severity: 'warning', persistent: true });
    });

    it.each([true, false])('keeps the steps the firing stopped at on its line: stops told first %o', async (first) => {
      const { host, engine, deps, end } = await start();
      const steps = { key: 'trade.steps', params: {}, text: 'Sent: a. Not sent: b' };
      const partly = { step: 'event', kind: 'partlySent', feed: true, ruleId: 'r1', firingId: 'f1', message: steps };
      const stop = () => {
        engine.observe.mockReturnValueOnce([partly]);
        host.onPrices([price(100)]);
      };
      if (!first) stop();
      await end({ cause: 'open', mayOpen: false });
      if (first) stop();
      const { stopped } = vi.mocked(deps.noteOutcome).mock.lastCall![1];
      const kept = 'the position is still open, so its stops were kept. Check your position and open orders.';
      expect(stopped!.text).toBe(`Sent: a. Not sent: b Spike rule: BTCUSDT long: ${kept}`);
      const translated = (key: string) => `<${key}>`;
      expect(spikeMessageText(stopped!, translated)).toBe('<trade.steps> <trade.spike-trigger-stops-kept-open>');
    });

    it('saves them with the answer, and lets go once they are dealt with', async () => {
      const { deps, end } = await start();
      expect(deps.saveUnfinished).toHaveBeenLastCalledWith([{ ...held, stops }]);
      await end(undefined);
      expect(deps.saveUnfinished).toHaveBeenLastCalledWith([]);
      expect(deps.onEvent).not.toHaveBeenCalled();
    });

    it.each(['the account was reloaded', 'the host stopped'])('leaves them to the next host when %s', async (how) => {
      const { host, deps, end } = await start();
      if (how === 'the host stopped') host.dispose();
      await end('interrupted');
      expect(deps.saveUnfinished).toHaveBeenLastCalledWith([{ ...held, stops }]);
      expect(deps.onEvent).not.toHaveBeenCalled();
    });
  });

  it('reports what the engine says and returns each order outcome to it', async () => {
    const { host, engine, deps, answer } = await setup();
    const event = {
      step: 'event',
      kind: 'fired',
      feed: true,
      message: { key: 'k', params: {}, text: 'Fired' },
    } as const;
    engine.observe.mockReturnValueOnce([event]);
    host.onPrices([price(100)]);
    expect(deps.onEvent).toHaveBeenCalledWith(event);
    answer(1, { kind: 'refused', reason: 'no' });
    await flush();
    expect(engine.resolve).toHaveBeenCalledWith(1, { kind: 'refused', reason: 'no' }, view, expect.any(Number));
  });
});

describe('a stored rule with several actions where fills cannot be proven', () => {
  const single = armSpikeRule(spikeRule({ id: 'one', actions: spikeRule().actions.slice(0, 1) }), 1_000);

  it('never reaches the engine, and its trader is told once per edit what to do', async () => {
    const { host, engine, executor, deps, state } = await setup({ provesFills: () => false });
    state.settings = { ...state.settings, rules: [armed, single, { ...armed, id: 'x', accountKey: 'asl:other' }] };
    host.onSettingsChanged();
    host.onPrices([price(100), price(500)]);
    await host.refreshFirings();
    for (const [rules] of engine.configure.mock.calls) expect(rules).not.toContain(armed);
    expect(engine.configure.mock.lastCall?.[0]).toEqual([single]);
    expect(deps.onEvent).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({
        kind: 'ruleRefused',
        feed: true,
        ruleId: 'r1',
        message: expect.objectContaining({
          text: expect.stringMatching(/BTCUSDT is not running\..*only one action\. Keep one, or make a separate rule/),
        }),
      }),
    );
    expect([executor.send, deps.claim].map((sent) => vi.mocked(sent).mock.calls)).toEqual([[], []]);

    state.settings = { ...state.settings, rules: [armSpikeRule(armed, 9_000)] };
    host.onSettingsChanged();
    expect(deps.onEvent).toHaveBeenCalledTimes(2);
  });

  it('is not reported while turned off or already fired', async () => {
    const quiet = async (rule: typeof armed, firings = {}) => {
      const { deps, engine } = await setup({
        provesFills: () => false,
        readSettings: () => ({ rules: [rule], current: true, revision: 7 }),
        readFirings: async () => firings,
      });
      expect(engine.configure.mock.lastCall?.[0]).toEqual([]);
      expect(deps.onEvent).not.toHaveBeenCalled();
    };
    await quiet(disarmSpikeRule(armed, 3_000));
    await quiet(armed, { r1: [{ id: 'f1', armedAt: armed.armedAt, firedAt: 5, host: 'web-1' }] });
  });

  it.each([
    [true, 1, 0],
    [false, 0, 1],
  ])('waits in silence while the exchange loads, then is decided: %o', async (answer, handedOver, told) => {
    let proves: boolean | undefined;
    const { host, engine, deps, state } = await setup({ provesFills: () => proves });
    state.settings = { ...state.settings, rules: [armed, single] };
    host.onPrices([price(100), price(500)]);
    // a rule with one action needs no proof, so it runs meanwhile
    expect(engine.configure.mock.lastCall?.[0]).toEqual([single]);
    expect(deps.onEvent).not.toHaveBeenCalled();
    proves = answer;
    vi.advanceTimersByTime(SPIKE_TICK_MAX_MS);
    expect(engine.configure.mock.lastCall?.[0]).toHaveLength(1 + handedOver);
    expect(deps.onEvent).toHaveBeenCalledTimes(told);
  });
});

it('keeps a running firing’s prices arriving after its rule is spent, without feeding them to the engine', async () => {
  const { host, engine, deps } = await setup();
  engine.unfinished.mockReturnValue([{ firingId: 'f1', claimed: false, message: null, resting: [] }]);
  engine.observe.mockReturnValueOnce([record]);
  host.onPrices([price(100)]);
  engine.watchedSymbols.mockReturnValue([]);
  host.onSettingsChanged();
  expect(deps.watch).toHaveBeenLastCalledWith(['BTCUSDT']);
  engine.observe.mockClear();
  host.onPrices([price(101)]);
  expect(engine.observe).not.toHaveBeenCalled();
  engine.unfinished.mockReturnValue([]);
  host.onSettingsChanged();
  expect(deps.watch).toHaveBeenLastCalledWith([]);
});

describe('settings', () => {
  it('holds a rule armed here until the server has it, but stops one disarmed here at once', async () => {
    const { host, engine, state, deps } = await setup();
    const added = armSpikeRule(spikeRule({ id: 'r2' }), 2_000);
    state.settings = { rules: [armed, added], current: false, revision: 7 };
    host.onSettingsChanged();
    expect(engine.configure).toHaveBeenCalledTimes(1);
    expect(engine.setSettingsCurrent.mock.lastCall?.slice(0, 2)).toEqual([false, 7]);
    expect(deps.requestSettingsRead).toHaveBeenCalled();

    state.settings = { rules: [disarmSpikeRule(armed, 3_000), added], current: false, revision: 7 };
    host.onSettingsChanged();
    expect(engine.configure.mock.lastCall?.[0]).toEqual([]);

    state.settings = { ...state.settings, current: true, revision: 8 };
    host.onSettingsChanged();
    expect(engine.configure.mock.lastCall?.[0]).toEqual(state.settings.rules);
  });

  it('holds the engine while the position list is out of date, and says so rather than blame the settings', async () => {
    let listed = false;
    const { engine, host, deps } = await setup({ positionsCurrent: () => listed });
    expect(engine.setSettingsCurrent.mock.lastCall?.[0]).toBe(false);
    expect(deps.requestSettingsRead).not.toHaveBeenCalled();
    const reason = { key: 'trade.spike-trigger-not-fired-stale-settings', params: {}, text: 'settings' };
    const missed = {
      step: 'event',
      kind: 'notFired',
      feed: true,
      message: { key: 'k', params: { symbol: 'B', reason }, text: 't' },
    };
    engine.tick.mockReturnValueOnce([missed]);
    host.onSettingsChanged();
    expect(deps.onEvent).toHaveBeenLastCalledWith(
      expect.objectContaining({
        message: expect.objectContaining({
          params: { symbol: 'B', reason: expect.objectContaining({ key: 'trade.spike-trigger-stop-position-late' }) },
        }),
      }),
    );
    listed = true;
    engine.tick.mockReturnValueOnce([missed]);
    host.onSettingsChanged();
    expect(engine.setSettingsCurrent.mock.lastCall?.[0]).toBe(true);
    expect(deps.onEvent).toHaveBeenLastCalledWith(missed);
  });

  it('is never current without a revision to claim against', async () => {
    const { engine } = await setup({ readSettings: () => ({ rules: [armed], current: true, revision: null }) });
    expect(engine.setSettingsCurrent.mock.lastCall?.[0]).toBe(false);
  });
});

it('tells the engine its standing on a change, and ticks on a quiet account', async () => {
  const { engine, state } = await setup();
  expect(engine.setStanding).toHaveBeenCalledTimes(1);
  state.election = { standing: 'standby' as never, takeover: false };
  vi.advanceTimersByTime(SPIKE_TICK_MAX_MS);
  expect(engine.setStanding).toHaveBeenLastCalledWith('standby', false, expect.any(Number));
});

it('may finish a running firing’s next step in the call that learns the lease is lost, and sends nothing twice', async () => {
  const { host, engine, executor, state, deps } = await setup();
  engine.observe.mockReturnValueOnce([record]);
  host.onPrices([price(100)]);
  await flush();
  engine.setStanding.mockClear();
  state.election = { standing: 'standby' as never, takeover: false };
  engine.setSettingsCurrent.mockReturnValueOnce([send]);
  host.onSettingsChanged();
  expect(executor.send).toHaveBeenCalledExactlyOnceWith(send);
  expect(engine.setStanding).toHaveBeenCalledExactlyOnceWith('standby', false, expect.any(Number));
  expect(executor.send.mock.invocationCallOrder[0]).toBeLessThan(engine.setStanding.mock.invocationCallOrder[0]);
  vi.advanceTimersByTime(5 * SPIKE_TICK_MAX_MS);
  host.onPrices([price(500)]);
  await flush();
  expect(executor.send).toHaveBeenCalledTimes(1);
  expect(deps.claim).toHaveBeenCalledTimes(1);
});

it('cancels what it left working when it goes, then never acts again', async () => {
  const { host, engine, executor, deps } = await setup();
  const cancel = {
    step: 'cancel',
    id: 1,
    ruleId: 'r1',
    firingId: 'f1',
    target: { kind: 'chase', action: 1, job: 'j' },
  };
  engine.setStanding.mockReturnValueOnce([cancel]);
  host.dispose();
  expect(executor.cancel).toHaveBeenCalledWith(cancel);
  expect(executor.cancel.mock.invocationCallOrder[0]).toBeLessThan(executor.dispose.mock.invocationCallOrder[0]);
  expect(deps.election.release).toHaveBeenCalled();
  engine.tick.mockClear();
  vi.advanceTimersByTime(10_000);
  host.onPrices([price(100)]);
  expect(engine.tick).not.toHaveBeenCalled();
  expect(engine.observe).not.toHaveBeenCalled();
});

it('stops for good when the engine throws, and hands the error on', async () => {
  const { host, engine, executor, deps } = await setup();
  const error = new Error('unreachable');
  engine.observe.mockImplementation(() => {
    throw error;
  });
  host.onPrices([price(100), price(101)]);
  expect(engine.observe).toHaveBeenCalledTimes(1);
  expect(deps.onFailed).toHaveBeenCalledExactlyOnceWith(error);
  expect(deps.election.release).toHaveBeenCalled();
  expect(executor.dispose).toHaveBeenCalled();
  host.dispose();
  expect(engine.free).toHaveBeenCalledTimes(1);
});

describe('what a closing page leaves behind', () => {
  const row = { firingId: 'f1', claimed: false, message: null, resting: [] };

  it('is kept before the step is carried out, once per change, and cleared when the firing ends', async () => {
    const order: string[] = [];
    const { host, engine, deps } = await setup({
      claim: vi.fn(async () => {
        order.push('claim');
        return 'landed' as const;
      }),
      saveUnfinished: vi.fn(() => void order.push('save')),
    });
    engine.unfinished.mockReturnValue([row]);
    engine.observe.mockReturnValueOnce([record]);
    host.onPrices([price(100)]);
    expect(order).toEqual(['save', 'claim']);
    host.onPrices([price(100)]);
    expect(deps.saveUnfinished).toHaveBeenCalledTimes(1);
    engine.unfinished.mockReturnValue([]);
    host.onPrices([price(100)]);
    expect(deps.saveUnfinished).toHaveBeenLastCalledWith([]);
  });

  it('is reported once, by the tab that leads the browser, after the orders had time to load', async () => {
    const reportLeftBehind = vi.fn(() => false);
    const { state } = await setup({ reportLeftBehind });
    state.leads = false;
    await vi.advanceTimersByTimeAsync(SPIKE_LEFT_BEHIND_WAIT_MS + SPIKE_TICK_MAX_MS);
    expect(reportLeftBehind).not.toHaveBeenCalled();
    state.leads = true;
    await vi.advanceTimersByTimeAsync(SPIKE_TICK_MAX_MS);
    expect(reportLeftBehind).toHaveBeenCalledTimes(1);
    reportLeftBehind.mockReturnValue(true);
    await vi.advanceTimersByTimeAsync(5 * SPIKE_TICK_MAX_MS);
    expect(reportLeftBehind).toHaveBeenCalledTimes(2);
  });

  it('waits while the firings could not be read', async () => {
    const { deps } = await setup({ readFirings: vi.fn(async () => undefined) });
    await vi.advanceTimersByTimeAsync(2 * SPIKE_LEFT_BEHIND_WAIT_MS);
    expect(deps.reportLeftBehind).not.toHaveBeenCalled();
  });
});
