/**
 * Tests for `TasksCommand` (the unified-task aggregator) and
 * `KillCommand` (most-recent-active / by-id / kill-all). Both touch
 * the singletons `chaserOrderManagerInstance` and `twapManager`, so
 * the harness drains both before each test.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { TasksCommand, listTasks } from './TasksCommand';
import { KillCommand } from './KillCommand';
import { ChasersCommand } from '../trading/ChasersCommand';
import { TwapCommand } from '../trading/TwapCommand';
import { armTrigger, clearTriggers, listTriggers } from '../../triggers/triggerRegistry';
import { ChaserOrderInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderInstance';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { TwapInstance } from '@tealstreet/safe-cex/src/webworker/twap/TwapInstance';
import { TwapStatus } from '@tealstreet/safe-cex/src/webworker/twap/TwapStatus';
import { OrderSide, type Market } from '@tealstreet/safe-cex/src/types';
import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { CommandContext } from '../Command';
import type { CLIPlatformAdapter } from '../../types';

const MARKET: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.01 },
  limits: { amount: { min: 0.001, max: 1000 }, leverage: { min: 1, max: 100 } },
} satisfies Market;

const ETH_MARKET: Market = {
  ...MARKET,
  id: 'ETHUSDT',
  symbol: 'ETHUSDT',
  base: 'ETH',
};

function makeExchange(): Exchange {
  const tickers = [
    { symbol: 'BTCUSDT', last: 50000, bid: 49995, ask: 50005 },
    { symbol: 'ETHUSDT', last: 3000, bid: 2999, ask: 3001 },
  ];
  return {
    name: 'mock',
    store: {
      tickers,
      tickersBySymbol: Object.fromEntries(tickers.map((t) => [t.symbol, t])),
      orders: [],
      positions: [],
      markets: [MARKET, ETH_MARKET],
      marketsBySymbol: { BTCUSDT: MARKET, ETHUSDT: ETH_MARKET },
      updateIds: { orders: 0, positions: 0, tickers: 0, balance: 0 },
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    on: vi.fn(),
    off: vi.fn(),
    placeOrder: vi.fn().mockResolvedValue(['order-1']),
    cancelOrders: vi.fn().mockResolvedValue(undefined),
  } as unknown as Exchange;
}

function makeAdapter(): CLIPlatformAdapter {
  return {
    print: vi.fn(),
    printInfo: vi.fn(),
    printError: vi.fn(),
    printSuccess: vi.fn(),
    printWarning: vi.fn(),
    printRaw: vi.fn(),
    listAccounts: vi.fn().mockReturnValue([]),
    getAccount: vi.fn(),
    addAccount: vi.fn(),
    updateAccount: vi.fn(),
    removeAccount: vi.fn(),
    setDefaultAccount: vi.fn(),
    getDefaultSymbol: vi.fn(),
    setDefaultSymbol: vi.fn(),
    getActiveAccounts: vi.fn().mockReturnValue([]),
    listExchanges: vi.fn().mockReturnValue([]),
    createExchange: vi.fn(),
    startExchange: vi.fn(),
    stopExchange: vi.fn(),
    startCapture: vi.fn(),
  } as unknown as CLIPlatformAdapter;
}

function ctx(args: string[], adapter: CLIPlatformAdapter): CommandContext {
  return {
    raw: args.join(' '),
    args: { _: args },
    symbol: 'BTCUSDT',
    accountName: 'a',
    exchange: makeExchange() as never,
    adapter,
  } as unknown as CommandContext;
}

/** Add a chaser via the manager — picks up the manager's processInstance
 *  side effects, but for these tests we only care about the registry
 *  bookkeeping (instances array) and the instance state. We immediately
 *  cancel its order placement promise so it doesn't actually try to
 *  trade. */
function spawnChaser(symbol = 'BTCUSDT', side: OrderSide = OrderSide.Buy): ChaserOrderInstance {
  const exchange = makeExchange();
  const inst = new ChaserOrderInstance(exchange, {
    symbol,
    size: 0.1,
    side,
    maxAttempts: 1000,
    delay: 1000,
  });
  chaserOrderManagerInstance.add(inst);
  return inst;
}

/** A Phemex `twap chase` whose only slice is out and not yet settled. */
async function spawnFinalPhemexSlice() {
  const exchange = Object.assign(makeExchange(), { name: 'phemex' });
  const twap = new TwapInstance(exchange, { postMessage: vi.fn() } as unknown as Worker, {
    accountName: 'a',
    activeMarket: MARKET,
    size: 0.2,
    duration: 1,
    ordersCount: 1,
    side: OrderSide.Buy,
    chaserDelay: 1000,
    reduceOnly: false,
    randomnessPercentage: 0,
    useLimitOrders: false,
    useChaserOrders: true,
    timeoutPct: 10,
  }, vi.fn());
  twapManager.add(twap);
  await twap.start();
  return { exchange, twap };
}

function spawnTwap(symbol = 'BTCUSDT', side: OrderSide = OrderSide.Buy): TwapInstance {
  const exchange = makeExchange();
  const worker = { postMessage: vi.fn() } as unknown as Worker;
  const inst = new TwapInstance(exchange, worker, {
    accountName: 'a',
    activeMarket: { ...MARKET, symbol },
    size: 1.0,
    duration: 10,
    ordersCount: 5,
    side,
    chaserDelay: 1000,
    reduceOnly: false,
    randomnessPercentage: 0,
    useLimitOrders: false,
    useChaserOrders: false,
  }, vi.fn());
  twapManager.runningTwaps.set(inst.id, inst);
  return inst;
}

function armWhen(symbol = 'BTCUSDT') {
  return armTrigger({
    describe: `price >= 99999 (${symbol})`,
    action: 'be +3%',
    symbol,
    account: 'main',
    resolveExchange: () => null,
    condition: { check: () => false, describe: 'price >= 99999', resolveMarkets: () => {} },
    run: async () => undefined,
  });
}

function drainSingletons() {
  clearTriggers();
  while (chaserOrderManagerInstance.instances.length > 0) {
    const inst = chaserOrderManagerInstance.instances[0];
    try {
      chaserOrderManagerInstance.removeKeepOrder(inst.id);
    } catch {
      /* fall through */
    }
    if (chaserOrderManagerInstance.instances.includes(inst)) {
      chaserOrderManagerInstance.instances.splice(
        chaserOrderManagerInstance.instances.indexOf(inst),
        1,
      );
    }
  }
  twapManager.runningTwaps.clear();
}

// ─── listTasks (the aggregator) ──────────────────────────────────────

describe('listTasks', () => {
  beforeEach(drainSingletons);

  it('returns [] when nothing is registered', () => {
    expect(listTasks()).toEqual([]);
  });

  /**
   * Triggers are emitted FIRST so that bare `kill` — which takes the LAST
   * active row — keeps meaning "the chaser or TWAP I just started". Appending
   * them would silently move that target onto an armed `when`, and killing the
   * wrong thing here means either an unmanaged order or an unprotected
   * position.
   */
  it('lists armed triggers before chasers, so bare `kill` still means the chaser', () => {
    armWhen();
    const chaser = spawnChaser();
    const rows = listTasks();
    expect(rows[0].type).toBe('when');
    expect(rows[rows.length - 1].id).toBe(chaser.id);
  });

  it('carries a trigger with no side, rather than inventing one', () => {
    armWhen();
    const row = listTasks()[0];
    expect(row.side).toBeUndefined();
    expect(row.progress).toContain('be +3%');
    expect(row.active).toBe(true);
  });

  it('returns chasers in registration order, with active=true while live', () => {
    const c1 = spawnChaser();
    const c2 = spawnChaser('ETHUSDT', OrderSide.Sell);
    const rows = listTasks();
    expect(rows.map((r) => r.id)).toEqual([c1.id, c2.id]);
    expect(rows.map((r) => r.type)).toEqual(['chase', 'chase']);
    expect(rows.map((r) => r.side)).toEqual(['BUY', 'SELL']);
    expect(rows.map((r) => r.symbol)).toEqual(['BTCUSDT', 'ETHUSDT']);
    expect(rows.every((r) => r.active)).toBe(true);
  });

  it('returns TWAPs after chasers (insertion-order convention)', () => {
    const c = spawnChaser();
    const t = spawnTwap();
    const rows = listTasks();
    expect(rows.map((r) => r.id)).toEqual([c.id, t.id]);
    expect(rows.map((r) => r.type)).toEqual(['chase', 'twap']);
  });

  it('marks completed tasks active=false', () => {
    const c = spawnChaser();
    c.markComplete('done');
    const rows = listTasks();
    expect(rows[0].active).toBe(false);
    expect(rows[0].status).toBe('done');
  });

  it('TWAP status maps onto the canonical strings', () => {
    const t = spawnTwap();
    // Default TwapInstance state.status is 'idle' — everything other
    // than Running / Paused / Completed falls through to String(...).
    expect(listTasks()[0].status).toBe(String(t.state.status));
  });

  it('TWAP progress reads ordersExecuted / ordersCount', () => {
    const t = spawnTwap();
    // Default ordersExecuted = 0, ordersCount = 5.
    expect(listTasks()[0].progress).toBe('0/5 slices (0.0%)');
    // Mutate state directly (test scaffolding, not the public API).
    t.state.ordersExecuted = 2;
    expect(listTasks()[0].progress).toBe('2/5 slices (40.0%)');
  });
});

// ─── TasksCommand (the print path) ───────────────────────────────────

describe('TasksCommand', () => {
  let cmd: TasksCommand;
  beforeEach(() => {
    drainSingletons();
    cmd = new TasksCommand();
  });

  it('prints "(no active tasks)" when the registry is empty', async () => {
    const adapter = makeAdapter();
    await cmd.execute(ctx(['tasks'], adapter));
    expect(adapter.printInfo).toHaveBeenCalledWith('(no active tasks)');
  });

  it('prints one row per task plus a summary footer', async () => {
    spawnChaser();
    spawnChaser('ETHUSDT', OrderSide.Sell);
    const adapter = makeAdapter();
    await cmd.execute(ctx(['tasks'], adapter));
    const lines = (adapter.print as ReturnType<typeof vi.fn>).mock.calls[0][0] as string[];
    // 2 task rows + 1 summary line
    expect(lines).toHaveLength(3);
    expect(lines[0]).toMatch(/chase/);
    expect(lines[1]).toMatch(/chase/);
    expect(lines[2]).toMatch(/active: 2.*completed: 0/);
  });

  it('formats short IDs to 8 chars', async () => {
    const c = spawnChaser();
    const adapter = makeAdapter();
    await cmd.execute(ctx(['tasks'], adapter));
    const lines = (adapter.print as ReturnType<typeof vi.fn>).mock.calls[0][0] as string[];
    expect(lines[0]).toMatch(new RegExp(`\\[${c.id.slice(0, 8)}\\]`));
  });

  it('formats stopped tasks with brackets around the status', async () => {
    const c = spawnChaser();
    c.markComplete('user');
    const adapter = makeAdapter();
    await cmd.execute(ctx(['tasks'], adapter));
    const lines = (adapter.print as ReturnType<typeof vi.fn>).mock.calls[0][0] as string[];
    expect(lines[0]).toMatch(/\[user\]$/);
  });

  it('summary counts active vs completed correctly', async () => {
    const c1 = spawnChaser();
    spawnChaser();
    c1.markComplete('done');
    const adapter = makeAdapter();
    await cmd.execute(ctx(['tasks'], adapter));
    const lines = (adapter.print as ReturnType<typeof vi.fn>).mock.calls[0][0] as string[];
    expect(lines[lines.length - 1]).toMatch(/active: 1.*completed: 1/);
  });
});

// ─── KillCommand ─────────────────────────────────────────────────────

describe('KillCommand', () => {
  let cmd: KillCommand;
  beforeEach(() => {
    drainSingletons();
    cmd = new KillCommand();
  });

  describe('no args — kill the most-recent active task', () => {
    it("errors when there's nothing to kill", async () => {
      const r = await cmd.execute(ctx(['kill'], makeAdapter()));
      expect(r.success).toBe(false);
      expect(r.error).toMatch(/No active tasks/);
    });

    it('targets the most-recent active row in listTasks() order', async () => {
      const c1 = spawnChaser();
      const c2 = spawnChaser();
      const adapter = makeAdapter();
      await cmd.execute(ctx(['kill'], adapter));
      // c2 is the most-recent → it's the one removed.
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c1.id)).toBeDefined();
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c2.id)).toBeUndefined();
      expect(adapter.printSuccess).toHaveBeenCalledWith(
        expect.stringMatching(new RegExp(`Killed chase \\[${c2.id.slice(0, 8)}\\]`)),
      );
    });

    it('skips already-stopped tasks when finding most-recent', async () => {
      const c1 = spawnChaser();
      const c2 = spawnChaser();
      c2.markComplete('done'); // c2 is already stopped → kill targets c1
      await cmd.execute(ctx(['kill'], makeAdapter()));
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c1.id)).toBeUndefined();
    });
  });

  describe('id-prefix targeting', () => {
    it('matches an active task by ID prefix', async () => {
      const c = spawnChaser();
      const prefix = c.id.slice(0, 6);
      const adapter = makeAdapter();
      await cmd.execute(ctx(['kill', prefix], adapter));
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c.id)).toBeUndefined();
      expect(adapter.printSuccess).toHaveBeenCalledWith(
        expect.stringMatching(/Killed chase/),
      );
    });

    it('matches the full ID', async () => {
      const c = spawnChaser();
      await cmd.execute(ctx(['kill', c.id], makeAdapter()));
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c.id)).toBeUndefined();
    });

    it('errors when no active task matches', async () => {
      spawnChaser();
      const r = await cmd.execute(ctx(['kill', 'nonexistent'], makeAdapter()));
      expect(r.success).toBe(false);
      expect(r.error).toMatch(/No active task matches/);
    });

    it('skips already-stopped tasks during prefix match', async () => {
      const c = spawnChaser();
      c.markComplete('done');
      const r = await cmd.execute(ctx(['kill', c.id.slice(0, 6)], makeAdapter()));
      expect(r.success).toBe(false);
      // Stopped tasks don't count as active matches.
    });
  });

  describe('"kill all"', () => {
    it("returns info when there's nothing active", async () => {
      const adapter = makeAdapter();
      const r = await cmd.execute(ctx(['kill', 'all'], adapter));
      expect(r.success).toBe(true);
      expect(adapter.printInfo).toHaveBeenCalledWith('(no active tasks to kill)');
    });

    it('kills every active chaser', async () => {
      spawnChaser();
      spawnChaser();
      spawnChaser();
      await cmd.execute(ctx(['kill', 'all'], makeAdapter()));
      expect(chaserOrderManagerInstance.instances).toHaveLength(0);
    });

    it('does not double-count stopped tasks', async () => {
      const c1 = spawnChaser();
      spawnChaser();
      c1.markComplete('done');
      const adapter = makeAdapter();
      await cmd.execute(ctx(['kill', 'all'], adapter));
      expect(adapter.printSuccess).toHaveBeenCalledWith('Killed 1 task(s)');
    });
  });

  describe('"kill last" / aliases — fuck / terminate', () => {
    it('"kill last" behaves like "kill" (most-recent active task)', async () => {
      const c1 = spawnChaser();
      const c2 = spawnChaser();
      await cmd.execute(ctx(['kill', 'last'], makeAdapter()));
      // c2 is the most-recent active row → it's the one removed.
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c1.id)).toBeDefined();
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c2.id)).toBeUndefined();
    });

    it('"kill LAST" is case-insensitive', async () => {
      spawnChaser();
      const c2 = spawnChaser();
      await cmd.execute(ctx(['kill', 'LAST'], makeAdapter()));
      expect(chaserOrderManagerInstance.instances.find((i) => i.id === c2.id)).toBeUndefined();
    });

    it('exposes "fuck" and "terminate" as aliases', () => {
      expect(cmd.aliases).toEqual(expect.arrayContaining(['fuck', 'terminate']));
    });
  });
});

describe('a Phemex TWAP settling its final slice', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    drainSingletons();
  });
  afterEach(() => {
    drainSingletons();
    vi.useRealTimers();
  });

  it('is an active task that kill stops before any market remainder', async () => {
    const { exchange, twap } = await spawnFinalPhemexSlice();
    expect(listTasks().find((row) => row.id === twap.id)).toMatchObject({ status: 'running', active: true });
    const result = await new KillCommand().execute(ctx(['kill', twap.id], makeAdapter()));
    expect(result.success).toBe(true);
    expect(twapManager.getById(twap.id)).toBeUndefined();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(exchange.placeOrder).not.toHaveBeenCalledWith(expect.objectContaining({ type: 'market' }));
  });

  it.each(['id', 'all'])('is accepted by twap stop (%s)', async (target) => {
    const { twap } = await spawnFinalPhemexSlice();
    // Generated ids mix cases.
    Object.assign(twap, { id: 'AbCdEfGh-final' });
    twapManager.runningTwaps.clear();
    twapManager.add(twap);
    const result = await new TwapCommand().execute(
      ctx(['twap', 'stop', target === 'all' ? 'all' : twap.id.slice(0, 8)], makeAdapter()),
    );
    expect(result).toMatchObject({ success: true, taskAction: { action: 'stop', type: 'twap' } });
  });
});

describe('an ID prefix shared by several tasks', () => {
  beforeEach(drainSingletons);

  const twapWithId = (id: string) => {
    const twap = spawnTwap();
    twapManager.runningTwaps.delete(twap.id);
    twap.id = id;
    twapManager.add(twap);
    return twap;
  };
  const chaserWithId = (id: string) => {
    const chaser = spawnChaser();
    Object.assign(chaser, { _id: id });
    return chaser;
  };
  const stopTwap = (target: string) => new TwapCommand().execute(ctx(['twap', 'stop', target], makeAdapter()));
  const kill = (target: string) => new KillCommand().execute(ctx(['kill', target], makeAdapter()));
  const cancelChaser = (target: string) =>
    new ChasersCommand().execute(ctx(['chasers', 'cancel', target], makeAdapter()));

  it('twap stop refuses it and lists the matches', async () => {
    twapWithId('Ab3xQQQQ-one');
    twapWithId('aB3xqqqq-two');
    const result = await stopTwap('ab');
    expect(result.success).toBe(false);
    expect(result.taskAction).toBeUndefined();
    expect(result.error).toContain('Ab3xQQQQ, aB3xqqqq');
    // Same exact-case prefix twice.
    twapWithId('Ab3xZZZZ-three');
    expect((await stopTwap('Ab3x')).success).toBe(false);
  });

  it('twap stop takes the only exact-case match', async () => {
    twapWithId('Ab3xQQQQ-one');
    twapWithId('aB3xqqqq-two');
    expect(await stopTwap('aB3x')).toMatchObject({ success: true, taskAction: { taskId: 'aB3xqqqq-two' } });
  });

  it('kill refuses it and stops nothing', async () => {
    twapWithId('Ab3xQQQQ-one');
    const chaser = chaserWithId('aB3xqqqq-two');
    const refused = await kill('ab3x');
    expect(refused.success).toBe(false);
    expect(refused.error).toContain('aB3xqqqq, Ab3xQQQQ');
    expect(chaser.isStopped).toBe(false);
    expect(twapManager.runningTwaps.size).toBe(1);
    expect((await kill('Ab3x')).success).toBe(true);
    expect(twapManager.runningTwaps.size).toBe(0);
    expect(chaser.isStopped).toBe(false);
  });

  it('chasers cancel refuses it and stops nothing', async () => {
    const first = chaserWithId('Ab3xQQQQ-one');
    const second = chaserWithId('aB3xqqqq-two');
    const third = chaserWithId('Ab3xZZZZ-three');
    for (const target of ['ab3x', 'Ab3x']) {
      const result = await cancelChaser(target);
      expect(result.success).toBe(false);
      expect(result.error).toContain('Nothing was stopped');
    }
    expect([first, second, third].some((chaser) => chaser.isStopped)).toBe(false);
    await cancelChaser('aB3x');
    expect([first, second, third].map((chaser) => chaser.isStopped)).toEqual([false, true, false]);
  });
});
