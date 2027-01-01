import { describe, it, expect, vi, beforeEach } from 'vitest';
import { SwarmCommand } from './SwarmCommand';
import { executeCommand } from '../CommandExecutor';
import { serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { CommandContext } from '../Command';
import { MemoryPreprocessStore } from '../../preprocess/memoryStore';
import {
  OrderSide,
  OrderType,
  PositionSide,
  MarginType,
  PositionMode,
  type Position,
  type Balance,
} from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../../types';
import type { EnforcedRiskReservations } from '../../order/enforcedRisk/policy';
import { resetCliEnforcedRiskLedgers } from '../../order/enforcedRisk/gate';
import { setCliEnforcedRiskHost } from '../../order/enforcedRisk/host';
import { cliLedgerOf } from '../../order/enforcedRisk/ledger';
import { decodeWire, encodeWire, setEnforcedRiskPolicy } from '../../order/enforcedRisk/policy';

function pos(p: Partial<Position> = {}): Position {
  return {
    id: p.id ?? 'pos1',
    symbol: p.symbol ?? 'BTCUSDT',
    side: p.side ?? PositionSide.Long,
    entryPrice: p.entryPrice ?? 50_000,
    notional: p.notional ?? 50_000,
    leverage: p.leverage ?? 1,
    marginType: p.marginType ?? MarginType.Isolated,
    positionMode: p.positionMode ?? PositionMode.OneWay,
    unrealizedPnl: p.unrealizedPnl ?? 0,
    contracts: p.contracts ?? 1,
    liquidationPrice: p.liquidationPrice ?? 0,
  } as Position;
}

function bal(p: Partial<Balance> = {}): Balance {
  return {
    used: p.used ?? 0,
    free: p.free ?? 1000,
    total: p.total ?? 1000,
    upnl: p.upnl ?? 0,
  };
}

function makeExchange(opts: { positions?: Position[]; balance?: Balance } = {}): ExchangeLike {
  return {
    // A REAL venue id, not 'test': every write now goes through the shared
    // order policy, which asks `exchangeMetadata` about round-down, infinity
    // stops and the reduce-only clamp. A made-up name answers "unknown venue"
    // and no longer exercises the branches these tests are about.
    name: 'binance',
    store: {
      markets: [
        { id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 } },
        { id: 'ETHUSDT', symbol: 'ETHUSDT', base: 'ETH', quote: 'USDT', precision: { amount: 0.01, price: 0.01 } },
      ],
      tickers: [
        { symbol: 'BTCUSDT', last: 50000 },
        { symbol: 'ETHUSDT', last: 3000 },
      ],
      orders: [],
      positions: opts.positions ?? [],
      balance: opts.balance ?? bal(),
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn().mockResolvedValue(['order-1']),
  } as unknown as ExchangeLike;
}

function ctx(
  args: string[],
  exchange: ExchangeLike,
  symbol = 'BTCUSDT',
  preprocessStore?: MemoryPreprocessStore,
): CommandContext {
  return {
    raw: args.join(' '),
    args: { _: args },
    symbol,
    accountName: 'a',
    exchange,
    preprocessStore,
    adapter: {
      print: vi.fn(),
      printInfo: vi.fn(),
      printError: vi.fn(),
      printSuccess: vi.fn(),
      printWarning: vi.fn(),
      listAccounts: vi.fn().mockReturnValue([]),
      getAccount: vi.fn(),
      addAccount: vi.fn(),
      updateAccount: vi.fn(),
      removeAccount: vi.fn(),
      setDefaultAccount: vi.fn(),
      getDefaultSymbol: vi.fn(),
      setDefaultSymbol: vi.fn(),
      getActiveAccounts: vi.fn().mockReturnValue([]),
      createExchange: vi.fn(),
      startExchange: vi.fn(),
      stopExchange: vi.fn(),
    },
  } as unknown as CommandContext;
}

function placedOrders(ex: ExchangeLike) {
  return (ex.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
}

describe('MEXC native swarm quantities', () => {
  const exchange = () => {
    const ex = makeExchange();
    ex.name = 'mexc';
    ex.store.markets = [
      {
        reduceOnlyMarket: false,
        symbol: 'DOGEUSDT',
        id: 'DOGE_USDT',
        base: 'DOGE',
        quote: 'USDT',
        contractSize: 100,
        precision: { amount: 100, price: 0.00001 },
        limits: { amount: { min: 100, max: 44500000 }, leverage: { min: 1, max: 300 } },
      },
    ];
    ex.store.positions = [pos({ symbol: 'DOGEUSDT', contracts: 13000 })];
    ex.store.tickers = [{ symbol: 'DOGEUSDT', last: 0.1 } as never];
    return ex;
  };
  it('splits 130 into two native 65-contract reductions', async () => {
    const ex = exchange();
    const result = await new SwarmCommand().execute(
      ctx(['swarm', 'sell', '$1300', 'into', '2', 'reduce'], ex, 'DOGEUSDT'),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex).map((order) => order.amount)).toEqual([65, 65]);
    for (const order of placedOrders(ex)) expect(order).not.toHaveProperty('timeInForce');
  });
  it('floors an off-step total before splitting it', async () => {
    const ex = exchange();
    await new SwarmCommand().execute(ctx(['swarm', 'sell', '$1308', 'into', '2', 'reduce'], ex, 'DOGEUSDT'));
    expect(placedOrders(ex).map((order) => order.amount)).toEqual([65, 65]);
  });
});

class DeterministicSwarm extends SwarmCommand {
  // Cycle through fixed weights so size distribution is testable.
  private weights: number[];
  private idx = 0;
  constructor(weights: number[] = [1.5, 0.5, 1.0, 0.7, 1.3]) {
    super();
    this.weights = weights;
  }
  protected randomMultiplier(): number {
    const w = this.weights[this.idx % this.weights.length];
    this.idx++;
    return w;
  }
}

// TEAL-1534: the slices of one swarm are in no order list yet, so each one counts for the next.
describe('a reduce swarm larger than what is free', () => {
  it.each([
    ['$400', [0.002, 0.002, 0.002, 0.002], 0, 'Swarm placed: 4'],
    ['$600', [0.003, 0.003, 0.002], 2, 'Swarm partial: 3 placed, 1 failed'],
  ])('sends %s in four as %j', async (size, sizes, said, summary) => {
    const ex = makeExchange({ positions: [pos({ contracts: 0.01 })] });
    ex.name = 'hyperliquid';
    ex.store.orders = [
      { id: 'ahead', symbol: 'BTCUSDT', side: 'sell', type: 'limit', status: 'open', amount: 0.002, price: 49_000, reduceOnly: true },
    ] as never;
    const context = ctx(['swarm', 'sell', size, 'into', '4', 'reduce'], ex);
    const result = await new SwarmCommand().execute(context);
    expect(result.success).toBe(true);
    expect(placedOrders(ex).map(({ amount }) => amount)).toEqual(sizes);
    const { printWarning, printSuccess } = context.adapter as unknown as Record<string, ReturnType<typeof vi.fn>>;
    const notes = printWarning.mock.calls.map(([text]) => String(text));
    expect(notes.filter((text) => text.includes('of this batch'))).toHaveLength(said);
    expect([...notes, ...printSuccess.mock.calls.map(([text]) => String(text))].at(-1)).toContain(summary);
  });
});

// TEAL-1400: the slices together are never more than the entered size.
describe('SwarmCommand — slices', () => {
  class Slices extends DeterministicSwarm {
    of(total: number, count: number, irregular: boolean, precision: number): number[] {
      return this.distribute(total, count, irregular, precision);
    }
  }

  it('adds up to the entered size, rounded down to a step', () => {
    const wrong: string[] = [];
    for (const precision of [0.001, 0.1, 1, 10]) {
      for (const count of [1, 2, 3, 7, 10]) {
        for (const steps of [10, 10.4, 10.9, 11, 26, 100.5, 999.99]) {
          for (const irregular of [false, true]) {
            const slices = new Slices().of(steps * precision, count, irregular, precision);
            const sum = slices.reduce((a, b) => a + Math.round(b / precision), 0);
            if (sum !== Math.floor(steps)) wrong.push(`${steps} x ${precision} by ${count}: ${slices.join(' ')}`);
          }
        }
      }
    }
    expect(wrong).toEqual([]);
  });

  it('spreads the steps left over instead of growing the last slice', () => {
    expect(new Slices().of(11, 3, false, 1)).toEqual([4, 4, 3]);
    expect(new Slices().of(11.9, 3, false, 1)).toEqual([4, 4, 3]);
  });
});

describe('SwarmCommand — argument parsing', () => {
  let cmd: SwarmCommand;
  beforeEach(() => {
    cmd = new SwarmCommand();
  });

  it('rejects missing side', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/buy.*sell/);
  });

  it("rejects a side that isn't buy/sell", async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'long', '$100', 'into', '5'], ex));
    expect(r.success).toBe(false);
  });

  it('rejects missing size', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'buy'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/size/);
  });

  it("requires the literal 'into <count>' keyword pair", async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'buy', '$100', 'across', '5'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/into/);
  });

  it('rejects non-positive count', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'buy', '$100', 'into', '0'], ex));
    expect(r.success).toBe(false);
  });

  it('rejects bare-number sizes per Phase 0 decision 1', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'buy', '100', 'into', '5'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/Invalid size/);
  });

  it('rejects unknown trailing tokens', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'buy', '$100', 'into', '5', 'frizzle'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/unknown argument/i);
  });
});

describe('SwarmCommand — slice distribution', () => {
  let cmd: SwarmCommand;
  beforeEach(() => {
    cmd = new SwarmCommand();
  });

  it('default mode splits evenly across N orders', async () => {
    const ex = makeExchange();
    // $1000 / 50000 = 0.02 BTC total, /5 = 0.004 each
    await cmd.execute(ctx(['swarm', 'buy', '$1000', 'into', '5'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(5);
    expect(orders.every((o) => o.type === OrderType.Market)).toBe(true);
    expect(orders.every((o) => o.side === OrderSide.Buy)).toBe(true);
    expect(orders.every((o) => o.amount === 0.004)).toBe(true);
  });

  it('honors reduceOnly when `reduce` keyword is present', async () => {
    const ex = makeExchange({
      positions: [pos({ side: PositionSide.Long, contracts: 1 })],
    });
    await cmd.execute(ctx(['swarm', 'sell', '50%', 'into', '5', 'reduce'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(5);
    expect(orders.every((o) => o.reduceOnly === true)).toBe(true);
    // 50% of 1 contract = 0.5, /5 = 0.1 each
    expect(orders.every((o) => o.amount === 0.1)).toBe(true);
  });

  // TEAL-1175: with both legs open, the first one listed set the size.
  it.each([
    ['buy', PositionSide.Short, 0.2],
    ['sell', PositionSide.Long, 1],
  ] as const)('sizes a reducing %s from the side it closes', async (side, closes, held) => {
    const legs = [
      pos({ id: 'l', side: PositionSide.Long, contracts: 1, positionMode: PositionMode.Hedge }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.2, positionMode: PositionMode.Hedge }),
    ];
    for (const positions of [legs, [...legs].reverse()]) {
      const ex = makeExchange({ positions });
      await cmd.execute(ctx(['swarm', side, '50%', 'into', '2', 'reduce'], ex));
      expect(placedOrders(ex).map((o) => o.amount)).toEqual([held / 4, held / 4]);
    }
    const other = makeExchange({ positions: legs.filter((leg) => leg.side !== closes) });
    const refused = await cmd.execute(ctx(['swarm', side, '50%', 'into', '2', 'reduce'], other));
    expect(refused).toMatchObject({
      success: false,
      error: expect.stringMatching(new RegExp(`No ${closes} position`)),
    });
  });

  it('sizes an entry from its own side, or from the only position there is', async () => {
    const long = pos({ id: 'l', side: PositionSide.Long, contracts: 1, leverage: 2 });
    const short = pos({ id: 's', side: PositionSide.Short, contracts: 0.2, leverage: 10 });
    const amounts = async (positions: Position[], size: string) => {
      const ex = makeExchange({ positions, balance: bal({ free: 10_000 }) });
      await cmd.execute(ctx(['swarm', 'sell', size, 'into', '2'], ex));
      return placedOrders(ex).map((o) => o.amount);
    };
    expect(await amounts([long, short], '50%pos')).toEqual([0.05, 0.05]);
    expect(await amounts([long, short], '10%bal')).toEqual([0.1, 0.1]);
    expect(await amounts([long], '50%pos')).toEqual([0.25, 0.25]);
  });

  it('uses balance-scoped % for non-reduce entries', async () => {
    const ex = makeExchange({ balance: bal({ free: 100_000 }) });
    // 10% of 100000 USD = 10000 → /50000 = 0.2 BTC → /5 slices = 0.04 each
    await cmd.execute(ctx(['swarm', 'buy', '10%', 'into', '5'], ex));
    const orders = placedOrders(ex);
    expect(orders.every((o) => o.amount === 0.04)).toBe(true);
  });

  it('errors when total size is too small to split — no slice rounded to zero', async () => {
    // $100 / 50000 = 0.002 BTC, /5 slices = 0.0004 → rounds to 0 at 0.001 precision
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['swarm', 'buy', '$100', 'into', '5'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/too small/);
  });

  it('irregular mode varies sizes around the mean', async () => {
    const cmd2 = new DeterministicSwarm([1.5, 0.5, 1.0, 0.7, 1.3]);
    const ex = makeExchange();
    // $1000 / 50000 = 0.02 BTC total. Weights normalize to mean 1.0
    // (sum 5.0). Each = (w / 5) * 0.02 → adjusted to 0.001 precision.
    await cmd2.execute(ctx(['swarm', 'buy', '$1000', 'into', '5', 'irregular'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(5);
    const amounts = orders.map((o) => o.amount);
    // Sizes are not all equal
    expect(new Set(amounts).size).toBeGreaterThan(1);
    // Sum lands on the exact total (0.02) — last slice absorbs rounding
    const sum = amounts.reduce((a, b) => a + b, 0);
    expect(sum).toBeCloseTo(0.02, 5);
  });

  it('handles trailing instrument override', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['swarm', 'sell', '$300', 'into', '3', 'ETHUSDT'], ex));
    const orders = placedOrders(ex);
    expect(orders.every((o) => o.symbol === 'ETHUSDT')).toBe(true);
    // $300 / 3000 = 0.1 ETH total, /3 = 0.0333... → 0.03 at 0.01 precision
    // Last slice absorbs remainder.
    const sum = orders.map((o) => o.amount).reduce((a, b) => a + b, 0);
    expect(sum).toBeCloseTo(0.1, 5);
  });

  it('handles leading instrument', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['swarm', 'buy', 'ETHUSDT', '$300', 'into', '3'], ex));
    const orders = placedOrders(ex);
    expect(orders.every((o) => o.symbol === 'ETHUSDT')).toBe(true);
    expect(orders).toHaveLength(3);
  });
});

describe('SwarmCommand — failure modes', () => {
  let cmd: SwarmCommand;
  beforeEach(() => {
    cmd = new SwarmCommand();
  });

  it('reports partial when some orders fail', async () => {
    const ex = makeExchange();
    // First call rejects, others succeed
    let n = 0;
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      n++;
      if (n === 1) throw Object.assign(new Error('boom'), { outcome: 'rejected' });
      return ['ok'];
    });
    const r = await cmd.execute(ctx(['swarm', 'buy', '$1000', 'into', '5'], ex));
    expect(r.success).toBe(true); // a definite refusal leaves nothing to check
  });

  it('reports failure when ALL orders fail', async () => {
    const ex = makeExchange();
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(
      Object.assign(new Error('boom'), { outcome: 'rejected' }),
    );
    const r = await cmd.execute(ctx(['swarm', 'buy', '$1000', 'into', '5'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/all orders failed/i);
  });

  it('errors when not connected', async () => {
    const r = await cmd.execute(ctx(['swarm', 'buy', '$100', 'into', '5'], null as unknown as ExchangeLike));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/Not connected/);
  });

  it('errors when exchange does not support placeOrder', async () => {
    const ex = makeExchange();
    delete (ex as unknown as { placeOrder?: unknown }).placeOrder;
    const r = await cmd.execute(ctx(['swarm', 'buy', '$100', 'into', '5'], ex));
    expect(r.success).toBe(false);
  });
});

describe('SwarmCommand — suffix-USD size regression', () => {
  let cmd: SwarmCommand;
  beforeEach(() => {
    cmd = new SwarmCommand();
  });

  it('e2e: `swarm buy 1000$ into 5` fans out across 5 slices', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex));
    expect(placedOrders(ex)).toHaveLength(5);
    expect(placedOrders(ex).every((o) => o.amount === 0.004)).toBe(true);
  });

  it('e2e: `swarm buy 1000$ into 5` with a base="1000" market still fans out on focused symbol', async () => {
    const ex = makeExchange();
    ex.store!.markets = [
      ...(ex.store!.markets ?? []),
      { id: '1000USDT', symbol: '1000USDT', base: '1000', quote: 'USDT', precision: { amount: 1, price: 0.0001 } } as never,
    ];
    ex.store!.tickers = [...(ex.store!.tickers ?? []), { symbol: '1000USDT', last: 0.5 } as never];
    await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(5);
    expect(orders.every((o) => o.symbol === 'BTCUSDT')).toBe(true);
    expect(orders.every((o) => o.amount === 0.004)).toBe(true);
  });

  it('e2e: `swarm sell 1000$ into 5` works symmetrically', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['swarm', 'sell', '1000$', 'into', '5'], ex));
    expect(placedOrders(ex).every((o) => o.amount === 0.004)).toBe(true);
  });

  describe('fatfinger', () => {
    it('rejects when per-slice size exceeds the limit', async () => {
      const ex = makeExchange();
      const store = new MemoryPreprocessStore();
      // Each slice = $1000 / 50000 / 5 = 0.004 BTC. Limit 0.001 → blocked.
      store.setFatfinger('BTCUSDT', 0.001);
      const r = await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex, 'BTCUSDT', store));
      expect(r.success).toBe(false);
      expect(r.error).toMatch(/fatfinger/);
      expect(ex.placeOrder).not.toHaveBeenCalled();
    });

    it('allows when per-slice size is within the limit', async () => {
      const ex = makeExchange();
      const store = new MemoryPreprocessStore();
      store.setFatfinger('BTCUSDT', 0.005);
      const r = await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex, 'BTCUSDT', store));
      expect(r.success).toBe(true);
    });
  });

  describe('result.data.orderIds — capture support', () => {
    it('returns IDs from every successful slice', async () => {
      const ex = makeExchange();
      const placeOrder = ex.placeOrder as ReturnType<typeof vi.fn>;
      placeOrder
        .mockResolvedValueOnce(['s1'])
        .mockResolvedValueOnce(['s2'])
        .mockResolvedValueOnce(['s3'])
        .mockResolvedValueOnce(['s4'])
        .mockResolvedValueOnce(['s5']);
      const r = await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex));
      expect(r.success).toBe(true);
      expect(r.data?.orderIds).toEqual(['s1', 's2', 's3', 's4', 's5']);
    });

    it('partial failures contribute only successful slice IDs', async () => {
      // 5 slices: 3 succeed, 2 reject. The capture only carries the
      // IDs that actually landed — honest about what's cancelable.
      const ex = makeExchange();
      const placeOrder = ex.placeOrder as ReturnType<typeof vi.fn>;
      placeOrder
        .mockResolvedValueOnce(['s1'])
        .mockRejectedValueOnce(Object.assign(new Error('slice 2 failed'), { outcome: 'rejected' }))
        .mockResolvedValueOnce(['s3'])
        .mockRejectedValueOnce(Object.assign(new Error('slice 4 failed'), { outcome: 'rejected' }))
        .mockResolvedValueOnce(['s5']);
      const r = await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex));
      // Partial warning fires but the command still reports success
      // — same shape as before this commit.
      expect(r.success).toBe(true);
      expect(r.data?.orderIds).toEqual(['s1', 's3', 's5']);
    });

    it('all-failure returns error (no data binding)', async () => {
      const ex = makeExchange();
      (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(new Error('boom'));
      const r = await cmd.execute(ctx(['swarm', 'buy', '1000$', 'into', '5'], ex));
      expect(r.success).toBe(false);
      // Error path doesn't construct data — runner sees data=undefined
      // and writes empty string + warning if capture was requested.
      expect(r.data).toBeUndefined();
    });
  });
});

// TSBUG-106: aggregate budget gates exposure-increasing swarms.
describe('SwarmCommand — budget', () => {
  it('blocks a swarm that exceeds the cap (and places nothing)', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(500); // $1000 swarm > $500 cap
    const cmd = new SwarmCommand();
    const r = await cmd.execute(ctx(['swarm', 'buy', '$1000', 'into', '5'], ex, 'BTCUSDT', store));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/budget/i);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('charges the placed slices when within the cap', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(2000);
    const cmd = new SwarmCommand();
    const r = await cmd.execute(ctx(['swarm', 'buy', '$1000', 'into', '5'], ex, 'BTCUSDT', store));
    expect(r.success).toBe(true);
    expect(store.getBudgetSpent()).toBeGreaterThan(0);
    expect(store.getBudgetSpent()).toBeLessThanOrEqual(1000);
  });

  it('does not count a reduce-only swarm against the budget', async () => {
    const ex = makeExchange({ positions: [{ symbol: 'BTCUSDT', contracts: 1 } as unknown as Position] });
    const store = new MemoryPreprocessStore();
    store.setBudget(500);
    const cmd = new SwarmCommand();
    const r = await cmd.execute(ctx(['swarm', 'sell', '$1000', 'into', '5', 'reduce'], ex, 'BTCUSDT', store));
    expect(r.success).toBe(true);
    expect(store.getBudgetSpent()).toBe(0);
  });
});

describe('SwarmCommand — options (TEAL-426)', () => {
  const option = (info: Record<string, unknown>, terms?: Record<string, unknown>) => ({
    symbol: 'BTC-27DEC26-100000-C',
    base: 'BTC',
    quote: 'USDT',
    precision: { amount: 0.01, price: 5 },
    info,
    ...(terms && { option: terms }),
  });
  const refusal =
    'Swarm isn’t available for options: BTC-27DEC26-100000-C is an option market. Place a limit order instead.';

  for (const [label, market] of [
    ['instrumentKind CALL', option({ instrumentKind: 'CALL' })],
    ['instrumentKind PUT', option({ instrumentKind: 'PUT' })],
    ['option terms', option({}, { right: 'call' })],
  ] as const) {
    for (const args of [
      ['swarm', 'buy', 'BTC-27DEC26-100000-C', '$1000', 'into', '3'],
      ['swarm', 'buy', '$1000', 'into', '3', 'BTC-27DEC26-100000-C'],
    ]) {
      it(`refuses an option market (${label}, ${args.join(' ')}) before placing anything`, async () => {
        const ex = makeExchange();
        (ex.store!.markets as unknown[]).push(market);
        ex.store!.tickers!.push({ symbol: 'BTC-27DEC26-100000-C', last: 1200 } as never);
        const r = await new SwarmCommand().execute(ctx(args, ex));
        expect(r.success).toBe(false);
        expect(r.error).toBe(refusal);
        expect(ex.placeOrder).not.toHaveBeenCalled();
      });
    }
  }

  it('still splits a perp while an option market is listed', async () => {
    const ex = makeExchange();
    (ex.store!.markets as unknown[]).push(option({ instrumentKind: 'CALL' }));
    const r = await new SwarmCommand().execute(ctx(['swarm', 'buy', '$1000', 'into', '3'], ex));
    expect(r.success).toBe(true);
    expect(ex.placeOrder).toHaveBeenCalledTimes(3);
  });
});

describe('SwarmCommand under enforced risk mode (TEAL-471)', () => {
  /** A crate stand-in admitting every rung with the planned stop, reserved under the id the host minted. */
  const admitAll = (op: string, text: string): string => {
    const input = decodeWire<unknown>(text);
    if (op === 'cliAdmitOrder') {
      const { ledger, sendId, order } = input as {
        ledger: EnforcedRiskReservations | null;
        sendId: string;
        order: { amount: number };
      };
      const row = { sendId, symbol: 'BTCUSDT', side: OrderSide.Buy, venueOrderIds: [], clientIds: [] };
      return encodeWire({
        ok: {
          kind: 'admitted',
          amount: order.amount,
          stopLoss: 59_000,
          ledger: { sends: [...(ledger?.sends ?? []), row], journals: ledger?.journals ?? [] },
          reserved: true,
          sentBrackets: { long: 59_000 },
        },
      });
    }
    if (op === 'reservationOp') {
      const { state, op: step } = input as {
        state: EnforcedRiskReservations;
        op: { op: string; id: string; ack: { venueOrderIds?: string[] } };
      };
      if (step.op !== 'acknowledgeSend') return encodeWire({ ok: { state } });
      const sends = state.sends.map((r) =>
        r.sendId === step.id ? { ...r, venueOrderIds: step.ack.venueOrderIds ?? r.venueOrderIds } : r,
      );
      return encodeWire({ ok: { state: { ...state, sends } } });
    }
    if (op === 'legPositions') return encodeWire({ ok: { legs: { net: 0, long: 0, short: 0 } } });
    return encodeWire({ error: `unknown op ${op}` });
  };

  it('settles every gated rung by the venue answer: it prepares before reading placeOrder', async () => {
    resetCliEnforcedRiskLedgers();
    setEnforcedRiskPolicy(admitAll);
    setCliEnforcedRiskHost({
      readSettings: () => ({ status: 'known', settings: { enabled: true }, plannedStops: {} }),
      accountOf: () => 'main',
      report: vi.fn(),
    });
    try {
      const ex = makeExchange();
      ex.store.tickers = [{ symbol: 'BTCUSDT', last: 60_000, bid: 60_000, ask: 60_000 } as never];
      const venue = ex.placeOrder as ReturnType<typeof vi.fn>;
      const r = await new SwarmCommand().execute(ctx(['swarm', 'buy', '$300', 'into', '3'], ex));
      expect(r.success).toBe(true);
      expect(venue).toHaveBeenCalledTimes(3);
      expect(venue.mock.calls.every(([order]) => order.stopLoss === 59_000)).toBe(true);
      // each reservation carries its venue id: a send that bypassed the wrapper would hold none
      expect(cliLedgerOf('main').sends.map((r) => r.venueOrderIds)).toEqual([['order-1'], ['order-1'], ['order-1']]);
    } finally {
      setCliEnforcedRiskHost(undefined);
      setEnforcedRiskPolicy(undefined);
      resetCliEnforcedRiskLedgers();
    }
  });
});

describe('SwarmCommand reports every order (TEAL-1082)', () => {
  const UNCONFIRMED = 'We couldn’t confirm this order. Check Open Orders and Positions before trying again.';
  const failed = (message: string, outcome?: string, extra = {}) =>
    Object.assign(new Error(message), { outcome }, extra);
  const swarm = async (...answers: (string[] | Error)[]) => {
    const ex = makeExchange();
    const placeOrder = ex.placeOrder as ReturnType<typeof vi.fn>;
    for (const answer of answers) {
      if (answer instanceof Error) placeOrder.mockRejectedValueOnce(answer);
      else placeOrder.mockResolvedValueOnce(answer);
    }
    const context = ctx(['swarm', 'buy', '$1000', 'into', String(answers.length)], ex);
    return { result: await new SwarmCommand().execute(context), context };
  };

  it.each([
    ['first refused, later lost', [failed('refused', 'notSent'), failed('lost', 'unknown')]],
    ['first lost, later refused', [failed('lost', 'unknown'), failed('refused', 'notSent')]],
    ['first refused, later unclassified', [failed('refused', 'notSent'), failed('lost')]],
  ])('%s is unknown', async (_name, answers) => {
    const { result } = await swarm(...answers);
    expect(result.success).toBe(false);
    expect(result.error).toBe(`Swarm: 1 failed, 1 BTCUSDT buy order(s) not confirmed. ${UNCONFIRMED}`);
    expect(result.errorDetails).toMatchObject({ message: 'lost', outcome: 'unknown', totalOrderCount: 2 });
    expect(result.errorDetails?.elements?.map((row) => row.status).sort()).toEqual(['notSent', 'unknown']);
  });

  it('is not sent only when every order was not sent', async () => {
    const { result } = await swarm(failed('a', 'notSent'), failed('b', 'notSent'));
    expect(result.error).toBe('Swarm: all orders failed to place');
    expect(result.errorDetails).toMatchObject({ outcome: 'notSent', partialOrderIds: [], partialOrderCount: 0 });
    const mixed = await swarm(failed('a', 'notSent'), failed('b', 'rejected'));
    expect(mixed.result.errorDetails?.outcome).toBe('rejected');
  });

  it('is unknown when a refused order names an accepted one, and names it', async () => {
    const { result } = await swarm(
      failed('a', 'notSent'),
      failed('stopped part way', 'notSent', { partialOrderIds: ['kept'] }),
    );
    expect(result.error).toContain('not confirmed (order IDs kept)');
    expect(result.errorDetails).toMatchObject({ outcome: 'unknown', partialOrderIds: ['kept'] });
  });

  it('is unknown when a refused order only counts an accepted one', async () => {
    const { result } = await swarm(
      failed('a', 'notSent'),
      failed('stopped part way', 'notSent', { partialOrderCount: 1 }),
    );
    expect(result.errorDetails?.outcome).toBe('unknown');
  });

  it('keeps an accepted order beside refused ones', async () => {
    const { result, context } = await swarm(failed('a', 'notSent'), ['placed'], failed('b', 'notSent'));
    expect(result).toMatchObject({ success: true, data: { orderIds: ['placed'] } });
    expect(result.errorDetails).toMatchObject({ outcome: 'rejected', partialOrderIds: ['placed'] });
    expect(context.adapter.printWarning).toHaveBeenCalledWith('Swarm partial: 1 placed, 2 failed');
  });

  it('fails when an order beside an accepted one is lost, and names the accepted one', async () => {
    const { result } = await swarm(['placed'], failed('lost', 'unknown'));
    expect(result).toMatchObject({ success: false, data: { orderIds: ['placed'] } });
    expect(result.errorDetails).toMatchObject({ outcome: 'unknown', partialOrderIds: ['placed'] });
    expect(result.error).toBe(
      `Swarm partial: 1 placed (order IDs placed), 1 BTCUSDT buy order(s) not confirmed. ${UNCONFIRMED}`,
    );
  });

  it('counts an accepted order that returned no ID', async () => {
    const { result } = await swarm([], failed('a', 'notSent'));
    expect(result.errorDetails).toMatchObject({ outcome: 'rejected', partialOrderIds: [], partialOrderCount: 1 });
    expect(result.errorDetails?.elements).toBeUndefined();
  });

  it('reads orders its own policy refused as not sent', async () => {
    const ex = makeExchange();
    (ex as { name: string }).name = 'bybit';
    ex.store!.markets![0] = { ...ex.store!.markets![0], info: { symbolType: 'stock' } } as never;
    const r = await new SwarmCommand().execute(ctx(['swarm', 'buy', '$1000', 'into', '2'], ex));
    expect(ex.placeOrder).not.toHaveBeenCalled();
    expect(r.errorDetails?.outcome).toBe('notSent');
  });

  it('hands the details to the host through the executor', async () => {
    const ex = makeExchange();
    (ex.placeOrder as ReturnType<typeof vi.fn>)
      .mockRejectedValueOnce(failed('refused', 'notSent'))
      .mockRejectedValueOnce(failed('lost', 'unknown'));
    const { adapter } = ctx([], ex);
    const result = await executeCommand('swarm buy $1000 into 2', 'BTCUSDT', 'main', ex, adapter);
    expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
    // The host's own reader discards a malformed journal whole.
    expect(serializeCommandError(result.errorDetails).elements).toHaveLength(2);
  });
});
