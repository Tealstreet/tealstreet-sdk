import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { BreakevenCommand } from './BreakevenCommand';
import type { CommandContext } from '../Command';
import {
  OrderSide,
  OrderStatus,
  OrderType,
  PositionSide,
  MarginType,
  PositionMode,
  type Order,
  type Position,
} from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../../types';

function pos(p: Partial<Position> = {}): Position {
  return {
    id: 'pos1',
    symbol: 'BTCUSDT',
    side: PositionSide.Long,
    entryPrice: 50_000,
    notional: 50_000,
    leverage: 1,
    marginType: MarginType.Isolated,
    positionMode: PositionMode.OneWay,
    unrealizedPnl: 0,
    contracts: 1,
    liquidationPrice: 0,
    ...p,
  } as Position;
}

const order = (o: Partial<Order>): Order =>
  ({ id: 'o1', symbol: 'BTCUSDT', type: OrderType.StopLoss, side: OrderSide.Sell, ...o }) as Order;

function makeExchange(
  positions: Position[] = [],
  orders: Order[] = [],
  // `binance` never reports a position-scoped realizedPnl, so the DEFAULT
  // fixture is an untrusted venue. Every pre-existing expectation below is
  // therefore an assertion about the capability flag being absent.
  name = 'binance',
  market: Record<string, unknown> = {},
): ExchangeLike {
  return {
    name,
    store: {
      markets: [
        { symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 }, ...market },
      ],
      tickers: [{ symbol: 'BTCUSDT', last: 51_000, mark: 51_000 }],
      orders,
      positions,
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn().mockResolvedValue(['order-1']),
    cancelOrders: vi.fn().mockResolvedValue(undefined),
  } as unknown as ExchangeLike;
}

function ctx(args: string[], exchange: ExchangeLike): CommandContext {
  return {
    raw: args.join(' '),
    args: { _: args },
    symbol: 'BTCUSDT',
    accountName: 'a',
    exchange,
    adapter: {
      printInfo: vi.fn(),
      print: vi.fn(),
      printError: vi.fn(),
      printSuccess: vi.fn(),
      printWarning: vi.fn(),
    },
  } as unknown as CommandContext;
}

const placed = (ex: ExchangeLike) => (ex.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];

describe('BreakevenCommand', () => {
  let cmd: BreakevenCommand;
  beforeEach(() => {
    cmd = new BreakevenCommand();
  });

  it('places a reduce-only stop at the entry price when nothing is banked', async () => {
    const ex = makeExchange([pos()]);
    const r = await cmd.execute(ctx(['be'], ex));
    expect(r.success).toBe(true);
    expect(placed(ex)).toMatchObject({
      symbol: 'BTCUSDT',
      side: OrderSide.Sell,
      triggerPrice: 50_000,
      reduceOnly: true,
    });
  });

  /**
   * `Position.realizedPnl` must NOT move this price, on ANY venue.
   *
   * It was briefly wired in behind a per-venue capability flag. That was
   * reverted: bitunix's is measured net of fees and funding in
   * `docs/POSITION_MODEL_VENUE_EVIDENCE_v1.md`, bybit's `curRealisedPnl` has
   * no evidence in this repo at all, and paradex's was inferred from the
   * field's name. Web does not read this field either — it derives banked PnL
   * from the user's own fills. Until the CLI can do the same, a present value
   * is ignored rather than trusted, and these two tests are what say so.
   */
  it('ignores realizedPnl, which is not trustworthy enough to place a stop on', async () => {
    const ex = makeExchange([pos({ realizedPnl: 1_000, contracts: 1 })]);
    await cmd.execute(ctx(['be'], ex));
    expect(placed(ex).triggerPrice).toBe(50_000);
  });

  it('is unmoved by a realizedPnl large enough to be a lifetime figure', async () => {
    const ex = makeExchange([pos({ realizedPnl: 500_000, contracts: 1 })]);
    await cmd.execute(ctx(['be'], ex));
    expect(placed(ex).triggerPrice).toBe(50_000);
  });

  /**
   * The offset is NOT side-aware — `+` is up the price axis for both sides.
   * Worth pinning because the docs used to call `+3%` "the good side", which
   * is only true for a long: on a short the same offset widens the stop.
   */
  it('moves a short\'s stop UP on +3%, the same direction as a long', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Short, entryPrice: 52_000, contracts: 1 })]);
    await cmd.execute(ctx(['be', '+3%'], ex));
    expect(placed(ex).triggerPrice).toBeCloseTo(53_560, 0);
  });

  it('applies an offset relative to break-even', async () => {
    const ex = makeExchange([pos()]);
    await cmd.execute(ctx(['be', '+1%'], ex));
    expect(placed(ex).triggerPrice).toBe(50_500);
  });

  /**
   * The obvious hand-written spelling is `cancel stops; stop $entry`, and
   * `cancel stops` treats anything that is not a limit or a market as a stop —
   * which sweeps up the whole TP ladder. Closing a user's targets to move
   * their stop would be worse than not having the command.
   */
  it('cancels the stop loss it replaces and leaves take-profits alone', async () => {
    const stop = order({ id: 'sl', type: OrderType.StopLoss, side: OrderSide.Sell });
    const tp1 = order({ id: 'tp1', type: OrderType.TakeProfit, side: OrderSide.Sell });
    const tp2 = order({ id: 'tp2', type: OrderType.TakeProfit, side: OrderSide.Sell });
    const ex = makeExchange([pos()], [stop, tp1, tp2]);

    await cmd.execute(ctx(['be'], ex));

    expect(ex.cancelOrders).toHaveBeenCalledWith([stop]);
    const cancelled = (ex.cancelOrders as ReturnType<typeof vi.fn>).mock.calls[0][0] as Order[];
    expect(cancelled.map((o) => o.id)).not.toContain('tp1');
    expect(cancelled.map((o) => o.id)).not.toContain('tp2');
  });

  // Cancelling a waiting entry's stop cancels the entry on Bitunix (TEAL-1183).
  it("leaves a waiting entry's own stop alone", async () => {
    const entry = order({ id: 'e', type: OrderType.Limit, side: OrderSide.Buy, status: OrderStatus.Open });
    const leg = order({ id: 'e__sl', reduceOnly: true, status: OrderStatus.Open });
    const stop = order({ id: 'sl', reduceOnly: true, status: OrderStatus.Open });
    const ex = makeExchange([pos()], [entry, leg, stop]);
    await cmd.execute(ctx(['be'], ex));
    expect(ex.cancelOrders).toHaveBeenCalledWith([stop]);

    const onlyLeg = makeExchange([pos()], [entry, leg]);
    await cmd.execute(ctx(['be'], onlyLeg));
    expect(onlyLeg.cancelOrders).not.toHaveBeenCalled();
    expect(placed(onlyLeg)).toMatchObject({ triggerPrice: 50_000 });
  });

  it('buys to close a short, at its entry', async () => {
    const ex = makeExchange([pos({ side: PositionSide.Short, realizedPnl: 1_000, contracts: 1 })]);
    await cmd.execute(ctx(['be'], ex));
    expect(placed(ex)).toMatchObject({ side: OrderSide.Buy, triggerPrice: 50_000 });
  });

  // Same rule as `stop`: what the order IS depends on which side of the mark it
  // sits, because that is when it fires. Mark is 51,000 here.
  it('is a take-profit when the price sits beyond the mark', async () => {
    const ex = makeExchange([pos({ entryPrice: 52_000, contracts: 1 })]);
    await cmd.execute(ctx(['be'], ex));
    expect(placed(ex)).toMatchObject({ triggerPrice: 52_000, type: OrderType.TakeProfit });
  });

  it('refuses when there is no position', async () => {
    const r = await cmd.execute(ctx(['be'], makeExchange()));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/No position/);
  });

  /**
   * The order type is chosen by which side of the mark the price lands on, so
   * an underwater position gets a take-profit — and this command has just
   * cancelled the stop it was replacing. Reporting only "Stop moved" would
   * claim protection the position does not have.
   */
  it('warns that no stop remains when break-even lands beyond the market', async () => {
    const ex = makeExchange([pos({ entryPrice: 52_000, contracts: 1 })]);
    const c = ctx(['be'], ex);
    await cmd.execute(c);
    expect(placed(ex).type).toBe(OrderType.TakeProfit);
    expect(c.adapter.printWarning).toHaveBeenCalledWith(expect.stringContaining('no stop loss'));
  });

  it('says nothing of the sort when it really is a stop', async () => {
    const ex = makeExchange([pos()]);
    const c = ctx(['be'], ex);
    await cmd.execute(c);
    expect(placed(ex).type).toBe(OrderType.StopLoss);
    expect(c.adapter.printWarning).not.toHaveBeenCalled();
  });

  it('refuses rather than guessing when both sides are open', async () => {
    const ex = makeExchange([pos({ id: 'l' }), pos({ id: 's', side: PositionSide.Short })]);
    const r = await cmd.execute(ctx(['be'], ex));
    expect(r.success).toBe(false);
    expect(ex.placeOrder).not.toHaveBeenCalled();
  });

  const twoStops = () => [order({ id: 'sl1', price: 47_000 }), order({ id: 'sl2', price: 48_000 })];
  const failCancel = (ex: ExchangeLike, open: string[], outcome: string) => {
    (ex.cancelOrders as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      ex.store.orders = ex.store.orders.filter((o: Order) => open.includes(o.id));
      throw Object.assign(new Error('cancel failed'), { outcome });
    });
  };

  it.each([
    ['partly failed', 'rejected', ['sl2']],
    ['fully failed', 'rejected', ['sl1', 'sl2']],
    ['unknown', 'unknown', []],
  ])('still places the new stop after a %s cancel and names the open stops', async (_name, outcome, open) => {
    const ex = makeExchange([pos()], twoStops());
    failCancel(ex, open, outcome);
    const error = await cmd.execute(ctx(['be'], ex)).then(
      () => undefined,
      (e) => e,
    );
    expect(ex.placeOrder).toHaveBeenCalledTimes(1);
    expect(placed(ex)).toMatchObject({ type: OrderType.StopLoss, triggerPrice: 50_000 });
    expect(error).toMatchObject({ outcome: 'unknown' });
    expect(error.message).toContain('new stop placed at 50000');
    expect(error.message).toContain('cancel failed');
    for (const id of ['sl1', 'sl2']) expect(error.message.includes(id)).toBe(open.includes(id));
  });

  it('reports both failures and the stops still open', async () => {
    const ex = makeExchange([pos()], twoStops());
    failCancel(ex, ['sl2'], 'rejected');
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(new Error('place failed'));
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toThrow(
      /neither was the new stop.*48000 \(sl2\).*cancel failed; place failed/,
    );
    expect(ex.placeOrder).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['notSent', 'notSent', 'notSent'],
    ['rejected', 'notSent', 'rejected'],
    ['unknown', 'rejected', 'unknown'],
    ['rejected', 'unknown', 'unknown'],
    ['rejected', undefined, 'unknown'],
  ])('a %s cancel and a %s placement end as %s', async (cancel, place, outcome) => {
    const ex = makeExchange([pos()], twoStops());
    failCancel(ex, ['sl1', 'sl2'], cancel);
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(
      Object.assign(new Error('place failed'), { outcome: place }),
    );
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toMatchObject({ outcome });
  });

  it('ignores finished stops that are still in the store', async () => {
    const live = order({ id: 'live', price: 47_000 });
    const ex = makeExchange([pos()], [order({ id: 'old', status: OrderStatus.Canceled }), live]);
    (ex.cancelOrders as ReturnType<typeof vi.fn>).mockImplementation(async () => {
      ex.store.orders = [{ ...live, status: OrderStatus.Canceled }];
      throw new Error('cancel failed');
    });
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toThrow(/No old stop is listed as open now/);
    expect(ex.cancelOrders).toHaveBeenCalledWith([live]);
  });

  describe('when a gone stop leaves the symbol blocked', () => {
    beforeEach(() => void vi.useFakeTimers());
    afterEach(() => void vi.useRealTimers());
    const fenced = () => Object.assign(new Error('blocked'), { outcome: 'notSent', causeCode: 'ORDER_FENCED' });
    const run = async (ex: ExchangeLike) => {
      const settled = cmd.execute(ctx(['be'], ex)).then(
        (value) => ({ value, error: undefined }),
        (error) => ({ value: undefined, error }),
      );
      await vi.runAllTimersAsync();
      return settled;
    };

    it('sends the new stop again once the block lifts', async () => {
      const ex = makeExchange([pos()], twoStops());
      const place = ex.placeOrder as ReturnType<typeof vi.fn>;
      place.mockRejectedValueOnce(fenced()).mockRejectedValueOnce(fenced());
      expect((await run(ex)).value?.success).toBe(true);
      expect(place).toHaveBeenCalledTimes(3);
      expect(ex.cancelOrders).toHaveBeenCalledTimes(1);
    });

    it('gives up after six seconds', async () => {
      const ex = makeExchange([pos()], twoStops());
      const place = ex.placeOrder as ReturnType<typeof vi.fn>;
      place.mockImplementation(async () => Promise.reject(fenced()));
      expect((await run(ex)).error.message).toMatch(/no stop is in place/);
      expect(place).toHaveBeenCalledTimes(25);
    });

    it('does not send a late stop after the device was paused', async () => {
      const ex = makeExchange([pos()], twoStops());
      const place = ex.placeOrder as ReturnType<typeof vi.fn>;
      place.mockImplementationOnce(async () => {
        vi.setSystemTime(Date.now() + 60_000);
        throw fenced();
      });
      place.mockImplementationOnce(async () => {
        vi.setSystemTime(Date.now() + 60_000);
        throw fenced();
      });
      expect((await run(ex)).error).toMatchObject({ outcome: 'notSent' });
      expect(place).toHaveBeenCalledTimes(2);
    });

    it('stops when the account closes, keeping the proof that nothing was sent', async () => {
      const ex = makeExchange([pos()], twoStops());
      const place = ex.placeOrder as ReturnType<typeof vi.fn>;
      place.mockImplementation(async () => {
        ex.isDisposed = true;
        throw fenced();
      });
      expect((await run(ex)).error).toMatchObject({
        outcome: 'notSent',
        message: expect.stringMatching(/no stop is in place/),
      });
      expect(place).toHaveBeenCalledTimes(1);
    });

    it.each(['unknown', 'rejected', 'notSent'])('never resends after another %s failure', async (outcome) => {
      const ex = makeExchange([pos()], twoStops());
      const place = ex.placeOrder as ReturnType<typeof vi.fn>;
      place.mockRejectedValue(Object.assign(new Error('other'), { outcome }));
      expect((await run(ex)).error).toMatchObject({ outcome });
      expect(place).toHaveBeenCalledTimes(1);
    });
  });

  it('calls an underwater replacement a take-profit after a failed cancel', async () => {
    const ex = makeExchange([pos({ entryPrice: 52_000 })], twoStops());
    failCancel(ex, ['sl1', 'sl2'], 'rejected');
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toThrow(/new take-profit placed at 52000/);
  });

  // Bitget's resting closes reserve position size; the stops being replaced must not block their replacement.
  it('replaces a sized stop covering the whole position on bitget', async () => {
    const stop = order({ id: 'sl', amount: 1, price: 47_000, reduceOnly: true, status: OrderStatus.Open });
    const ex = makeExchange([pos()], [stop], 'bitget');
    expect((await cmd.execute(ctx(['be'], ex))).success).toBe(true);
    expect(ex.cancelOrders).toHaveBeenCalledWith([stop]);
    expect(placed(ex)).toMatchObject({ triggerPrice: 50_000, amount: 0 });
  });

  it('says the position is unprotected when the stop was cancelled and the new one refused', async () => {
    const ex = makeExchange([pos()], twoStops());
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(
      Object.assign(new Error('place failed'), { outcome: 'rejected' }),
    );
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toMatchObject({
      message: expect.stringMatching(/position unprotected.*place failed/),
      outcome: 'rejected',
    });
  });

  it('does not claim the stop is missing when the placement outcome is unknown', async () => {
    const ex = makeExchange([pos()], twoStops());
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(
      Object.assign(new Error('timed out'), { outcome: 'unknown' }),
    );
    const error = await cmd.execute(ctx(['be'], ex)).then(
      () => undefined,
      (e) => e,
    );
    expect(error.message).toMatch(/may be unprotected, check your open orders/);
    expect(error.message).not.toMatch(/no stop is in place/);
  });

  it('keeps the venue details of the failed call', async () => {
    const ex = makeExchange([pos()], twoStops());
    const cancelOrders = ex.cancelOrders as ReturnType<typeof vi.fn>;
    cancelOrders.mockRejectedValue(Object.assign(new Error('c'), { outcome: 'rejected', venueCode: 'cancel-code' }));
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toMatchObject({ outcome: 'unknown', venueCode: 'cancel-code' });
    (ex.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(
      Object.assign(new Error('p'), { outcome: 'unknown', clientOrderId: 'mine' }),
    );
    const error = await cmd.execute(ctx(['be'], ex)).then(
      () => undefined,
      (e) => e,
    );
    expect(error).toMatchObject({ outcome: 'unknown', clientOrderId: 'mine' });
    expect(error.message).toContain('c; p');
    expect(error.venueCode).toBeUndefined();
  });

  it('leaves the old stops alone when the new order cannot be prepared', async () => {
    const ex = makeExchange([pos()], twoStops());
    ex.store.markets = [];
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toThrow();
    expect(ex.cancelOrders).not.toHaveBeenCalled();
  });
});
