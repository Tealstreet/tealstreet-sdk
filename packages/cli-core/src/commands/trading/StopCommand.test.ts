import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { StopCommand } from './StopCommand';
import { setCliEnforcedRiskHost } from '../../order/enforcedRisk/host';
import { MemoryPreprocessStore } from '../../preprocess/memoryStore';
import type { CommandContext } from '../Command';
import {
  OrderSide,
  OrderType,
  PositionSide,
  MarginType,
  PositionMode,
  type Position,
} from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../../types';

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
  };
}

function makeExchange(positions: Position[] = []): ExchangeLike {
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
        { symbol: 'BTCUSDT', last: 50_000, mark: 50_000 },
        { symbol: 'ETHUSDT', last: 3_000, mark: 3_000 },
      ],
      orders: [],
      positions,
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn().mockResolvedValue(['order-1']),
  } as unknown as ExchangeLike;
}

function ctx(args: string[], exchange: ExchangeLike, symbol = 'BTCUSDT'): CommandContext {
  return {
    raw: args.join(' '),
    args: { _: args },
    symbol,
    accountName: 'a',
    exchange,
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

function lastOrder(ex: ExchangeLike) {
  const calls = (ex.placeOrder as ReturnType<typeof vi.fn>).mock.calls;
  return calls[calls.length - 1][0];
}

function nthOrder(ex: ExchangeLike, n: number) {
  const calls = (ex.placeOrder as ReturnType<typeof vi.fn>).mock.calls;
  return calls[n][0];
}

describe('StopCommand — preconditions', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('errors when not connected', async () => {
    const r = await cmd.execute(ctx(['stop', 'at', '49000'], null as unknown as ExchangeLike));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/Not connected/);
  });

  it("errors when exchange doesn't support placeOrder", async () => {
    const ex = makeExchange([pos()]);
    delete (ex as unknown as { placeOrder?: unknown }).placeOrder;
    const r = await cmd.execute(ctx(['stop', 'at', '49000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/does not support/);
  });

  it('errors when there is no position to stop', async () => {
    const ex = makeExchange();
    const r = await cmd.execute(ctx(['stop', 'at', '49000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/No position/);
  });

  it('errors when ticker price is unavailable', async () => {
    const ex = makeExchange([pos()]);
    ex.store!.tickers = [];
    const r = await cmd.execute(ctx(['stop', 'at', '49000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/Current price is not available/);
  });

  /**
   * The message used to be the bare string "Not implemented", which reads as
   * "this command does not exist yet" rather than "I could not find a price in
   * what you typed" -- so it must name the expected form. Reported from Discord
   * 2026-09-29 by a user who could not set a stop at all.
   */
  it('names the expected form when there is no price in the command', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', 'forty', 'nine'], ex));
    expect(r.success).toBe(false);
    expect(r.error).not.toBe('Not implemented');
    expect(r.error).toMatch(/could not find a trigger price/);
    // Echoes what they typed and shows a form that works.
    expect(r.error).toContain('stop forty nine');
    expect(r.error).toContain('stop 18500');
  });
});

/**
 * `looksLikePrice` accepted `1%` but not `0.1%`, because the percent branch was
 * a separate `\d+%` alternative with no decimal part. `stop at 0.1%` is this
 * command's own first documented example, and it threw
 * "Price 0.1% does not look like a price". A fractional percent is the normal
 * case for a tight stop.
 */
describe('StopCommand — fractional percentages', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  const placed = (ex: ExchangeLike) => (ex.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];

  it("accepts the command's own first documented example", async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', 'at', '0.1%'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({ triggerPrice: 50_050 });
  });

  it('accepts a fractional percent below the mark, as a real stop loss', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', '-0.25%'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({ type: OrderType.StopLoss, triggerPrice: 49_875 });
  });

  // Widening the regex must not make it accept words. `processPrice` throws
  // here rather than returning a failed result; the executor catches it and
  // shows the message, so the user still learns what was wrong.
  it('still rejects something that is not a price', async () => {
    const ex = makeExchange([pos()]);
    await expect(cmd.execute(ctx(['stop', 'at', 'forty'], ex))).rejects.toThrow(/does not look like a price/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });
});

/**
 * `at` is optional. Every documented example carried it, so a bare trigger
 * price -- the obvious thing to type -- fell through to the catch-all error.
 * A bare number can never be a size, because `looksLikeSize` requires a `$`,
 * so there is no ambiguity to resolve.
 */
describe('StopCommand — `at` is optional', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  const placed = (ex: ExchangeLike) => (ex.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];

  it('accepts a bare trigger price', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', '49000'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({
      symbol: 'BTCUSDT',
      side: OrderSide.Sell,
      type: OrderType.StopLoss,
      triggerPrice: 49_000,
      reduceOnly: true,
    });
  });

  it('places the identical order with or without `at`', async () => {
    const bare = makeExchange([pos()]);
    await cmd.execute(ctx(['stop', '49000'], bare));
    const withAt = makeExchange([pos()]);
    await cmd.execute(ctx(['stop', 'at', '49000'], withAt));
    expect(placed(bare)).toEqual(placed(withAt));
  });

  it('accepts a bare price after an explicit side', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', 'sell', '49000'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({ side: OrderSide.Sell, triggerPrice: 49_000 });
  });

  it('accepts a bare price after a size, without mistaking the size for it', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', '$500', '49000'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({ triggerPrice: 49_000 });
    expect(placed(ex).amount).toBeGreaterThan(0);
  });

  it('still reads a relative price and a symbol override without `at`', async () => {
    const ex = makeExchange([pos({ symbol: 'ETHUSDT' })]);
    const r = await cmd.execute(ctx(['stop', '-1%', 'ETHUSDT'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({ symbol: 'ETHUSDT', triggerPrice: 2_970 });
  });

  // The trigger keyword still separates trigger from limit with no `at`.
  it('supports a limit stop without `at`', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['stop', '49000', 'trigger', '49100'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({ price: 49_000, triggerPrice: 49_100 });
  });
});

describe('StopCommand — a stop sell on a spot market', () => {
  const spot = (name: string) => {
    const exchange = makeExchange();
    (exchange as { name: string }).name = name;
    exchange.store!.markets = exchange.store!.markets!.map((market) => ({ ...market, isSpot: true }));
    return exchange;
  };

  const refusal = (example: string, symbol = 'BTCUSDT') =>
    `stop: ${symbol} is a spot market, so a stop sell needs a size, e.g. \`${example}\`; nothing was placed`;

  it.each(['bybitspot', 'binancespot', 'kucoinspot', 'hyperliquidspot', 'hyperliquid'])(
    'asks for a size on %s, and sends nothing',
    async (name) => {
      const ex = spot(name);
      const r = await new StopCommand().execute(ctx(['stop', 'sell', 'at', '49000'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe(refusal('stop sell $500 at 49000'));
      expect(ex.placeOrder).not.toHaveBeenCalled();
    },
  );

  // Copied as it stands, the example must be the order the trader asked for, on their market.
  it.each([
    ['stop 49000', 'stop sell $500 at 49000', 'BTCUSDT', OrderType.StopLoss],
    ['stop sell at 1%', 'stop sell $500 at 1%', 'BTCUSDT', OrderType.TakeProfit],
    [
      'stop sell at 48900 trigger 49000',
      'stop sell $500 at 48900 trigger 49000',
      'BTCUSDT',
      OrderType.StopLoss,
    ],
    ['stop sell at 2900 ETHUSDT', 'stop sell $500 at 2900 ETHUSDT', 'ETHUSDT', OrderType.StopLoss],
  ])('suggests %s with a size', async (typed, example, symbol, type) => {
    const ex = spot('bybitspot');
    ex.store!.positions = [pos()];
    const r = await new StopCommand().execute(ctx(typed.split(' '), ex));
    expect(r.error).toBe(refusal(example, symbol));
    expect(ex.placeOrder).not.toHaveBeenCalled();
    expect((await new StopCommand().execute(ctx(example.split(' '), ex))).success).toBe(true);
    expect(lastOrder(ex)).toMatchObject({ symbol, side: OrderSide.Sell, type });
  });

  it.each(['bybitspot', 'kucoinspot', 'hyperliquidspot'])('never sends a stop buy without a size on %s', async (name) => {
    const ex = spot(name);
    const run = async () => {
      const r = await new StopCommand().execute(ctx(['stop', 'buy', 'at', '51000'], ex));
      if (!r.success) throw new Error(r.error);
    };
    await expect(run()).rejects.toThrow(/does not support Full|is a spot market/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('still sends one with a size', async () => {
    const ex = spot('bybitspot');
    const r = await new StopCommand().execute(ctx(['stop', 'sell', '$500', 'at', '49000'], ex));
    expect(r.success).toBe(true);
    expect(lastOrder(ex)).toMatchObject({ side: OrderSide.Sell, type: OrderType.StopLoss });
    expect(lastOrder(ex).amount).toBeGreaterThan(0);
  });

  it('rounds a stop buy down like any other buy, and a protective one to the nearest step', async () => {
    const sized = async (ex: ExchangeLike) => {
      await new StopCommand().execute(ctx(['stop', 'buy', '$78', 'at', '51000'], ex));
      return lastOrder(ex).amount;
    };
    // A little over one and a half steps.
    expect(await sized(spot('bybitspot'))).toBe(0.001);
    expect(await sized(makeExchange([pos({ side: PositionSide.Short })]))).toBe(0.002);
  });

  it('still covers the whole position on a perp', async () => {
    const ex = makeExchange([pos()]);
    await new StopCommand().execute(ctx(['stop', 'sell', 'at', '49000'], ex));
    expect(lastOrder(ex).amount).toBe(0);
  });
});

describe('StopCommand — market stops on a single position', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('absolute price below mark on a long → StopLoss', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long, contracts: 1 })]);
    await cmd.execute(ctx(['stop', 'at', '49000'], ex));
    const order = lastOrder(ex);
    expect(order.symbol).toBe('BTCUSDT');
    expect(order.side).toBe(OrderSide.Sell); // long → sell to exit
    expect(order.type).toBe(OrderType.StopLoss);
    expect(order.reduceOnly).toBe(true);
    expect(order.price).toBe(49000);
    expect(order.triggerPrice).toBe(49000); // market stop: limit == trigger
    expect(order.amount).toBe(0); // unsized → use position
  });

  it('absolute price above mark on a long → TakeProfit', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', 'at', '52000'], ex));
    expect(lastOrder(ex).type).toBe(OrderType.TakeProfit);
  });

  it('absolute price above mark on a short → StopLoss', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Short, contracts: 0.5 })]);
    await cmd.execute(ctx(['stop', 'at', '52000'], ex));
    const order = lastOrder(ex);
    expect(order.side).toBe(OrderSide.Buy); // short → buy to exit
    expect(order.type).toBe(OrderType.StopLoss);
  });

  it('absolute price below mark on a short → TakeProfit', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Short })]);
    await cmd.execute(ctx(['stop', 'at', '48000'], ex));
    expect(lastOrder(ex).type).toBe(OrderType.TakeProfit);
  });

  it('relative price (-100) becomes absolute via processPrice', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', 'at', '-100'], ex));
    expect(lastOrder(ex).price).toBe(49900); // 50000 - 100
  });

  it('percent (-2%) becomes absolute via processPrice', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', 'at', '-2%'], ex));
    expect(lastOrder(ex).price).toBe(49000); // 50000 - 2%
  });

  it('explicit symbol scoping picks the named instrument', async () => {
    const ex = makeExchange([pos({ symbol: 'ETHUSDT', side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', 'at', '2900', 'ETHUSDT'], ex));
    const order = lastOrder(ex);
    expect(order.symbol).toBe('ETHUSDT');
    expect(order.price).toBe(2900);
  });
});

describe('StopCommand — sized stops (partial)', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('"$500 at 1%" places a sized stop at +1%', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', '$500', 'at', '1%'], ex));
    const order = lastOrder(ex);
    expect(order.price).toBe(50500); // +1%
    // $500 / 50500 rounds to 0.01 at the 0.001 lot step.
    expect(order.amount).toBe(0.01);
  });

  it('sizes USD at the stop price, not the trigger or last price', async () => {
    const ex = makeExchange([pos()]);
    ex.store!.tickers![0].last = 80_000;
    ex.store!.tickers![0].mark = 80_000;

    const result = await cmd.execute(ctx(['stop', '600$', 'at', '60000', 'trigger', '65000'], ex));

    expect(result.success).toBe(true);
    expect(lastOrder(ex)).toMatchObject({ price: 60_000, triggerPrice: 65_000, amount: 0.01 });
  });

  it.each(['$27', '0$'])('refuses explicit %s that rounds to zero instead of placing a Full stop', async (size) => {
    const ex = makeExchange([pos()]);
    ex.name = 'bybit';

    const result = await cmd.execute(ctx(['stop', size, 'at', '60000'], ex));

    expect(result.success).toBe(false);
    expect(result.error).toMatch(/size.*lot step.*stop not placed/i);
    expect(ex.placeOrder).not.toHaveBeenCalled();

    const full = await cmd.execute(ctx(['stop', 'at', '60000'], ex));
    expect(full.success).toBe(true);
    expect(lastOrder(ex).amount).toBe(0);
  });

  it('sizes a USD stop at its tick-rounded limit price', async () => {
    const ex = makeExchange([pos({ symbol: 'MEMEUSDT', contracts: 100_000 })]);
    Object.assign(ex.store!.markets![0], { id: 'MEMEUSDT', symbol: 'MEMEUSDT', base: 'MEME', precision: { amount: 1, price: 0.001 } });
    Object.assign(ex.store!.tickers![0], { symbol: 'MEMEUSDT', last: 0.002, mark: 0.002 });

    const result = await cmd.execute(ctx(['stop', '$20', 'at', '0.0015', 'trigger', '0.003'], ex, 'MEMEUSDT'));

    expect(result.success).toBe(true);
    expect(lastOrder(ex)).toMatchObject({ price: 0.002, triggerPrice: 0.003, amount: 10_000 });
  });

  it.each(['$27', '0$'])('refuses explicit %s that rounds to zero instead of placing a Full stop', async (size) => {
    const ex = makeExchange([pos()]);
    ex.name = 'bybit';

    const result = await cmd.execute(ctx(['stop', size, 'at', '60000'], ex));

    expect(result.success).toBe(false);
    expect(result.error).toMatch(/size.*lot step.*stop not placed/i);
    expect(ex.placeOrder).not.toHaveBeenCalled();

    const full = await cmd.execute(ctx(['stop', 'at', '60000'], ex));
    expect(full.success).toBe(true);
    expect(lastOrder(ex).amount).toBe(0);
  });

  it('sizes a USD stop at its tick-rounded limit price', async () => {
    const ex = makeExchange([pos({ symbol: 'MEMEUSDT', contracts: 100_000 })]);
    Object.assign(ex.store!.markets![0], { id: 'MEMEUSDT', symbol: 'MEMEUSDT', base: 'MEME', precision: { amount: 1, price: 0.001 } });
    Object.assign(ex.store!.tickers![0], { symbol: 'MEMEUSDT', last: 0.002, mark: 0.002 });

    const result = await cmd.execute(ctx(['stop', '$20', 'at', '0.0015', 'trigger', '0.003'], ex, 'MEMEUSDT'));

    expect(result.success).toBe(true);
    expect(lastOrder(ex)).toMatchObject({ price: 0.002, triggerPrice: 0.003, amount: 10_000 });
  });

  it('"500$ at -1%" suffix form also resolves', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', '500$', 'at', '-1%'], ex));
    expect(lastOrder(ex).amount).toBe(0.01);
  });
});

describe('StopCommand — hedge mode disambiguation', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('errors when both sides are open and no buy/sell specified', async () => {
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    const r = await cmd.execute(ctx(['stop', 'at', '49000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/More than one position/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('"stop buy at <p>" targets the short position', async () => {
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    await cmd.execute(ctx(['stop', 'buy', 'at', '52000'], ex));
    const order = lastOrder(ex);
    // 'buy' side means we're closing the SHORT position (short → buy to exit).
    expect(order.side).toBe(OrderSide.Buy);
  });

  it('"stop sell at <p>" targets the long position', async () => {
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    await cmd.execute(ctx(['stop', 'sell', 'at', '49000'], ex));
    expect(lastOrder(ex).side).toBe(OrderSide.Sell);
  });

  it('"stop sell $500 at -1%" — sized hedge stop on the long', async () => {
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    await cmd.execute(ctx(['stop', 'sell', '$500', 'at', '-1%'], ex));
    const order = lastOrder(ex);
    expect(order.side).toBe(OrderSide.Sell);
    expect(order.amount).toBe(0.01);
    expect(order.price).toBe(49500);
  });
});

describe('StopCommand — Phase 3: limit stops via `trigger <abs>`', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('"trigger <abs>" makes `at` the limit price and trigger the trigger', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    // Long, mark=50000. `at -100` → limit = 49900. `trigger 49500` →
    // trigger fires when price <= 49500 (below mark = stop loss).
    await cmd.execute(ctx(['stop', 'at', '-100', 'trigger', '49500'], ex));
    const order = lastOrder(ex);
    expect(order.price).toBe(49900); // limit
    expect(order.triggerPrice).toBe(49500); // trigger (absolute)
    expect(order.type).toBe(OrderType.StopLoss); // trigger < mark
  });

  it('TP/SL classification uses trigger, not limit', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    // limit price below mark, but trigger ABOVE mark → TakeProfit
    await cmd.execute(ctx(['stop', 'at', '49500', 'trigger', '52000'], ex));
    expect(lastOrder(ex).type).toBe(OrderType.TakeProfit);
  });

  it('errors when `trigger` has no argument', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    const r = await cmd.execute(ctx(['stop', 'at', '49000', 'trigger'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/trigger: missing/);
  });

  it.each([
    ['abc', /must be an absolute positive price/],
    ['-1000', /must be an absolute positive price/],
    ['0', /must be an absolute positive price/],
  ])('rejects malformed trigger value "%s"', async (badArg, pattern) => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    const r = await cmd.execute(ctx(['stop', 'at', '49000', 'trigger', badArg], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(pattern);
  });

  it('locks in: trigger is absolute-only — relative forms are NOT applied to it', async () => {
    // The trigger arg is parseFloat'd directly, not through processPrice.
    // `+100` looks like a number in some parsers, but parseFloat('+100')
    // returns 100 — accepted as absolute. Verify that path doesn't
    // accidentally re-anchor against current price.
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', 'at', '49000', 'trigger', '+100'], ex));
    expect(lastOrder(ex).triggerPrice).toBe(100); // absolute, NOT 50100
  });

  it('sized trigger stop carries amount through', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    await cmd.execute(ctx(['stop', '$500', 'at', '-1%', 'trigger', '49000'], ex));
    const order = lastOrder(ex);
    expect(order.amount).toBe(0.01);
    expect(order.price).toBe(49500);
    expect(order.triggerPrice).toBe(49000);
  });

  it('sizes a limit stop with no typed size to the position it closes', async () => {
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    await cmd.execute(ctx(['stop', 'sell', 'at', '48900', 'trigger', '49000'], ex));
    expect(lastOrder(ex)).toMatchObject({ side: OrderSide.Sell, amount: 1, price: 48_900, triggerPrice: 49_000 });
    await cmd.execute(ctx(['stop', 'buy', 'at', '51100', 'trigger', '51000'], ex));
    expect(lastOrder(ex)).toMatchObject({ side: OrderSide.Buy, amount: 0.5, price: 51_100, triggerPrice: 51_000 });
    // one price is still a market stop over the whole position
    await cmd.execute(ctx(['stop', 'sell', 'at', '49000', 'trigger', '49000'], ex));
    expect(lastOrder(ex)).toMatchObject({ amount: 0, price: 49_000, triggerPrice: 49_000 });
  });

  it('keeps a market stop typed off the tick over the whole position', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long, contracts: 1 })]);
    await cmd.execute(ctx(['stop', 'at', '48999.1234'], ex));
    expect(lastOrder(ex)).toMatchObject({ amount: 0, price: 48_999.12, triggerPrice: 48_999.12 });
  });

  it('refuses an unsized limit stop when the side it closes is not open', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long })]);
    const r = await cmd.execute(ctx(['stop', 'buy', 'at', '51100', 'trigger', '51000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/No open short/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('hedge mode trigger stop on the long side', async () => {
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    await cmd.execute(ctx(['stop', 'sell', 'at', '-1%', 'trigger', '49000'], ex));
    const order = lastOrder(ex);
    expect(order.side).toBe(OrderSide.Sell);
    expect(order.triggerPrice).toBe(49000);
  });
});

describe('StopCommand — multi-order paths', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('places exactly one order for a single position', async () => {
    const ex = makeExchange([pos()]);
    await cmd.execute(ctx(['stop', 'at', '49000'], ex));
    expect(ex.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('"stop buy at" only fires for the short side, "stop sell at" only fires for the long side', async () => {
    // Same context, two separate command runs — verify each side
    // hits its own position when both are open.
    const ex = makeExchange([
      pos({ id: 'l', side: PositionSide.Long, contracts: 1 }),
      pos({ id: 's', side: PositionSide.Short, contracts: 0.5 }),
    ]);
    await cmd.execute(ctx(['stop', 'sell', 'at', '49000'], ex));
    await cmd.execute(ctx(['stop', 'buy', 'at', '52000'], ex));
    expect(ex.placeOrder).toHaveBeenCalledTimes(2);
    expect(nthOrder(ex, 0).side).toBe(OrderSide.Sell);
    expect(nthOrder(ex, 1).side).toBe(OrderSide.Buy);
  });
});

describe('StopCommand — suffix-USD size regression', () => {
  let cmd: StopCommand;
  beforeEach(() => {
    cmd = new StopCommand();
  });

  it('e2e: `stop 1000$ at 49000` (suffix size) places a sized stop on the focused symbol', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long, contracts: 1 })]);
    ex.store!.markets![0].precision.amount = 0.000001;
    await cmd.execute(ctx(['stop', '1000$', 'at', '49000'], ex));
    const order = lastOrder(ex);
    expect(order.symbol).toBe('BTCUSDT');
    expect(order.price).toBe(49000);
    // $1000 / 49000, rounded to the 0.000001 lot step.
    expect(order.amount).toBe(0.020408);
  });

  it('e2e: `stop 1000$ at 49000` with a base="1000" market still uses focused symbol', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Long, contracts: 1 })]);
    ex.store!.markets = [
      ...(ex.store!.markets ?? []),
      { id: '1000USDT', symbol: '1000USDT', base: '1000', quote: 'USDT', precision: { amount: 1, price: 0.0001 } } as never,
    ];
    ex.store!.tickers = [...(ex.store!.tickers ?? []), { symbol: '1000USDT', last: 0.5 } as never];
    await cmd.execute(ctx(['stop', '1000$', 'at', '49000'], ex));
    const order = lastOrder(ex);
    expect(order.symbol).toBe('BTCUSDT');
    expect(order.amount).toBeCloseTo(0.02);
  });
});

// review of #4355 (S8/A3): the trader's size-less stop takes Auto SL's Full slot before it is sent, the first one too
describe("StopCommand — the trader's Full stop under Auto SL", () => {
  afterEach(() => setCliEnforcedRiskHost(undefined));

  it('hands the Full slot to the trader before the first size-less stop is sent', async () => {
    const steps: string[] = [];
    const placeOrder = vi.fn(async () => {
      steps.push('send');
      return ['stop-1'];
    });
    const ex = { ...makeExchange([pos()]), name: 'bybit', placeOrder } as unknown as ExchangeLike;
    const takeFullSlot = vi.fn(() => {
      steps.push('take');
      return { taken: [] };
    });
    setCliEnforcedRiskHost({
      readSettings: () => ({ status: 'off' }),
      accountOf: () => 'a',
      report: vi.fn(),
      autoStop: { active: () => false, tightenThenAdmit: vi.fn(), takeFullSlot },
    });
    const r = await new StopCommand().execute(ctx(['stop', 'at', '49000'], ex));
    expect(r.success).toBe(true);
    expect(steps).toEqual(['take', 'send']);
    expect(takeFullSlot).toHaveBeenCalledWith(ex, 'a', 'BTCUSDT', 'long');
  });
});

describe('StopCommand — says what it placed (TEAL-1175)', () => {
  it.each([
    [['stop', '49000'], PositionSide.Long, 'Placing a stop order'],
    [['stop', '1%'], PositionSide.Long, 'Placing a take profit order, not a stop: 50500 is above the market'],
    [['stop', '49000'], PositionSide.Short, 'Placing a take profit order, not a stop: 49000 is at or below the market'],
    [
      ['stop', '48900', 'trigger', '49000'],
      PositionSide.Long,
      'Placing a limit stop order. It covers the 1 you hold now. If you add to the position, set the stop again.',
    ],
    [
      ['stop', '51000', 'trigger', '50900'],
      PositionSide.Long,
      'Placing a limit take profit order, not a stop: 50900 is above the market. It covers the 1 you hold now. If you add to the position, set the stop again.',
    ],
  ])('%j on a %s', async (args, side, message) => {
    const c = ctx(args, makeExchange([pos({ side })]));
    expect((await new StopCommand().execute(c)).success).toBe(true);
    expect(vi.mocked(c.adapter.printSuccess).mock.calls).toEqual([[message]]);
  });

  // The exchange gets 50000, which is the mark: a stop on a long, a take profit on a short.
  it.each([
    [PositionSide.Long, OrderType.StopLoss, 'Placing a stop order'],
    [
      PositionSide.Short,
      OrderType.TakeProfit,
      'Placing a take profit order, not a stop: 50000 is at or below the market',
    ],
  ])('compares the rounded price with the mark on a %s', async (side, type, message) => {
    const exchange = makeExchange([pos({ side })]);
    const c = ctx(['stop', '50000.004'], exchange);
    expect((await new StopCommand().execute(c)).success).toBe(true);
    expect(vi.mocked(exchange.placeOrder!).mock.calls[0][0]).toMatchObject({
      type,
      price: 50_000,
      triggerPrice: 50_000,
    });
    expect(vi.mocked(c.adapter.printSuccess).mock.calls).toEqual([[message]]);
  });
});

describe('StopCommand — spot markets (TEAL-1255)', () => {
  const spot = (positions: Position[] = []) => {
    const exchange = makeExchange(positions);
    (exchange as { name: string }).name = 'binancespot';
    exchange.store!.markets = exchange.store!.markets!.map((market) => ({ ...market, isSpot: true }));
    return exchange;
  };

  it.each([
    ['above the market', '51000', OrderType.StopLoss],
    ['below the market', '49000', OrderType.TakeProfit],
  ])('sends a sized stop buy %s as an ordinary buy', async (_where, price, type) => {
    const ex = spot();
    const r = await new StopCommand().execute(ctx(['stop', 'buy', '$500', 'at', price], ex));
    expect(r.success).toBe(true);
    expect(ex.placeOrder).toHaveBeenCalledTimes(1);
    expect(lastOrder(ex)).toMatchObject({ side: OrderSide.Buy, type, reduceOnly: false });
    expect(lastOrder(ex).amount).toBeGreaterThan(0);
  });

  it('refuses a stop buy with no size, and sends nothing', async () => {
    const ex = spot([pos()]);
    const r = await new StopCommand().execute(ctx(['stop', 'buy', 'at', '51000'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/spot market.*no position for a stop buy to close.*nothing was placed/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('refuses the same buy when the side comes from a listed short', async () => {
    const ex = spot([pos({ side: PositionSide.Short })]);
    const r = await new StopCommand().execute(ctx(['stop', 'at', '51000'], ex));
    expect(r.error).toMatch(/no position for a stop buy to close/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('keeps a stop sell reduce-only', async () => {
    const ex = spot([pos()]);
    const r = await new StopCommand().execute(ctx(['stop', 'sell', '$500', 'at', '49000'], ex));
    expect(r.success).toBe(true);
    expect(lastOrder(ex)).toMatchObject({ side: OrderSide.Sell, type: OrderType.StopLoss, reduceOnly: true });
  });

  it('holds a stop buy to the fatfinger limit, as any other buy', async () => {
    const ex = spot();
    const context = ctx(['stop', 'buy', '$500', 'at', '51000'], ex);
    const store = new MemoryPreprocessStore();
    store.setFatfinger('BTCUSDT', 0.001);
    context.preprocessStore = store;
    await expect(new StopCommand().execute(context)).rejects.toThrow(/fatfinger/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  it('holds a stop buy to the session budget, and charges it only once accepted', async () => {
    const run = async (size: string, placeOrder = vi.fn().mockResolvedValue(['stop-1'])) => {
      const ex = { ...spot(), placeOrder } as unknown as ExchangeLike;
      const context = ctx(['stop', 'buy', size, 'at', '50000.01'], ex);
      const store = new MemoryPreprocessStore();
      store.setBudget(1_000);
      context.preprocessStore = store;
      const error = await new StopCommand().execute(context).then(
        () => undefined,
        (e: Error) => e.message,
      );
      return { error, placeOrder, spent: store.getBudgetSpent() };
    };
    const over = await run('$5000');
    expect(over.error).toMatch(/budget: .*exceeds the \$1000\.00 cap/);
    expect(over.placeOrder).not.toHaveBeenCalled();
    expect(over.spent).toBe(0);

    const placed = await run('$500');
    expect(placed.error).toBeUndefined();
    // A Spot buy rounds down: $500 is just under ten steps of 0.001 at 50000.01.
    expect(placed.spent).toBeCloseTo(450, 1);

    const rejected = await run('$500', vi.fn().mockRejectedValue(new Error('venue said no')));
    expect(rejected.error).toMatch(/venue said no/);
    expect(rejected.spent).toBe(0);
  });

  it('leaves a stop sell out of the budget', async () => {
    const ex = spot([pos()]);
    const context = ctx(['stop', 'sell', '$5000', 'at', '49000'], ex);
    const store = new MemoryPreprocessStore();
    store.setBudget(1_000);
    context.preprocessStore = store;
    expect((await new StopCommand().execute(context)).success).toBe(true);
    expect(store.getBudgetSpent()).toBe(0);
  });

  it('refuses a stop buy while the account data is stale, but still sends a stop sell', async () => {
    const ex = spot([pos()]);
    ex.store!.socketHealth = { privateInitialized: true, privateHealthy: false } as never;
    const buy = new StopCommand().execute(ctx(['stop', 'buy', '$500', 'at', '51000'], ex));
    await expect(buy).rejects.toThrow(/degraded/);
    expect(ex.placeOrder).not.toHaveBeenCalled();
    const sell = await new StopCommand().execute(ctx(['stop', 'sell', '$500', 'at', '49000'], ex));
    expect(sell.success).toBe(true);
  });

  it('leaves a perp stop buy reduce-only', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Short })]);
    await new StopCommand().execute(ctx(['stop', 'buy', '$500', 'at', '51000'], ex));
    expect(lastOrder(ex)).toMatchObject({ side: OrderSide.Buy, reduceOnly: true });
  });
});
