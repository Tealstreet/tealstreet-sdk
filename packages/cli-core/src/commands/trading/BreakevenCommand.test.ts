import { describe, it, expect, vi, beforeEach } from 'vitest';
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
  ({
    id: 'o1',
    symbol: 'BTCUSDT',
    type: OrderType.StopLoss,
    side: OrderSide.Sell,
    status: OrderStatus.Open,
    amount: 0,
    price: 47_000,
    reduceOnly: true,
    ...o,
  }) as Order;

function makeExchange(
  positions: Position[] = [],
  orders: Order[] = [],
  // `binance` never reports a position-scoped realizedPnl, so the DEFAULT
  // fixture is an untrusted venue. Every pre-existing expectation below is
  // therefore an assertion about the capability flag being absent.
  name = 'binance',
  market: Record<string, unknown> = {},
): ExchangeLike {
  const ex = {
    name,
    store: {
      markets: [
        {
          id: 'BTCUSDT',
          symbol: 'BTCUSDT',
          base: 'BTC',
          quote: 'USDT',
          precision: { amount: 0.001, price: 0.01 },
          ...market,
        },
      ],
      tickers: [{ symbol: 'BTCUSDT', last: 51_000, mark: 51_000 }],
      orders,
      positions,
      hasOrdersReadCover: () => true,
      loaded: { positions: true, positionsComplete: true },
    },
    // A read that agrees with the store. Tests where the two differ replace it.
    requestOrdersRead: vi.fn(async () => 'read'),
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    // An exchange that does what it is asked and lists the result.
    placeOrder: vi.fn(async (o: Order) => {
      ex.store.orders = [...ex.store.orders, order({ ...o, id: 'new', extra: undefined })];
      return ['new'];
    }),
    updateOrder: vi.fn(async ({ order: moved, update }: { order: Order; update: { price: number } }) => {
      ex.store.orders = ex.store.orders.map((o: Order) => (o.id === moved.id ? { ...o, ...update } : o));
      return [moved.id];
    }),
    cancelOrders: vi.fn(async (gone: Order[]) => {
      ex.store.orders = ex.store.orders.filter((o: Order) => !gone.some(({ id }) => id === o.id));
    }),
  } as unknown as ExchangeLike;
  return ex;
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
  it("moves a short's stop UP on +3%, the same direction as a long", async () => {
    const ex = makeExchange([pos({ side: PositionSide.Short, entryPrice: 52_000, contracts: 1 })]);
    await cmd.execute(ctx(['be', '+3%'], ex));
    expect(placed(ex).triggerPrice).toBeCloseTo(53_560, 0);
  });

  it('applies an offset relative to break-even', async () => {
    const ex = makeExchange([pos()]);
    await cmd.execute(ctx(['be', '+1%'], ex));
    expect(placed(ex).triggerPrice).toBe(50_500);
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

  const stopsOf = (ex: ExchangeLike) =>
    ex.store.orders.filter((o: Order) => o.type === OrderType.StopLoss).map(({ id, price }: Order) => [id, price]);
  const sized = (o: Partial<Order>) => order({ amount: 0.4, ...o });
  const refusal = (outcome: string, more = {}) => Object.assign(new Error('venue said no'), { outcome, ...more });
  const run = async (ex: ExchangeLike, line = ['be']) => {
    vi.useFakeTimers();
    try {
      const c = ctx(line, ex);
      const began = performance.now();
      const tookMs = () => performance.now() - began;
      const settled = cmd.execute(c).then(
        (value) => ({ value, error: undefined, tookMs: tookMs() }),
        (error) => ({ value: undefined, error, tookMs: tookMs() }),
      );
      await vi.runAllTimersAsync();
      const said = (name: 'printSuccess' | 'printWarning') =>
        (c.adapter[name] as ReturnType<typeof vi.fn>).mock.calls.flat().join(' ');
      return { ...(await settled), success: said('printSuccess'), warning: said('printWarning') };
    } finally {
      vi.useRealTimers();
    }
  };

  describe('moving a stop that covers the position (TEAL-1171)', () => {
    it.each([
      ['whole', 0],
      ['full-size', 1],
      // OKX lists a market stop with a limit price of -1.
      ['OKX market', 0, { conditionalOrderPrice: -1 }],
    ])('edits a %s stop instead of removing it first', async (_name, amount, extra = undefined) => {
      const tp = order({ id: 'tp', type: OrderType.TakeProfit, price: 60_000 });
      const ex = makeExchange([pos()], [order({ id: 'sl', amount, extra }), tp]);
      const { value, success } = await run(ex);
      expect(value?.success).toBe(true);
      expect(success).toContain('Stop moved to 50000');
      expect(ex.updateOrder).toHaveBeenCalledWith({
        order: expect.objectContaining({ id: 'sl' }),
        update: { price: 50_000 },
      });
      expect(ex.placeOrder).not.toHaveBeenCalled();
      expect(ex.cancelOrders).not.toHaveBeenCalled();
      expect(ex.store.orders).toContainEqual(tp);
    });

    it.each([
      ['never sent', refusal('notSent', { causeCode: 'PROTECTIVE_AMEND_REFUSED' }), /unchanged: 47000 \(sl\)/],
      ['refused and put back', refusal('rejected', { protection: 'restored' }), /put back: 47000 \(sl\)/],
      ['unanswered', refusal('unknown'), /not confirmed.*lists now: 47000 \(sl\).*Check your open orders/],
    ])('names the stop still in place when the edit is %s', async (_name, cause, message) => {
      const ex = makeExchange([pos()], [order({ id: 'sl' })]);
      vi.mocked(ex.updateOrder!).mockRejectedValue(cause);
      const { error, success } = await run(ex);
      expect(error).toMatchObject({ message: expect.stringMatching(message), outcome: cause.outcome });
      expect(error.message).toContain('venue said no');
      expect(success).toBe('');
      expect(ex.placeOrder).not.toHaveBeenCalled();
      expect(ex.cancelOrders).not.toHaveBeenCalled();
    });

    describe('when the engine reports the position unprotected', () => {
      const unprotected = (readable: boolean, venueLists: Order[]) => {
        const ex = makeExchange([pos()], [order({ id: 'sl' })]);
        // The cancelled stop is still in the store until the exchange is read again.
        vi.mocked(ex.updateOrder!).mockRejectedValue(refusal('rejected', { protection: 'unprotected' }));
        ex.requestOrdersRead = vi.fn(async () => {
          if (!readable) throw refusal('notSent', { kind: 'unsupported' });
          ex.store.orders = venueLists;
          return 'read';
        });
        return run(ex);
      };

      it.each([
        ['the exchange lists none', true, [], /No stop is listed/],
        ['the exchange lists another', true, [order({ id: 'b', price: 46_000 })], /lists now: 46000 \(b\)/],
        ['only a stale row is left', false, [], /last seen, not confirmed: 47000 \(sl\)/],
      ])('never says the stop is unchanged: %s', async (_name, readable, venueLists, now) => {
        const { error, success } = await unprotected(readable, venueLists);
        expect(error.message).toMatch(/old stop may be gone, so the position may be unprotected/);
        expect(error.message).toMatch(now);
        expect(error.message).toMatch(/Check your position now: venue said no/);
        expect(error.message).not.toMatch(/unchanged|put back/);
        expect(success).toBe('');
      });
    });

    it('never cancels the stop it edited, even while its old id is still listed', async () => {
      const ex = makeExchange([pos()], [order({ id: 'sl' }), sized({ id: 'small', price: 46_000 })]);
      vi.mocked(ex.updateOrder!).mockImplementation(async () => {
        ex.store.orders = [...ex.store.orders, order({ id: 'replacement', price: 50_000 })];
        return ['replacement'];
      });
      expect((await run(ex)).value?.success).toBe(true);
      expect(
        vi
          .mocked(ex.cancelOrders!)
          .mock.calls.flat(2)
          .map(({ id }) => id),
      ).toEqual(['small']);
    });

    it('does not report success while no stop is listed', async () => {
      const ex = makeExchange([pos()], [order({ id: 'sl' })]);
      vi.mocked(ex.updateOrder!).mockImplementation(async () => {
        ex.store.orders = [];
        return ['sl'];
      });
      const { error, success } = await run(ex);
      expect(error).toMatchObject({ outcome: 'unknown', message: expect.stringMatching(/may be unprotected/) });
      expect(success).toBe('');
    });

    it('sends nothing when the stop is already at break-even', async () => {
      for (const name of ['okx', 'bingx']) {
        const ex = makeExchange([pos()], [order({ id: 'sl', price: 50_000 })], name);
        const { value, success } = await run(ex);
        expect(value?.success).toBe(true);
        expect(success).toContain('Your stop is already at 50000');
        expect(ex.updateOrder).not.toHaveBeenCalled();
        expect(ex.placeOrder).not.toHaveBeenCalled();
      }
    });
  });

  describe('placing the new stop first', () => {
    it.each([
      ['smaller stops', 'okx', [sized({ id: 'a' }), sized({ id: 'b', price: 48_000 })]],
      ['a stop with a limit price', 'okx', [order({ id: 'a', extra: { conditionalOrderPrice: 46_900 } })]],
      ['a venue with no safe edit', 'bingx', [order({ id: 'a' })]],
    ])('cancels %s only once the new one is listed', async (_name, venue, old) => {
      const ex = makeExchange([pos()], old, venue);
      const cancel = vi.mocked(ex.cancelOrders!);
      const settle = cancel.getMockImplementation()!;
      cancel.mockImplementation(async (gone) => {
        expect(stopsOf(ex)).toContainEqual(['new', 50_000]);
        await settle(gone);
      });
      expect((await run(ex)).value?.success).toBe(true);
      expect(ex.updateOrder).not.toHaveBeenCalled();
      expect(stopsOf(ex)).toEqual([['new', 50_000]]);
    });

    it.each([
      ['edits a stop', [order({ id: 'sl' })]],
      ['replaces smaller stops', [sized({ id: 'a' })]],
      ['has no stop to replace', []],
    ])('finishes at once when it %s and the exchange lists the new one', async (_name, old) => {
      const { success, tookMs } = await run(makeExchange([pos()], old), ['be', '+1%']);
      expect(success).toContain('Stop moved to 50500');
      expect(tookMs).toBeLessThan(100);
    });

    it.each(['rejected', 'notSent', 'unknown'])('keeps the old stops when the new one is %s', async (outcome) => {
      const ex = makeExchange([pos()], [sized({ id: 'a' })]);
      vi.mocked(ex.placeOrder!).mockRejectedValue(refusal(outcome));
      const { error } = await run(ex);
      const now = outcome === 'unknown' ? /not confirmed.*lists now: 47000 \(a\)/ : /unchanged: 47000 \(a\)/;
      expect(error).toMatchObject({ outcome, message: expect.stringMatching(now) });
      expect(ex.placeOrder).toHaveBeenCalledTimes(1);
      expect(ex.cancelOrders).not.toHaveBeenCalled();
    });

    it('keeps the old stops when the new one never appears', async () => {
      const ex = makeExchange([pos()], [sized({ id: 'a' })]);
      vi.mocked(ex.placeOrder!).mockResolvedValue(['new']);
      const { error } = await run(ex);
      expect(error).toMatchObject({ outcome: 'unknown', message: expect.stringMatching(/last seen: 47000 \(a\)/) });
      expect(ex.cancelOrders).not.toHaveBeenCalled();
    });

    // Taking another order's stop for the new one would cancel the old stops with nothing in their place.
    describe('telling the new stop from others like it', () => {
      const entry = order({ id: 'e', type: OrderType.Limit, side: OrderSide.Buy, amount: 1, reduceOnly: false });
      const leg = order({ id: 'e__stop_loss', parentId: 'e', price: 50_000, amount: 1, reduceOnly: false });
      const own = (o: Partial<Order> = {}) => order({ id: 'own', price: 50_000, ...o });
      const old = [sized({ id: 'a' }), sized({ id: 'b', price: 48_000 })];
      const answering = (ids: string[], appears: Order[], existing = old) => {
        const ex = makeExchange([pos()], existing);
        vi.mocked(ex.placeOrder!).mockImplementation(async () => {
          const replaced = new Set(appears.map(({ id }) => id));
          ex.store!.orders = [...ex.store!.orders.filter(({ id }: Order) => !replaced.has(id)), ...appears];
          return ids;
        });
        return ex;
      };

      it.each([
        ["an unfilled entry's stop, with the new id not listed", ['new'], [entry, leg]],
        ["an unfilled entry's stop, with no id returned", [], [entry, leg]],
        [
          "an unfilled entry's stop, named only by its id",
          [],
          [entry, { ...leg, parentId: undefined, reduceOnly: true }],
        ],
        ['a stop placed elsewhere, with the new id not listed', ['new'], [own()]],
        ['a larger stop, with no id returned', [], [own({ amount: 3 })]],
        ['two new stops alike, with no id returned', [], [own(), own({ id: 'own2' })]],
        ['an earlier stop changed meanwhile, with no id returned', [], [order({ id: 'b', price: 50_000 })]],
      ])('keeps the old stops when all it sees is %s', async (_name, ids, appears) => {
        const ex = answering(ids, appears);
        const { error, success } = await run(ex);
        expect(ex.cancelOrders).not.toHaveBeenCalled();
        expect(error).toMatchObject({ outcome: 'unknown', message: expect.stringContaining('47000 (a)') });
        expect(success).toBe('');
      });

      // Bybit's whole-position stop is a position setting, so no order id comes back.
      it.each([
        ['whole', 0],
        ['full-size', 1],
      ])('takes the one new %s stop when no id came back', async (_name, amount) => {
        const ex = answering([], [entry, leg, own({ amount })]);
        expect((await run(ex)).success).toContain('Stop moved to 50000');
        expect(stopsOf(ex)).toEqual([
          ['e__stop_loss', 50_000],
          ['own', 50_000],
        ]);
      });

      it('takes the edited stop under its old id when no id came back', async () => {
        const ex = makeExchange([pos()], [order({ id: 'sl' })]);
        const edit = vi.mocked(ex.updateOrder!).getMockImplementation()!;
        vi.mocked(ex.updateOrder!).mockImplementation(async (change) => {
          await edit(change);
          return [];
        });
        expect((await run(ex)).success).toContain('Stop moved to 50000');
      });
    });

    it.each([
      ['open orders', (ex: ExchangeLike) => (ex.requestOrdersRead = vi.fn(() => new Promise<string>(() => {})))],
      [
        'positions',
        (ex: ExchangeLike) => {
          ex.capabilities = { freshPositions: true };
          ex.readPositions = vi.fn(() => new Promise<never>(() => {}));
          vi.mocked(ex.placeOrder!).mockImplementation(async () => {
            ex.store!.positions = [];
            return ['new'];
          });
        },
      ],
    ])('gives up, unconfirmed, when a read of the %s is never answered', async (_name, hang) => {
      const ex = makeExchange([pos()], [sized({ id: 'a' })]);
      hang(ex);
      const { error, tookMs } = await run(ex);
      expect(error).toMatchObject({ outcome: 'unknown', message: expect.stringContaining('47000 (a)') });
      expect(ex.cancelOrders).not.toHaveBeenCalled();
      expect(tookMs).toBeLessThan(21_000);
    });

    // Bybit and MEXC add an accepted order to the store before the exchange lists it.
    describe("with only the engine's own copy of the new stop", () => {
      const reads = (answers: ('late' | 'missing' | 'listed')[]) => {
        const ex = makeExchange([pos()], [sized({ id: 'a' })]);
        let answer: string | undefined;
        ex.requestOrdersRead = vi.fn(async () => {
          answer = answers.shift() ?? answer;
          const others = ex.store.orders.filter(({ id }: Order) => id !== 'new');
          if (answer === 'missing') ex.store.orders = others;
          if (answer === 'listed') ex.store.orders = [...others, order({ id: 'new', price: 50_000 })];
          return 'read';
        });
        ex.store!.hasOrdersReadCover = () => answer !== 'late';
        return ex;
      };

      it.each([['late'], ['missing']] as const)('keeps the old stops while the read is %s', async (answer) => {
        const ex = reads([answer]);
        const { error, success } = await run(ex);
        expect(error).toMatchObject({ outcome: 'unknown', message: expect.stringMatching(/hasn't confirmed it/) });
        expect(error.message).toContain('47000 (a)');
        expect(ex.cancelOrders).not.toHaveBeenCalled();
        expect(success).toBe('');
      });

      it('removes them once a later read lists the new one', async () => {
        const ex = reads(['missing', 'listed']);
        expect((await run(ex)).value?.success).toBe(true);
        expect(ex.requestOrdersRead).toHaveBeenCalledTimes(2);
        expect(stopsOf(ex)).toEqual([['new', 50_000]]);
      });

      it('keeps them on an exchange whose reads prove nothing', async () => {
        const ex = makeExchange([pos()], [sized({ id: 'a' })], 'bitunix');
        vi.mocked(ex.requestOrdersRead!).mockRejectedValue(refusal('notSent', { kind: 'unsupported' }));
        const { error } = await run(ex);
        expect(error).toMatchObject({
          outcome: 'unknown',
          message: expect.stringMatching(/old stops stay: 47000 \(a\)/),
        });
        expect(ex.cancelOrders).not.toHaveBeenCalled();
      });
    });

    it.each([
      ['edited', [order({ id: 'sl' })], pos(), 'New stop accepted at 50000'],
      ['placed with none before', [], pos(), 'New stop accepted at 50000'],
      ['a take profit', [], pos({ entryPrice: 52_000 }), 'Take profit accepted at 52000'],
    ])('claims only acceptance where reads prove nothing: %s', async (_name, orders, position, says) => {
      const ex = makeExchange([position], orders, 'bitunix');
      vi.mocked(ex.requestOrdersRead!).mockRejectedValue(refusal('notSent', { kind: 'unsupported' }));
      const { value, success } = await run(ex);
      expect(value?.success).toBe(true);
      expect(success).toContain(says);
      expect(success).not.toMatch(/moved|placed/);
    });

    // Cancelling a waiting entry's stop cancels the entry on Bitunix (TEAL-1183).
    it("never moves or cancels a waiting entry's own stop, named only by its id", async () => {
      const entry = order({ id: 'e', type: OrderType.Limit, side: OrderSide.Buy, amount: 2, reduceOnly: false });
      for (const id of ['e__sl', 'e__stop_loss']) {
        const leg = order({ id, amount: 2 });
        const run = async (own: Order[]) => {
          const ex = makeExchange([pos()], [entry, leg, ...own]);
          expect((await cmd.execute(ctx(['be'], ex))).success).toBe(true);
          expect(ex.store!.orders).toEqual(expect.arrayContaining([entry, leg]));
          return ex;
        };

        const covering = order({ id: 'own' });
        const edited = await run([covering]);
        expect(edited.updateOrder).toHaveBeenCalledWith({ order: covering, update: { price: 50_000 } });
        expect(edited.cancelOrders).not.toHaveBeenCalled();

        const small = sized({ id: 'own' });
        const replaced = await run([small]);
        expect(replaced.updateOrder).not.toHaveBeenCalled();
        expect(replaced.cancelOrders).toHaveBeenCalledWith([small]);

        const bare = await run([]);
        expect(placed(bare)).toMatchObject({ triggerPrice: 50_000 });
        expect(bare.updateOrder).not.toHaveBeenCalled();
        expect(bare.cancelOrders).not.toHaveBeenCalled();
      }
    });

    it('names an old stop that could not be cancelled', async () => {
      const ex = makeExchange([pos()], [sized({ id: 'a' })]);
      vi.mocked(ex.cancelOrders!).mockRejectedValue(refusal('rejected'));
      const { error } = await run(ex);
      expect(error.message).toMatch(/new stop at 50000 is in place, but old stops may still be open: 47000 \(a\)/);
      expect(error.outcome).toBe('unknown');
    });

    it('ignores finished stops and one attached to an entry that has not filled', async () => {
      const entry = order({ id: 'e', type: OrderType.Limit, side: OrderSide.Buy, amount: 2, reduceOnly: false });
      const leg = order({ id: 'e__sl', parentId: 'e', amount: 2, reduceOnly: false });
      const ex = makeExchange([pos()], [order({ id: 'old', status: OrderStatus.Canceled }), entry, leg]);
      expect((await run(ex)).value?.success).toBe(true);
      expect(ex.cancelOrders).not.toHaveBeenCalled();
      expect(ex.updateOrder).not.toHaveBeenCalled();
      expect(placed(ex)).toMatchObject({ triggerPrice: 50_000, amount: 0 });
    });
  });

  describe('when break-even is beyond the market', () => {
    const underwater = (orders: Order[]) => makeExchange([pos({ entryPrice: 52_000 })], orders);

    it('places a take profit and keeps the stop', async () => {
      const ex = underwater([order({ id: 'sl' })]);
      const { value, success, warning } = await run(ex);
      expect(value?.success).toBe(true);
      expect(placed(ex)).toMatchObject({ type: OrderType.TakeProfit, triggerPrice: 52_000 });
      expect(ex.cancelOrders).not.toHaveBeenCalled();
      expect(ex.updateOrder).not.toHaveBeenCalled();
      expect(success).toContain('Take profit placed at 52000');
      expect(warning).toContain('Your stop stays: 47000 (sl)');
    });

    it('says there is no stop loss when there was none', async () => {
      expect((await run(underwater([]))).warning).toContain('The position has no stop loss');
    });

    it.each(['rejected', 'notSent', 'unknown'])('says the stop stays when the take profit is %s', async (outcome) => {
      const ex = underwater([order({ id: 'sl' })]);
      vi.mocked(ex.placeOrder!).mockRejectedValue(refusal(outcome));
      const { error } = await run(ex);
      expect(error).toMatchObject({
        outcome,
        message: expect.stringMatching(
          new RegExp(
            `take profit at 52000 was ${outcome === 'unknown' ? 'not confirmed' : 'refused'}.*stop stays: 47000 \\(sl\\): venue said no`,
          ),
        ),
      });
      expect(ex.cancelOrders).not.toHaveBeenCalled();
    });

    it('does not say the stop is missing when the take profit closed the position at once', async () => {
      const ex = underwater([order({ id: 'sl' })]);
      vi.mocked(ex.placeOrder!).mockImplementation(async () => {
        ex.store.orders = [];
        ex.store.positions = [];
        return ['new'];
      });
      const { value, success, warning } = await run(ex);
      expect(value?.success).toBe(true);
      expect(success).toContain('position has closed');
      expect(warning).toBe('');
    });

    // A reload can drop the position's row for a moment, which must not read as closed.
    it.each([
      ['a fresh read still shows it', { read: 'open' }, false],
      ['a fresh read fails', { read: 'fails' }, false],
      ['a fresh read skipped the symbol', { read: 'skipped' }, false],
      ['a fresh read shows it flat', { read: 'flat' }, true],
      ['the positions are not loaded and cannot be read', { loaded: {} }, false],
      ['the list is loaded but not proven complete', { loaded: { positions: true, positionsComplete: false } }, false],
      [
        'the list is out of date',
        { loaded: { positions: true, positionsComplete: true, positionsStale: true } },
        false,
      ],
      ['the list is proven complete', { loaded: { positions: true, positionsComplete: true } }, true],
    ])(
      'says the position closed only when that is proven: %s',
      async (_name, { read, loaded = { positions: true } }, closed) => {
        const ex = underwater([order({ id: 'sl' })]);
        const held = ex.store!.positions;
        ex.store!.loaded = loaded as never;
        vi.mocked(ex.placeOrder!).mockImplementation(async () => {
          ex.store!.positions = [];
          return ['new'];
        });
        if (read) {
          ex.capabilities = { freshPositions: true };
          ex.readPositions = vi.fn(async () => {
            if (read === 'fails') throw new Error('offline');
            if (read === 'open') ex.store!.positions = held;
            return { skipped: read === 'skipped' ? ['BTCUSDT'] : [], open: [] };
          });
        }
        const { value, error, success } = await run(ex);
        expect(success.includes('position has closed')).toBe(closed);
        if (closed) expect(value?.success).toBe(true);
        else expect(error).toMatchObject({ outcome: 'unknown' });
      },
    );

    it.each([
      ['was never complete', false],
      ['was complete until the send', true],
    ])('keeps the old stops, unconfirmed, when the row drops out of a list that %s', async (_name, before) => {
      const ex = makeExchange([pos()], [sized({ id: 'a' })]);
      ex.store!.loaded = { positions: true, positionsComplete: before } as never;
      vi.mocked(ex.placeOrder!).mockImplementation(async () => {
        ex.store!.loaded = { positions: true, positionsComplete: false } as never;
        ex.store!.positions = [];
        return ['new'];
      });
      const { error, success } = await run(ex);
      expect(success).toBe('');
      expect(error).toMatchObject({ outcome: 'unknown', message: expect.stringContaining('47000 (a)') });
      expect(ex.cancelOrders).not.toHaveBeenCalled();
    });

    it.each([
      ['its own id', 'new'],
      ['a suffixed id', 'new_tp'],
    ])('finds the new take profit by %s, not one that was already there', async (_name, id) => {
      const twin = order({ id: 'old-tp', type: OrderType.TakeProfit, price: 52_000 });
      const ex = underwater([twin]);
      vi.mocked(ex.placeOrder!).mockResolvedValue(['new']);
      expect((await run(ex)).error).toMatchObject({ outcome: 'unknown' });

      vi.mocked(ex.placeOrder!).mockImplementation(async () => {
        ex.store!.orders = [twin, order({ id, type: OrderType.TakeProfit, price: 52_000 })];
        return ['new'];
      });
      expect((await run(ex)).value?.success).toBe(true);
    });

    it('is not a success until the take profit is listed', async () => {
      const ex = underwater([order({ id: 'sl' })]);
      vi.mocked(ex.placeOrder!).mockResolvedValue(['new']);
      expect((await run(ex)).error).toMatchObject({
        outcome: 'unknown',
        message: expect.stringMatching(/hasn't confirmed it.*stays: 47000 \(sl\)/),
      });
    });
  });

  it('leaves the old stop alone when the new order cannot be prepared', async () => {
    const ex = makeExchange([pos()], [order({ id: 'sl' })]);
    ex.store.markets = [];
    await expect(cmd.execute(ctx(['be'], ex))).rejects.toThrow();
    expect(ex.cancelOrders).not.toHaveBeenCalled();
    expect(ex.updateOrder).not.toHaveBeenCalled();
  });
});

describe('BreakevenCommand on a spot exchange', () => {
  it.each(['bybitspot', 'kucoinspot', 'hyperliquidspot'])('refuses on %s and touches no order', async (name) => {
    const ex = makeExchange([pos()], [order({})], name, { isSpot: true });
    await expect(new BreakevenCommand().execute(ctx(['be'], ex))).rejects.toThrow('does not support Full');
    for (const send of [ex.placeOrder, ex.updateOrder, ex.cancelOrders]) expect(send).not.toHaveBeenCalled();
  });
});
