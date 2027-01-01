import { describe, it, expect, vi, beforeEach } from 'vitest';
import { ScaleCommand } from './ScaleCommand';
import type { CommandContext } from '../Command';
import { OrderSide, OrderType, OrderTimeInForce, type PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../../types';
import { MemoryPreprocessStore } from '../../preprocess/memoryStore';
import { executeCommand } from '../CommandExecutor';
import { WorkerPlatformAdapter } from '../../worker-host/WorkerPlatformAdapter';

function makeExchange(): ExchangeLike {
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
        { symbol: 'BTCUSDT', last: 50_000 },
        { symbol: 'ETHUSDT', last: 3_000 },
      ],
      orders: [],
      positions: [],
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrders: vi.fn().mockImplementation(async (orders: PlaceOrderOpts[]) => orders.map((_, i) => `order-${i}`)),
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

function placedOrders(ex: ExchangeLike): PlaceOrderOpts[] {
  const calls = (ex.placeOrders as ReturnType<typeof vi.fn>).mock.calls;
  // ScaleCommand calls placeOrders ONCE with the full batch.
  return calls[0]?.[0] ?? [];
}

describe('ScaleCommand — preconditions', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it('errors when not connected', async () => {
    const r = await cmd.execute(
      ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], null as unknown as ExchangeLike),
    );
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/Not connected/);
  });

  it("errors when exchange doesn't support placeOrders", async () => {
    const ex = makeExchange();
    delete (ex as unknown as { placeOrders?: unknown }).placeOrders;
    const r = await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/does not support/);
  });

  it('errors when ticker price is unavailable', async () => {
    const ex = makeExchange();
    ex.store!.tickers = [];
    // Price resolution reports a clean command error when no ticker is loaded.
    const r = await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/[Pp]rice/);
  });
});

describe('ScaleCommand — argument validation', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it.each([
    [['scale', 'sideways', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], 'invalid side'],
    [['scale', 'buy', '$1000', 'across', '5', 'from', '49000', 'to', '50000'], 'wrong "into" keyword'],
    [['scale', 'buy', '$1000', 'into', 'five', 'from', '49000', 'to', '50000'], 'count not numeric'],
    [['scale', 'buy', '$1000', 'into', '5', 'starting', '49000', 'to', '50000'], 'wrong "from" keyword'],
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'till', '50000'], 'wrong "to" keyword'],
    [['scale', 'buy', '100', 'into', '5', 'from', '49000', 'to', '50000'], 'bare number size'],
  ])('rejects malformed input (%s)', async (args, _label) => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(args, ex));
    expect(r.success).toBe(false);
  });
});

// A05: the allocator is linear-only. Reserved distribution modifiers
// must fail parsing with an error naming the implemented flags.
describe('ScaleCommand — modifier honesty', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it.each([
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'cubic'], 'cubic'],
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'icubic'], 'icubic'],
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'cubic', '2'], 'cubic'],
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'cubic', 'BTCUSDT'], 'cubic'],
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'exponential'], 'exponential'],
    [['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'exponential', 'BTCUSDT'], 'exponential'],
  ])('rejects an unimplemented modifier with the supported list (%s)', async (args, modifier) => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(args, ex));
    expect(r.success).toBe(false);
    expect(r.error).toContain(`modifier '${modifier}' is not implemented; supported: reduce, taker`);
    expect(ex.placeOrders).not.toHaveBeenCalled();
  });

  it.each([['bogus'], ['bogus', 'BTCUSDT']])(
    'rejects an unknown symbol before any later token: %s',
    async (...tail) => {
      const ex = makeExchange();
      const r = await cmd.execute(
        ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', ...tail], ex),
      );
      expect(r.success).toBe(false);
      expect(r.error).toContain('Unknown argument "bogus"');
      expect(r.error).not.toContain('modifier');
      expect(ex.placeOrders).not.toHaveBeenCalled();
    },
  );

  it('rejects `cubic` even when a CUBIC market resolves as a symbol (reserved keyword)', async () => {
    const ex = makeExchange();
    ex.store!.markets = [
      ...(ex.store!.markets ?? []),
      { id: 'CUBICUSDT', symbol: 'CUBICUSDT', base: 'CUBIC', quote: 'USDT', precision: { amount: 1, price: 0.01 } } as never,
    ];
    ex.store!.tickers = [...(ex.store!.tickers ?? []), { symbol: 'CUBICUSDT', last: 5 } as never];
    const r = await cmd.execute(
      ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000', 'cubic'], ex),
    );
    expect(r.success).toBe(false);
    expect(r.error).toBe(`modifier 'cubic' is not implemented; supported: reduce, taker`);
    expect(ex.placeOrders).not.toHaveBeenCalled();
  });

  it.each([
    [['scale', 'sell', '$1000', 'into', '3', 'from', '50000', 'to', '51000', 'reduce'], 'reduce alone'],
    [['scale', 'buy', '$1000', 'into', '3', 'from', '49000', 'to', '50000', 'taker'], 'taker alone'],
    [['scale', 'sell', '$1000', 'into', '3', 'from', '50000', 'to', '51000', 'reduce', 'taker'], 'reduce + taker'],
    [['scale', 'sell', '$1000', 'into', '3', 'from', '50000', 'to', '51000', 'taker', 'reduce'], 'taker + reduce'],
    [
      ['scale', 'buy', '$1000', 'into', '3', 'from', '2900', 'to', '3000', 'taker', 'ETHUSDT'],
      'supported modifier + symbol scope',
    ],
  ])('still parses supported modifiers (%s)', async (args, _label) => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(args, ex));
    expect(r.success).toBe(true);
    expect(ex.placeOrders).toHaveBeenCalledTimes(1);
  });

  it('keeps reduce-only and taker semantics when both flags are present', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(
      ctx(['scale', 'sell', '$1000', 'into', '3', 'from', '50000', 'to', '51000', 'reduce', 'taker'], ex),
    );
    expect(r.success).toBe(true);
    const orders = placedOrders(ex);
    expect(orders.every((o) => o.reduceOnly === true)).toBe(true);
    expect(orders.every((o) => o.timeInForce === undefined)).toBe(true);
  });

  it('reports an unresolved symbol scope as an unknown symbol, not a modifier', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(
      ctx(['scale', 'buy', '$1000', 'into', '3', 'from', '49000', 'to', '50000', 'BTCUSDX'], ex),
    );
    expect(r.success).toBe(false);
    expect(r.error).toContain(
      'Unknown symbol "BTCUSDX". Use a valid market symbol, or omit it to trade the focused symbol (BTCUSDT).',
    );
    expect(ex.placeOrders).not.toHaveBeenCalled();
  });
});

describe('ScaleCommand — options (TEAL-426)', () => {
  const option = (info: Record<string, unknown>, terms?: Record<string, unknown>) => ({
    symbol: 'BTC-27DEC26-100000-C',
    base: 'BTC',
    quote: 'USDT',
    precision: { amount: 0.01, price: 5 },
    info,
    ...(terms && { option: terms }),
  });

  for (const [label, market] of [
    ['instrumentKind CALL', option({ instrumentKind: 'CALL' })],
    ['instrumentKind PUT', option({ instrumentKind: 'PUT' })],
    ['option terms', option({}, { right: 'call' })],
  ] as const) {
    it(`refuses an option market (${label}) before placing anything`, async () => {
      const ex = makeExchange();
      (ex.store!.markets as unknown[]).push(market);
      ex.store!.tickers!.push({ symbol: 'BTC-27DEC26-100000-C', last: 100 } as never);
      const r = await new ScaleCommand().execute(
        ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '90', 'to', '95'], ex, 'BTC-27DEC26-100000-C'),
      );
      expect(r.success).toBe(false);
      expect(r.error).toBe(
        'Scale isn’t available for options: BTC-27DEC26-100000-C is an option market. Place a limit order instead.',
      );
      expect(ex.placeOrders).not.toHaveBeenCalled();
    });
  }

  it('still scales a future whose instrumentKind is FUTURE', async () => {
    const ex = makeExchange();
    (ex.store!.markets![0] as { info?: unknown }).info = { instrumentKind: 'FUTURE' };
    await new ScaleCommand().execute(ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(placedOrders(ex)).toHaveLength(5);
  });
});

describe('ScaleCommand — order distribution', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it('places exactly N orders', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(placedOrders(ex)).toHaveLength(5);
  });

  it('sizes $2400 at 40k and 80k as $1200 per rung', async () => {
    const ex = makeExchange();
    ex.store!.tickers![0].last = 82_000;

    const result = await cmd.execute(ctx(['scale', 'buy', '$2400', 'into', '2', 'from', '40000', 'to', '80000'], ex));

    expect(result.success).toBe(true);
    expect(placedOrders(ex)).toMatchObject([
      { price: 40_000, amount: 0.03 },
      { price: 80_000, amount: 0.015 },
    ]);
  });

  it.each(['$20', '10%bal'])('sizes %s using the tick-rounded outgoing rung prices', async (size) => {
    const ex = makeExchange();
    Object.assign(ex.store!.markets![0], { id: 'MEMEUSDT', symbol: 'MEMEUSDT', base: 'MEME', precision: { amount: 1, price: 0.001 } });
    Object.assign(ex.store!.tickers![0], { symbol: 'MEMEUSDT', last: 0.002 });
    ex.store!.balance = { free: 200, total: 200, used: 0, upnl: 0 };

    const result = await cmd.execute(
      ctx(['scale', 'buy', size, 'into', '2', 'from', '0.0015', 'to', '0.0016'], ex, 'MEMEUSDT'),
    );

    expect(result.success).toBe(true);
    expect(placedOrders(ex)).toMatchObject([
      { price: 0.002, amount: 5_000 },
      { price: 0.002, amount: 5_000 },
    ]);
    expect(placedOrders(ex).reduce((sum, order) => sum + order.amount * order.price!, 0)).toBe(20);
  });

  it('allocates each dollar share before rounding its size to the lot step', async () => {
    const ex = makeExchange();

    const result = await cmd.execute(ctx(['scale', 'buy', '$260', 'into', '2', 'from', '100000', 'to', '110000'], ex));

    expect(result.success).toBe(true);
    // Each $130 share rounds to .001 BTC, not .002 at the first rung.
    expect(placedOrders(ex)).toMatchObject([
      { price: 100_000, amount: 0.001 },
      { price: 110_000, amount: 0.001 },
    ]);
  });

  it.each(['$2000', '50%bal'])(
    'splits inverse %s into equal native contracts regardless of rung price',
    async (size) => {
      const ex = makeExchange();
      Object.assign(ex.store!.markets![0], {
        isInverse: true,
        contractSize: 100,
        precision: { amount: 1, price: 0.01 },
      });
      ex.store!.balance = { free: 4_000, total: 4_000, used: 0, upnl: 0 };

      const result = await cmd.execute(ctx(['scale', 'buy', size, 'into', '2', 'from', '40000', 'to', '80000'], ex));

      expect(result.success).toBe(true);
      expect(placedOrders(ex)).toMatchObject([
        { price: 40_000, amount: 10 },
        { price: 80_000, amount: 10 },
      ]);
    },
  );

  it.each(['$40', '10%bal'])('refuses %s when the allocated rungs round to zero', async (size) => {
    const ex = makeExchange();
    ex.store!.balance = { free: 400, total: 400, used: 0, upnl: 0 };

    await expect(
      cmd.execute(ctx(['scale', 'buy', size, 'into', '2', 'from', '60000', 'to', '60001'], ex)),
    ).rejects.toThrow(/lot step/);
    expect(ex.placeOrders).not.toHaveBeenCalled();
  });

  it('converts DOGE rung shares to native 1000-DOGE contracts', async () => {
    const ex = makeExchange();
    const market = ex.store!.markets![0];
    market.symbol = 'DOGEUSDT';
    market.base = 'DOGE';
    market.contractSize = 1_000;
    market.precision = { amount: 0.01, price: 0.0001 };
    ex.store!.tickers![0].symbol = 'DOGEUSDT';
    ex.store!.tickers![0].last = 0.1;

    const result = await cmd.execute(
      ctx(['scale', 'buy', '$30', 'into', '2', 'from', '0.05', 'to', '0.1'], ex, 'DOGEUSDT'),
    );

    expect(result.success).toBe(true);
    // $15 per rung: 300 DOGE at 0.05 and 150 DOGE at 0.1.
    expect(placedOrders(ex)).toMatchObject([
      { price: 0.05, amount: 0.3 },
      { price: 0.1, amount: 0.15 },
    ]);
  });

  it.each(['$215', '50%bal'])('floors MEXC rung shares using the converted native step: %s', async (size) => {
    const ex = makeExchange();
    ex.name = 'mexc';
    Object.assign(ex.store!.markets![0], { contractSize: 0.01, precision: { amount: 0.03, price: 0.01 } });
    ex.store!.tickers![0].last = 100;
    ex.store!.balance = { free: 430, total: 430, used: 0, upnl: 0 };
    const store = new MemoryPreprocessStore();
    store.setBudget(215);

    const result = await cmd.execute(
      ctx(['scale', 'buy', size, 'into', '2', 'from', '100', 'to', '100'], ex, 'BTCUSDT', store),
    );

    expect(result.success).toBe(true);
    expect(placedOrders(ex)).toMatchObject([{ amount: 105, price: 100 }, { amount: 105, price: 100 }]);
    expect(store.getBudgetSpent()).toBe(210);
    expect(store.getBudgetSpent()).toBeLessThanOrEqual(215);
  });

  it('spaces prices evenly between from and to', async () => {
    const ex = makeExchange();
    // Round numbers: from 49000 to 50000 across 5 orders → step 250.
    await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    const prices = placedOrders(ex)
      .map((o) => o.price)
      .sort((a, b) => (a ?? 0) - (b ?? 0));
    expect(prices).toEqual([49000, 49250, 49500, 49750, 50000]);
  });

  it('handles relative price forms via processPrice', async () => {
    const ex = makeExchange();
    // From -2% to -1% (anchored to 50000) → from 49000 to 49500 across 6 → step 100.
    await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '6', 'from', '-2%', 'to', '-1%'], ex));
    const prices = placedOrders(ex)
      .map((o) => o.price)
      .sort((a, b) => (a ?? 0) - (b ?? 0));
    expect(prices).toEqual([49000, 49100, 49200, 49300, 49400, 49500]);
  });

  it('orders to/from in either direction — endpoints are min/max regardless', async () => {
    const ex = makeExchange();
    // from 50000 to 49000 (descending) — same orders should land.
    await cmd.execute(ctx(['scale', 'sell', '$1000', 'into', '5', 'from', '50000', 'to', '49000'], ex));
    const prices = placedOrders(ex)
      .map((o) => o.price)
      .sort((a, b) => (a ?? 0) - (b ?? 0));
    expect(prices).toEqual([49000, 49250, 49500, 49750, 50000]);
  });

  it('places sells with side=Sell', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'sell', '$1000', 'into', '3', 'from', '50000', 'to', '51000'], ex));
    expect(placedOrders(ex).every((o) => o.side === OrderSide.Sell)).toBe(true);
  });

  it('places limit orders with PostOnly by default', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '3', 'from', '49000', 'to', '50000'], ex));
    expect(placedOrders(ex).every((o) => o.type === OrderType.Limit)).toBe(true);
    expect(placedOrders(ex).every((o) => o.timeInForce === OrderTimeInForce.PostOnly)).toBe(true);
  });

  it('"taker" flag drops PostOnly so orders can cross', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '3', 'from', '49000', 'to', '50000', 'taker'], ex));
    expect(placedOrders(ex).every((o) => o.timeInForce === undefined)).toBe(true);
  });

  it('"reduce" flag sets reduceOnly=true on every slice', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'sell', '$1000', 'into', '3', 'from', '50000', 'to', '51000', 'reduce'], ex));
    expect(placedOrders(ex).every((o) => o.reduceOnly === true)).toBe(true);
  });

  it('handles trailing instrument scope', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '$300', 'into', '3', 'from', '2900', 'to', '3000', 'ETHUSDT'], ex));
    const orders = placedOrders(ex);
    expect(orders.every((o) => o.symbol === 'ETHUSDT')).toBe(true);
    // $100 per rung at 2900–3000 is about 0.034 ETH, rounded to the 0.01 lot step.
    expect(orders.every((o) => o.amount === 0.03)).toBe(true);
  });
});

describe('ScaleCommand — boundary cases', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it('count = 2 is the realistic boundary — from/to land cleanly', async () => {
    // count = 2 → priceIncrement = (50000 - 49000) / 1 = 1000.
    // Two orders at 49000 and 50000.
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '$200', 'into', '2', 'from', '49000', 'to', '50000'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(2);
    const prices = orders.map((o) => o.price).sort((a, b) => (a ?? 0) - (b ?? 0));
    expect(prices).toEqual([49000, 50000]);
  });

  it('rejects bare-number size up front (regex enforces $ prefix)', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['scale', 'buy', '1000', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(r.success).toBe(false);
  });

  it('sizes a balance percentage at the rung prices', async () => {
    // 50% of $4800 free at 1x = $2400, so $1200 per rung.
    const ex = makeExchange();
    ex.store!.tickers![0].last = 82_000;
    ex.store!.balance = { used: 0, free: 4800, total: 4800, upnl: 0 } as never;
    await cmd.execute(ctx(['scale', 'buy', '50%', 'into', '2', 'from', '40000', 'to', '80000'], ex));
    expect(placedOrders(ex)).toMatchObject([
      { price: 40_000, amount: 0.03 },
      { price: 80_000, amount: 0.015 },
    ]);
  });

  it('percent-of-position exit: 50% reduce scales out', async () => {
    // 50% of a 1 BTC position = 0.5 BTC. /5 = 0.1/slice at every price.
    // The reduce flag flips the percent-default to position scope.
    const ex = makeExchange();
    ex.store!.positions = [
      {
        id: 'p1',
        symbol: 'BTCUSDT',
        side: 'long',
        contracts: 1,
        entryPrice: 50000,
        notional: 50000,
        leverage: 1,
        unrealizedPnl: 0,
        liquidationPrice: 0,
      } as never,
    ];
    await cmd.execute(ctx(['scale', 'sell', '50%', 'into', '5', 'from', '40000', 'to', '80000', 'reduce'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(5);
    expect(orders.every((o) => o.amount === 0.1)).toBe(true);
    expect(orders.every((o) => o.reduceOnly === true)).toBe(true);
  });

  it('explicit %bal / %pos suffixes override the entry/exit default', async () => {
    const ex = makeExchange();
    ex.store!.balance = { used: 0, free: 1000, total: 1000, upnl: 0 } as never;
    await cmd.execute(ctx(['scale', 'buy', '50%bal', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(placedOrders(ex).every((o) => o.amount === 0.002)).toBe(true);
  });

  it('1000$ suffix size form is accepted by the validator', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '1000$', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    expect(placedOrders(ex)).toHaveLength(5);
  });
});

describe('ScaleCommand — multi-order single placeOrders call', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it('issues exactly one placeOrders call (batched)', async () => {
    const ex = makeExchange();
    await cmd.execute(ctx(['scale', 'buy', '$1000', 'into', '10', 'from', '49000', 'to', '50000'], ex));
    expect(ex.placeOrders).toHaveBeenCalledTimes(1);
    const call = (ex.placeOrders as ReturnType<typeof vi.fn>).mock.calls[0][0];
    expect(call).toHaveLength(10);
  });
});

// The same rows as `sdk-rs/algos/exec/tests/order_tools.rs`.
describe('ScaleCommand — scaled orders never add up to more than the size entered', () => {
  const rows = async (command: string, positions: unknown[] = []) => {
    const ex = makeExchange();
    ex.store!.positions = positions as never;
    await new ScaleCommand().execute(ctx(command.split(' '), ex));
    return placedOrders(ex).map((order) => order.amount);
  };

  it('splits 11 steps over 3 rows without rounding a row up', async () => {
    expect(await rows('scale buy $550 into 3 from 49000 to 51000')).toEqual([0.003, 0.003, 0.003]);
  });
});

describe('ScaleCommand — suffix-USD size regression', () => {
  let cmd: ScaleCommand;
  beforeEach(() => {
    cmd = new ScaleCommand();
  });

  it('e2e: `scale buy 1000$ into 5 from 49000 to 50000` with a base="1000" market still scales BTCUSDT', async () => {
    const ex = makeExchange();
    ex.store!.markets = [
      ...(ex.store!.markets ?? []),
      { id: '1000USDT', symbol: '1000USDT', base: '1000', quote: 'USDT', precision: { amount: 1, price: 0.0001 } } as never,
    ];
    ex.store!.tickers = [...(ex.store!.tickers ?? []), { symbol: '1000USDT', last: 0.5 } as never];
    await cmd.execute(ctx(['scale', 'buy', '1000$', 'into', '5', 'from', '49000', 'to', '50000'], ex));
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(5);
    expect(orders.every((o) => o.symbol === 'BTCUSDT')).toBe(true);
    // $200 per rung at 49000–50000 is about 0.004 BTC at the 0.001 lot step.
    expect(orders.every((o) => o.amount === 0.004)).toBe(true);
  });

  describe('fatfinger', () => {
    it('rejects when per-leg size exceeds the limit', async () => {
      const ex = makeExchange();
      const store = new MemoryPreprocessStore();
      // 5 legs of 0.004 BTC each. Limit at 0.001 → blocked.
      store.setFatfinger('BTCUSDT', 0.001);
      const r = await new ScaleCommand().execute(
        ctx(['scale', 'buy', '1000$', 'into', '5', 'from', '49000', 'to', '50000'], ex, 'BTCUSDT', store),
      );
      expect(r.success).toBe(false);
      expect(r.error).toMatch(/fatfinger/);
      expect(ex.placeOrders).not.toHaveBeenCalled();
    });

    it('allows when per-leg size is at or below the limit (per-leg, not aggregate)', async () => {
      const ex = makeExchange();
      const store = new MemoryPreprocessStore();
      // 5 legs of 0.004 BTC each. Aggregate is 0.02. Limit at 0.005 →
      // each leg is fine, even though the total exceeds the limit.
      // Matches ichibot: fatfinger is per-individual-order.
      store.setFatfinger('BTCUSDT', 0.005);
      const r = await new ScaleCommand().execute(
        ctx(['scale', 'buy', '1000$', 'into', '5', 'from', '49000', 'to', '50000'], ex, 'BTCUSDT', store),
      );
      expect(r.success).toBe(true);
    });

    it('skips fatfinger on reduce-only scales', async () => {
      const ex = makeExchange();
      ex.store!.positions = [{ symbol: 'BTCUSDT', side: 'long', contracts: 1, entryPrice: 50_000 } as never];
      const store = new MemoryPreprocessStore();
      store.setFatfinger('BTCUSDT', 0.001);
      const r = await new ScaleCommand().execute(
        ctx(['scale', 'sell', '50%pos', 'into', '5', 'from', '50500', 'to', '51000', 'reduce'], ex, 'BTCUSDT', store),
      );
      expect(r.success).toBe(true);
    });
  });

  describe('result.data.orderIds — capture support', () => {
    it('returns every placed leg ID via data.orderIds', async () => {
      const ex = makeExchange();
      (ex.placeOrders as ReturnType<typeof vi.fn>).mockResolvedValue(['sl1', 'sl2', 'sl3', 'sl4', 'sl5']);
      const r = await new ScaleCommand().execute(
        ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex),
      );
      expect(r.success).toBe(true);
      expect(r.data?.orderIds).toEqual(['sl1', 'sl2', 'sl3', 'sl4', 'sl5']);
    });

    it('coerces null/undefined placeOrders return to []', async () => {
      const ex = makeExchange();
      (ex.placeOrders as ReturnType<typeof vi.fn>).mockResolvedValue(undefined);
      const r = await new ScaleCommand().execute(
        ctx(['scale', 'buy', '$1000', 'into', '5', 'from', '49000', 'to', '50000'], ex),
      );
      expect(r.success).toBe(true);
      expect(r.data?.orderIds).toEqual([]);
    });
  });
});

// TSBUG-106: aggregate budget gates exposure-increasing ladders.
describe('ScaleCommand — budget', () => {
  it('blocks a ladder that exceeds the cap (and places nothing)', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(500); // $1000 ladder > $500 cap
    const cmd = new ScaleCommand();
    const r = await cmd.execute(
      ctx(['scale', 'buy', '$1000', 'into', '10', 'from', '50000', 'to', '48500'], ex, 'BTCUSDT', store),
    );
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/budget/i);
    expect(ex.placeOrders).not.toHaveBeenCalled();
  });

  it('charges the whole ladder once when within the cap', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(2000);
    const cmd = new ScaleCommand();
    const r = await cmd.execute(
      ctx(['scale', 'buy', '$1000', 'into', '10', 'from', '50000', 'to', '48500'], ex, 'BTCUSDT', store),
    );
    expect(r.success).toBe(true);
    // Each $100 share floors to .002 BTC. Charge the submitted rung prices,
    // whose combined notional is $985 rather than $1000 at the last price.
    expect(placedOrders(ex).every((order) => order.amount === 0.002)).toBe(true);
    expect(store.getBudgetSpent()).toBeCloseTo(985, 6);
    const placedNotional = placedOrders(ex).reduce((sum, order) => sum + order.amount * order.price!, 0);
    expect(store.getBudgetSpent()).toBeCloseTo(placedNotional, 6);
  });
});

describe.each(['hyperliquid', 'hyperliquidspot', 'binance'])('ScaleCommand — round down shares on %s', (venue) => {
  it('retains exact fractional-lot multiples without dropping a lot', async () => {
    const ex = makeExchange();
    ex.name = venue;
    Object.assign(ex.store!.markets![0], { isSpot: true, precision: { amount: 0.1, price: 0.01 } });
    ex.store!.tickers![0].last = 100;
    const result = await new ScaleCommand().execute(
      ctx(['scale', 'buy', '$90', 'into', '3', 'from', '100', 'to', '100'], ex),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex).map((o) => o.amount)).toEqual([0.3, 0.3, 0.3]);
  });

  it.each([false, true])('floors each share in native contract units (inverse=%s)', async (inverse) => {
    const ex = makeExchange();
    ex.name = venue;
    Object.assign(ex.store!.markets![0], {
      isSpot: false,
      isInverse: inverse,
      contractSize: inverse ? 100 : 10,
      precision: { amount: inverse ? 1 : 0.1, price: 0.01 },
    });
    ex.store!.tickers![0].last = 100;
    const result = await new ScaleCommand().execute(
      ctx(['scale', 'buy', '$510', 'into', '3', 'from', '100', 'to', '100'], ex),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex).map((o) => o.amount)).toEqual(inverse ? [1, 1, 1] : [0.1, 0.1, 0.1]);
    const notional = placedOrders(ex).reduce((sum, o) => sum + o.amount * (inverse ? 100 : 10 * o.price!), 0);
    expect(notional).toBe(300);
  });

  it.each(['buy', 'sell'])('refuses sub-lot dollar and balance shares for %s before placement', async (side) => {
    for (const size of ['$210', '21%bal']) {
      const ex = makeExchange();
      ex.name = venue;
      Object.assign(ex.store!.markets![0], { isSpot: true, precision: { amount: 1, price: 0.01 } });
      ex.store!.tickers![0].last = 100;
      ex.store!.balance = { free: 1000, total: 1000, used: 0, upnl: 0 };
      const store = new MemoryPreprocessStore();
      store.setBudget(1000);
      const result = await executeCommand(
        `scale ${side} ${size} into 3 from 100 to 100`,
        'BTCUSDT',
        undefined,
        ex,
        new WorkerPlatformAdapter(ex),
        undefined,
        store,
      );
      expect(result.success).toBe(false);
      expect(result.error).toMatch(/lot step/);
      expect(ex.placeOrders).not.toHaveBeenCalled();
      expect(store.getBudgetSpent()).toBe(0);
    }
  });

  it.each(['$510', '51%bal'])('floors each %s share without exceeding the requested notional', async (size) => {
    const ex = makeExchange();
    ex.name = venue;
    Object.assign(ex.store!.markets![0], { isSpot: true, precision: { amount: 1, price: 0.01 } });
    ex.store!.tickers![0].last = 100;
    ex.store!.balance = { free: 1000, total: 1000, used: 0, upnl: 0 };
    const result = await new ScaleCommand().execute(
      ctx(['scale', 'buy', size, 'into', '3', 'from', '100', 'to', '100'], ex),
    );
    expect(result.success).toBe(true);
    const orders = placedOrders(ex);
    expect(orders).toHaveLength(3);
    expect(orders.map((o) => o.amount)).toEqual([1, 1, 1]);
    expect(orders.reduce((sum, o) => sum + o.amount * o.price!, 0)).toBeLessThanOrEqual(510);
  });
});

describe.each(['buy', 'sell'])('ScaleCommand — submitted-price budget for %s', (side) => {
  it('refuses a $600 ladder under a $500 cap before writing', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(500);
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$600', 'into', '2', 'from', '60000', 'to', '60000'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(false);
    expect(result.error).toMatch(/budget/);
    expect(ex.placeOrders).not.toHaveBeenCalled();
    expect(store.getBudgetSpent()).toBe(0);
  });

  it('charges accepted higher-price rungs at $600, retaining the preflight amount', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(1000);
    vi.mocked(ex.placeOrders!).mockImplementationOnce(async () => {
      ex.store!.tickers![0].last = 1;
      return ['first-rung', 'second-rung'];
    });
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$600', 'into', '2', 'from', '60000', 'to', '60000'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex)).toMatchObject([
      { amount: 0.005, price: 60000 },
      { amount: 0.005, price: 60000 },
    ]);
    expect(store.getBudgetSpent()).toBe(600);
  });

  it('allows a lower-price $400 ladder under a $400 cap', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(400);
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$400', 'into', '2', 'from', '40000', 'to', '40000'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(true);
    expect(store.getBudgetSpent()).toBe(400);
  });

  it('prices unequal rungs separately in the combined cap including prior spend', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(1300);
    store.addBudgetSpent(200);
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$1200', 'into', '2', 'from', '60000', 'to', '120000'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(false);
    expect(result.error).toMatch(/budget/);
    expect(ex.placeOrders).not.toHaveBeenCalled();
    expect(store.getBudgetSpent()).toBe(200);
  });

  it('charges unequal tick-rounded rungs in native linear contracts', async () => {
    const ex = makeExchange();
    Object.assign(ex.store!.markets![0], { contractSize: 0.01, precision: { amount: 0.1, price: 1000 } });
    const store = new MemoryPreprocessStore();
    store.setBudget(1200);
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$1200', 'into', '2', 'from', '59600', 'to', '119600'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex)).toMatchObject([
      { amount: 1, price: 60000 },
      { amount: 0.5, price: 120000 },
    ]);
    expect(store.getBudgetSpent()).toBe(1200);
  });

  it('keeps inverse USD face value independent of rung prices', async () => {
    const ex = makeExchange();
    Object.assign(ex.store!.markets![0], { isInverse: true, contractSize: 100, precision: { amount: 1, price: 0.01 } });
    const store = new MemoryPreprocessStore();
    store.setBudget(600);
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$600', 'into', '2', 'from', '60000', 'to', '120000'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex).map((order) => order.amount)).toEqual([3, 3]);
    expect(store.getBudgetSpent()).toBe(600);
  });

  it('excludes reduce-only rungs from the cap and charge', async () => {
    const ex = makeExchange();
    const store = new MemoryPreprocessStore();
    store.setBudget(1);
    const result = await new ScaleCommand().execute(
      ctx(['scale', side, '$600', 'into', '2', 'from', '60000', 'to', '60000', 'reduce'], ex, 'BTCUSDT', store),
    );
    expect(result.success).toBe(true);
    expect(placedOrders(ex)).toHaveLength(2);
    expect(store.getBudgetSpent()).toBe(0);
  });
});

// TEAL-1534: the rungs of one reduce ladder share the position.
it.each([
  ['$500', '5', [0.002, 0.002, 0.002, 0.002, 0.002], 0],
  ['$600', '4', [0.003, 0.003, 0.003, 0.001], 1],
  ['$750', '5', [0.003, 0.003, 0.003, 0.001], 2],
])('a reduce ladder of %s in %s goes as %j', async (size, count, sizes, said) => {
  const ex = makeExchange();
  ex.name = 'hyperliquid';
  ex.store!.positions = [{ id: 'p', symbol: 'BTCUSDT', side: 'long', contracts: 0.01, notional: 500 }] as never;
  const context = ctx(['scale', 'sell', size, 'into', count, 'from', '50000', 'to', '50000.04', 'reduce'], ex);
  expect((await new ScaleCommand().execute(context)).success).toBe(true);
  expect(placedOrders(ex).map(({ amount }) => amount)).toEqual(sizes);
  const { printWarning } = context.adapter as unknown as Record<string, ReturnType<typeof vi.fn>>;
  expect(printWarning.mock.calls.filter(([text]) => String(text).includes('of this batch'))).toHaveLength(said);
});
