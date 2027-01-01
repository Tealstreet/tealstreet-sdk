import type { SecondPosition } from '@tealstreet/safe-cex/src/store/secondPosition';
import type { ExchangeLike } from '../../types';

import {
  MarginType,
  OrderSide,
  OrderStatus,
  OrderType,
  PositionMode,
  PositionSide,
  type PlaceOrderOpts,
  type Position,
} from '@tealstreet/safe-cex/src/types';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { executeCommand } from '../CommandExecutor';

type LongRow = Pick<Position, 'id' | 'symbol' | 'side' | 'contracts' | 'positionMode' | 'marginType'>;
const market = (symbol: string) => ({
  reduceOnlyMarket: true,
  symbol,
  id: symbol,
  base: symbol.slice(0, -4),
  quote: 'USDT',
  precision: { amount: 1, price: 0.0001 },
  limits: { amount: { min: 1, max: 1e9 } },
});
const long = (symbol: string, contracts = 100): LongRow => ({
  id: `${symbol}:long`,
  symbol,
  side: PositionSide.Long,
  contracts,
  positionMode: PositionMode.Hedged,
});
const limit = (amount: number) => ({
  id: 'limit',
  symbol: 'XLMUSDT',
  type: OrderType.Limit,
  side: OrderSide.Sell,
  price: 0.2,
  amount,
  filled: 0,
  status: OrderStatus.Open,
  reduceOnly: true,
});

/** `fill` is how much of an accepted order the exchange really fills, 50 ms later. */
const fixture = ({
  positions = [long('XLMUSDT')],
  orders = [] as unknown[],
  mode = 'uta' as 'uta' | 'classic',
  fill = (amount: number) => amount,
  refuse = {} as Record<string, unknown>,
  /** What a fresh read answers from the exchange's `open` rows; absent: the venue has no such read. */
  read = undefined as undefined | ((open: ReturnType<typeof long>[]) => unknown),
  /** The store loses its rows and its proof when the close is sent, as in a resync. */
  resync = false,
  loaded = { positions: true, positionsComplete: true } as Record<string, boolean>,
  /** The store learns of a fill only when the command synchronizes it. */
  lag = false,
  /** Its markets take no reduce-only order, so a close is a plain one. */
  plain = false,
  /** OKX positions the list leaves out; each is listed once the one with its ID is gone. */
  second = [] as SecondPosition[],
} = {}) => {
  const store = {
    markets: ['XLMUSDT', 'ADAUSDT'].map((symbol) => ({ ...market(symbol), reduceOnlyMarket: !plain })),
    tickers: ['XLMUSDT', 'ADAUSDT'].map((symbol) => ({ symbol, last: 0.12, mark: 0.12 })),
    orders,
    positions,
    loaded,
  };
  let open = positions;
  let reread = false;
  const placeOrder = vi.fn(async (order: PlaceOrderOpts) => {
    if (refuse[order.symbol]) throw refuse[order.symbol];
    if (resync) Object.assign(store, { positions: [], loaded: { positions: true, positionsComplete: false } });
    setTimeout(() => {
      open = open
        .map((p) => (p.symbol === order.symbol ? { ...p, contracts: p.contracts - fill(order.amount) } : p))
        .filter((p) => p.contracts > 0);
      const next = second.filter(({ symbol }) => !open.some((p) => p.symbol === symbol));
      open = [...open, ...next.map((p) => ({ ...long(p.symbol, p.contracts), marginType: p.marginType }))];
      second = second.filter((p) => !next.includes(p));
      if ((!resync || reread) && !lag) store.positions = open;
    }, 50);
    return [`${order.symbol}-id`];
  });
  // As the engine: what a read left open is in the store when it resolves, and a skipped symbol keeps its old rows.
  const readPositions = vi.fn(async () => {
    const answer = (await read?.(open)) as { open?: typeof open; skipped?: string[] } | undefined;
    if (answer?.open)
      store.positions = [...answer.open, ...store.positions.filter((p) => answer.skipped?.includes(p.symbol))];
    reread = true;
    return answer;
  });
  const exchange = {
    name: 'bitget',
    bitgetAccountMode: mode,
    get secondPositions() {
      return second;
    },
    store,
    placeOrder,
    syncAccountState: () => {
      if (lag) store.positions = open;
    },
    ...(read && { capabilities: { freshPositions: true }, readPositions }),
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
  } as unknown as ExchangeLike;
  const printed: string[] = [];
  const print = (text: string | string[]) => printed.push(...[text].flat());
  const adapter = {
    print,
    printInfo: print,
    printError: print,
    printSuccess: print,
    printWarning: print,
  } as unknown as Parameters<typeof executeCommand>[4];
  return {
    placeOrder,
    readPositions,
    run: async (command: string) => {
      const running = executeCommand(command, 'XLMUSDT', 'account', exchange, adapter);
      await vi.runAllTimersAsync();
      return { result: await running, printed: printed.join('\n') };
    },
  };
};

// TEAL-1174: `close` said "Positions closed" with half the position still open.
describe('close claims success only when the position is gone', () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  it.each(['close', 'close 100%', 'close all'])('%s sends the whole position past a resting limit', async (command) => {
    const { run, placeOrder } = fixture({ orders: [limit(50)] });
    const { result } = await run(command);
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 100 }));
    expect(result.success).toBe(true);
  });

  const other: SecondPosition = {
    id: 'XLMUSDT:long',
    symbol: 'XLMUSDT',
    side: PositionSide.Long,
    marginType: MarginType.Isolated,
    contracts: 40,
  };
  // TEAL-1317: OKX holds cross and isolated apart. Once the listed one is closed the other takes its place.
  it.each([
    ['close', 'Positions closed', undefined],
    ['close', 'Positions closed', async (open: unknown[]) => ({ open, skipped: [] })],
    ['close all', 'Closed 1 open position(s)', undefined],
  ])('%s beside a second position closes the listed one and names the other', async (command, said, read) => {
    const { run, placeOrder } = fixture({
      positions: [{ ...long('XLMUSDT'), marginType: MarginType.Cross }],
      second: [other],
      read,
    });
    const { result, printed } = await run(command);
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 100 }));
    expect(result.success).toBe(true);
    expect(printed).toBe(`${said}\nYour other XLMUSDT long position (isolated, 40) is still open.`);
  });

  it('a partial close beside a second position says nothing of it: the listed one still stands for both', async () => {
    const { run } = fixture({ positions: [{ ...long('XLMUSDT'), marginType: MarginType.Cross }], second: [other] });
    const { result, printed } = await run('close 50%');
    expect(result.success).toBe(true);
    expect(printed).toBe('Partial close placed');
  });

  it.each([
    ['close 100%', 'Positions closed'],
    ['close 200%', 'Positions closed'],
    ['close all 100%', 'Closed 1 open position(s)'],
    ['close 70%', 'Partial close placed'],
    ['close all 70%', 'Partial close placed on 1 open position(s)'],
  ])('%s says "%s"', async (command, said) => {
    const { result, printed } = await fixture().run(command);
    expect(result.success).toBe(true);
    expect(printed).toBe(said);
  });

  it('close 100% never says closed or partial while it is unconfirmed', async () => {
    const { result, printed } = await fixture({ fill: () => 0, resync: true }).run('close 100%');
    expect(result.success).toBe(false);
    expect(printed).not.toMatch(/Positions closed|Partial close placed/);
  });

  it('synchronizes a store that lags before deciding from it', async () => {
    expect((await fixture({ lag: true }).run('close')).result.success).toBe(true);
  });

  it.each(['close', 'close all'])('%s fails, naming what is open, when a hold cuts the order', async (command) => {
    const { run, placeOrder } = fixture({ orders: [limit(50)], mode: 'classic' });
    const { result, printed } = await run(command);
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 50 }));
    expect(printed).toContain('Reduced from 100 to 50: 50 of your XLMUSDT position is reserved by 1 open close order');
    expect(printed).not.toMatch(/Positions closed|Closed 1/);
    expect(result).toMatchObject({
      success: false,
      error: expect.stringContaining('only partly closed: 50 of 100 is still open'),
      errorDetails: { outcome: 'unknown', partialOrderIds: ['XLMUSDT-id'], partialOrderCount: 1 },
    });
  });

  it('fails when the exchange fills less than it accepted', async () => {
    const { result } = await fixture({ fill: () => 60 }).run('close');
    expect(result.success).toBe(false);
    expect(result.error).toContain('only partly closed: 40 of 100 is still open');
  });

  it('is unknown, never retryable, when no fill is seen', async () => {
    const { run, placeOrder } = fixture({ fill: () => 0 });
    const { result } = await run('close');
    expect(result.error).toContain('we haven’t seen it fill. 100 may still be open');
    expect(result.errorDetails).toMatchObject({ outcome: 'unknown', partialOrderIds: ['XLMUSDT-id'] });
    expect(placeOrder).toHaveBeenCalledOnce();
  });

  it('never calls what is left 0, however small', async () => {
    const { result } = await fixture({ fill: () => 99.7 }).run('close');
    expect(result.error).toMatch(/partly closed: 0\.2\d* of 100 is still open/);
  });

  const answer = (open: unknown[]) => ({ skipped: [], open });
  const unconfirmed = {
    success: false,
    error: expect.stringContaining(
      'The close for XLMUSDT long was placed, but isn’t confirmed yet. It may still be open.',
    ),
    errorDetails: { outcome: 'unknown', partialOrderIds: ['XLMUSDT-id'] },
  };

  it.each(['close', 'close all'])('%s never takes a store emptied by a resync as closed', async (command) => {
    const { run, placeOrder } = fixture({ resync: true, fill: () => 0 });
    expect((await run(command)).result).toMatchObject(unconfirmed);
    expect(placeOrder).toHaveBeenCalledOnce();
  });

  it('asks the exchange, not the emptied store, where it can', async () => {
    const open = fixture({ resync: true, fill: () => 60, read: answer });
    expect((await open.run('close')).result.error).toContain('partly closed: 40 of 100 is still open');
    const gone = fixture({ resync: true, read: answer });
    expect((await gone.run('close')).result.success).toBe(true);
    // One read before the fill, for a hedge leg that may be missing, and one after it.
    expect(gone.readPositions).toHaveBeenCalledTimes(2);
  });

  it.each([
    ['fails', () => Promise.reject(new Error('down'))],
    ['hangs', () => new Promise(() => undefined)],
    ['has another shape', () => []],
    ['skipped the symbol', () => ({ skipped: ['XLMUSDT'], open: [] })],
  ])('is unconfirmed when the fresh read %s', async (_, read) => {
    const { run, placeOrder } = fixture({ read });
    expect((await run('close')).result).toMatchObject(unconfirmed);
    expect(placeOrder).toHaveBeenCalledOnce();
  });

  it('keeps an accepted close when a later symbol is refused', async () => {
    const { run } = fixture({
      positions: [long('XLMUSDT'), long('ADAUSDT')],
      refuse: { ADAUSDT: Object.assign(new Error('refused'), { outcome: 'notSent' }) },
    });
    const { result, printed } = await run('close XLMUSDT,ADAUSDT');
    expect(printed).toContain('ADAUSDT: refused');
    expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'rejected', partialOrderCount: 1 } });
  });

  it('shows a cut partial close, and still places it', async () => {
    const { run, placeOrder } = fixture({ orders: [limit(50)] });
    const { result, printed } = await run('close 70%');
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 50 }));
    expect(printed).toContain('Reduced from 70 to 50');
    expect(result.success).toBe(true);
  });

  it.each([
    [{ outcome: 'rejected' }, 'rejected'],
    [{}, 'unknown'],
  ])('a sweep with one refused leg (%o) is not a success', async (details, outcome) => {
    const { run } = fixture({
      positions: [long('XLMUSDT'), long('ADAUSDT')],
      refuse: { ADAUSDT: Object.assign(new Error('refused'), details) },
    });
    const { result } = await run('close all');
    expect(result).toMatchObject({ success: false, errorDetails: { outcome, partialOrderCount: 1 } });
  });

  it('a sweep nothing left is notSent', async () => {
    const { run, placeOrder } = fixture({ orders: [limit(100)], mode: 'classic' });
    const { result } = await run('close all');
    expect(placeOrder).not.toHaveBeenCalled();
    expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'notSent' } });
  });

  // A loaded table is not a complete one: a position missing from it may still be open.
  describe('on a list that is loaded but not proven complete', () => {
    const loaded = { positions: true, positionsComplete: false };

    it.each([
      ['close', 'No open position on XLMUSDT'],
      ['close short', 'No open short position on XLMUSDT'],
      ['close all', 'No open positions'],
      ['close longs', 'No open long positions'],
    ])('%s with nothing open takes a fresh read, not the list, as proof', async (command, said) => {
      const proven = fixture({ positions: [], loaded, read: answer });
      expect(await proven.run(command)).toMatchObject({ result: { success: true }, printed: said });
      for (const read of [undefined, () => undefined, () => ({ skipped: ['XLMUSDT'], open: [] })]) {
        const { run, placeOrder } = fixture({ positions: [], loaded, read });
        const { result, printed } = await run(command);
        expect(result).toMatchObject({ success: false, error: expect.stringContaining('may still be open') });
        expect(printed).not.toMatch(/No open|closed$/im);
        expect(placeOrder).not.toHaveBeenCalled();
      }
    });

    it.each([
      ['close', 'Only one side is listed on XLMUSDT'],
      ['close all', 'another position may still be open'],
      ['close longs', 'another long position may still be open'],
      ['close all 50%', 'another position may still be open'],
    ])('%s closes what is listed, then says others may be open', async (command, others) => {
      const { run, placeOrder } = fixture({ loaded });
      const { result } = await run(command);
      expect(placeOrder).toHaveBeenCalledOnce();
      expect(result).toMatchObject({
        success: false,
        error: expect.stringContaining(others),
        errorDetails: { outcome: 'unknown' },
      });
    });

    it('a fresh read settles whether others are open', async () => {
      const alone = fixture({ loaded, read: answer });
      expect((await alone.run('close all')).result.success).toBe(true);
      const missing = { loaded, read: (open: unknown[]) => ({ skipped: ['ADAUSDT'], open }) };
      const { run, placeOrder } = fixture(missing);
      const { result, printed } = await run('close all');
      expect(placeOrder).toHaveBeenCalledOnce();
      expect(printed).toContain('Closed 1 open position(s)');
      expect(result).toMatchObject({ success: false, error: expect.stringContaining('another position') });
      expect((await fixture(missing).run('close')).result.success).toBe(true);
    });

    it('names a failed close and the unproven list in one unknown result', async () => {
      const { result, printed } = await fixture({ loaded, fill: () => 60 }).run('close all');
      expect(printed).not.toContain('Closed 1');
      expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown', partialOrderCount: 1 } });
      expect(result.error).toContain('another position may still be open');
      expect(result.error).toContain('40');
      expect(result.error?.match(/Check your positions/g)).toHaveLength(1);
    });
  });

  // The engine keeps `positionsComplete` when the private stream drops: only `positionsStale` says the rows are old.
  describe('on a list that is out of date', () => {
    const loaded = { positions: true, positionsComplete: true, positionsStale: true };
    const oneway = { ...long('XLMUSDT'), positionMode: PositionMode.Oneway };
    const short = { ...oneway, side: PositionSide.Short };

    it.each(['close', 'close short', 'close all', 'close longs', 'close 50%'])(
      '%s never says nothing is open, unless the exchange does',
      async (command) => {
        const { result, printed } = await fixture({ positions: [], loaded }).run(command);
        expect(`${printed}${result.error}`).not.toContain('No open');
        expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
        expect(result.error).toContain("the position list couldn't be confirmed");
        expect(result.error).toContain('Nothing was closed');
        const asked = await fixture({ positions: [], loaded, read: answer }).run(command);
        expect(asked).toMatchObject({ result: { success: true }, printed: expect.stringContaining('No open') });
      },
    );

    it('a row gone from it is not a close', async () => {
      const { run, placeOrder } = fixture({ positions: [oneway], loaded });
      const { result, printed } = await run('close');
      expect(placeOrder).toHaveBeenCalledOnce();
      expect(result.error).toContain('isn’t confirmed yet');
      expect(printed).not.toContain('closed');
    });

    it.each(['close', 'close all'])('%s closes the side the exchange has now', async (command) => {
      let reads = 0;
      const read = () => answer(reads++ === 0 ? [short] : []);
      const { run, placeOrder } = fixture({ positions: [oneway], loaded, read });
      expect((await run(command)).result.success).toBe(true);
      expect(placeOrder.mock.calls.map(([order]) => order.side)).toEqual([OrderSide.Sell, OrderSide.Buy]);
    });

    it.each(['close 50%', 'close all 50%'])('%s sizes from what the exchange has now', async (command) => {
      const { run, placeOrder } = fixture({ positions: [oneway], loaded, read: () => answer([long('XLMUSDT', 40)]) });
      await run(command);
      expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 20 }));
    });

    // Past the position's size a plain order opens the other side.
    describe('where a close is a plain order', () => {
      const stale = { positions: [oneway], loaded, plain: true };

      it.each(['close', 'close long', 'close 100%', 'close all', 'close longs'])(
        '%s is sized from a read first',
        async (command) => {
          let reads = 0;
          const read = () => answer(reads++ === 0 ? [{ ...oneway, contracts: 40 }] : []);
          const { run, placeOrder } = fixture({ ...stale, read });
          expect((await run(command)).result.success).toBe(true);
          expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 40 }));
        },
      );

      it.each([
        ['close', 'No open position on XLMUSDT'],
        ['close long', 'No open long position on XLMUSDT'],
        ['close all', 'No open positions'],
      ])('%s sends nothing once the exchange has it closed', async (command, said) => {
        const { run, placeOrder } = fixture({ ...stale, read: () => answer([]) });
        expect(await run(command)).toMatchObject({ result: { success: true }, printed: said });
        expect(placeOrder).not.toHaveBeenCalled();
      });

      it.each(['close', 'close 50%', 'close all', 'close all 50%'])(
        '%s sends nothing once the position is on the other side',
        async (command) => {
          const { run, placeOrder } = fixture({ ...stale, read: () => answer([short]) });
          expect((await run(command)).result).toMatchObject({
            success: false,
            error: expect.stringContaining('Your XLMUSDT position is now short, so the close wasn’t sent.'),
            errorDetails: { outcome: 'notSent' },
          });
          expect(placeOrder).not.toHaveBeenCalled();
        },
      );

      it.each(
        ['close', 'close long', 'close 50%', 'close all', 'close all 50%'].flatMap((command) => [
          [command, 'fails', () => Promise.reject(new Error('down')), 'down.'] as const,
          [command, 'hangs', () => new Promise(() => undefined), 'the exchange didn’t answer in time.'] as const,
          [command, 'has another shape', () => ({}), 'Invalid positions read result.'] as const,
          [
            command,
            'leaves it out',
            () => ({ skipped: ['XLMUSDT'], open: [] }),
            'the exchange’s answer left it out.',
          ] as const,
        ]),
      )('%s is not sent, and says why, when the read %s', async (command, _, read, cause) => {
        const { run, placeOrder } = fixture({ ...stale, read });
        const { result, printed } = await run(command);
        expect(`${result.error}${printed}`).toContain(
          `Couldn’t read your XLMUSDT position, so the close wasn’t sent: ${cause}`,
        );
        // A sweep whose list left a symbol out can't say nothing else is open.
        const others = cause.includes('left it out') && command.includes('all');
        expect(result).toMatchObject({ success: false, errorDetails: { outcome: others ? 'unknown' : 'notSent' } });
        expect(placeOrder).not.toHaveBeenCalled();
      });

      it('sends at once from a current list, and where the exchange has no such read', async () => {
        const down = () => Promise.reject(new Error('down'));
        const current = { positions: true, positionsComplete: true };
        for (const options of [{ ...stale, loaded: current, read: down }, stale]) {
          const { run, placeOrder } = fixture(options);
          await run('close');
          expect(placeOrder).toHaveBeenCalledOnce();
        }
      });
    });
  });

  // A part of an old size is wrong, and can be the whole position.
  describe('a part of a position on a list that is out of date', () => {
    const loaded = { positions: true, positionsComplete: true, positionsStale: true };
    const oneway = { ...long('XLMUSDT'), positionMode: PositionMode.Oneway };
    const unread = [
      ['failed', () => Promise.reject(new Error('down')), 'down.'],
      ['hanging', () => new Promise(() => undefined), 'the exchange didn’t answer in time.'],
      ['partial', () => ({ skipped: ['XLMUSDT'], open: [] }), 'the exchange’s answer left it out.'],
      ['missing', undefined, 'the position list is out of date.'],
    ] as const;
    const parts = ['close 50%', 'close long 50%', 'close $5', 'close all 50%', 'close longs 50%'];

    it.each(unread.flatMap(([kind, read, cause]) => parts.map((command) => [command, kind, read, cause] as const)))(
      '%s is not sent after a %s read',
      async (command, kind, read, cause) => {
        const { run, placeOrder } = fixture({ positions: [oneway], loaded, read });
        const { result, printed } = await run(command);
        expect(placeOrder).not.toHaveBeenCalled();
        expect(result.success).toBe(false);
        expect(`${result.error}${printed}`).toContain(
          `Couldn’t read your XLMUSDT position, so the close wasn’t sent: ${cause}`,
        );
        // A sweep whose list left a symbol out can't say nothing else is open.
        const others = kind === 'partial' && /all|longs/.test(command);
        expect(result.errorDetails).toMatchObject({ outcome: others ? 'unknown' : 'notSent' });
      },
    );

    it.each(unread.flatMap(([kind, read]) => ['close 100%', 'close all 100%'].map((c) => [c, kind, read] as const)))(
      '%s is still sent after a %s read',
      async (command, _, read) => {
        const { run, placeOrder } = fixture({ positions: [oneway], loaded, read });
        const { result } = await run(command);
        expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 100 }));
        expect(result.success).toBe(false);
      },
    );
  });

  it.each(['close', 'close all'])('%s takes a later read as proof when the first one failed', async (command) => {
    let reads = 0;
    const read = (open: unknown[]) => (reads++ === 0 ? undefined : answer(open));
    const { result } = await fixture({ read }).run(command);
    expect(result).toMatchObject({ success: true });
  });

  it('a position the later read adds is not called closed', async () => {
    let reads = 0;
    const read = () => (reads++ === 0 ? undefined : answer([long('ADAUSDT')]));
    const { result } = await fixture({ read }).run('close all');
    expect(result).toMatchObject({ success: false, error: expect.stringContaining('another position') });
  });

  it.each(['close', 'close 100%', 'close all 100%', 'close 100%pos'])(
    '%s says what a rounded size left',
    async (command) => {
      const { run, placeOrder } = fixture({ positions: [long('XLMUSDT', 100.3)] });
      const { result, printed } = await run(command);
      expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 100 }));
      expect(printed).not.toContain('Partial close placed');
      expect(result.error).toMatch(/only partly closed: 0\.\d+ of 100/);
    },
  );

  it('names the positions it did not try after a refused one', async () => {
    const both = [long('XLMUSDT'), { ...long('ADAUSDT'), side: PositionSide.Short }, long('ADAUSDT')];
    const { run, placeOrder } = fixture({
      positions: both,
      refuse: { ADAUSDT: Object.assign(new Error('refused'), { outcome: 'rejected' }) },
    });
    const { result, printed } = await run('close XLMUSDT,ADAUSDT');
    expect(placeOrder).toHaveBeenCalledTimes(2);
    expect(printed).toContain('ADAUSDT: not sent');
    expect(result.error).toContain('2 position(s) not closed.');
  });

  it.each([
    ['is open again', { skipped: [], open: [long('XLMUSDT')] }],
    ['is left out of the last read', { skipped: ['XLMUSDT'], open: [] }],
  ])('does not count a side seen flat that %s when the other one closes', async (_, final) => {
    const xlm = long('XLMUSDT');
    const ada = long('ADAUSDT');
    const reads = [{ skipped: [], open: [xlm, ada] }, { skipped: [], open: [ada] }, final];
    const { run, placeOrder } = fixture({
      positions: [xlm, ada],
      mode: 'uta',
      read: () => (reads.length > 1 ? reads.shift() : reads[0]),
    });
    const { result, printed } = await run('close XLMUSDT,ADAUSDT');
    expect(placeOrder).toHaveBeenCalledTimes(2);
    expect(printed).not.toContain('Positions closed');
    expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
    expect(result.error).toContain('XLMUSDT long');
  });

  it('says so when the position grew instead', async () => {
    const { result } = await fixture({ fill: () => -50 }).run('close');
    expect(result.error).toContain('Your XLMUSDT long is still open, and larger than before: 150, up from 100.');
  });
});
