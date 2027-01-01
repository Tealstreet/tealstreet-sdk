import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MarginType, OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { CommandContext } from '../Command';
import { ensureCommandsRegistered, executeCommand } from '../CommandExecutor';
import { commandRegistry } from '../CommandRegistry';
import { MemoryPreprocessStore } from '../../preprocess/memoryStore';
import { preprocessCommand } from '../../preprocess/preprocess';
import type { ExchangeLike } from '../../types';
import { ChaseCommand } from './ChaseCommand';

/** TEAL-1156: a typed number is read whole or refused, in every slot of every command, on the CLI's own path. */

const startChase = vi.fn();
class RecordingChase extends ChaseCommand {
  override async chaseBuySellSymbol(_ctx: CommandContext, exchange: ExchangeLike, ...started: unknown[]) {
    const [symbol, side, size, reduceOnly, terminate] = started;
    startChase({
      symbol,
      side,
      contracts: this.parseSizeAndConvertIfUsd(exchange, String(symbol), String(size), true, undefined, 'balance'),
      reduceOnly,
      terminate,
    });
    return 'chase-id';
  }
}

const LAST = 2_000_000;
const order = (id: string, price: number) => ({
  id,
  symbol: 'BTCUSDT',
  status: OrderStatus.Open,
  type: OrderType.Limit,
  side: OrderSide.Buy,
  price,
  amount: 1,
  filled: 0,
  remaining: 1,
  reduceOnly: false,
  lastUpdate: price,
});

const store = new MemoryPreprocessStore();
beforeEach(() => {
  ensureCommandsRegistered();
  commandRegistry.register(new RecordingChase());
  startChase.mockClear();
  for (const name of ['x', 'y']) store.unsetVar(name);
});
afterEach(() => {
  commandRegistry.register(new ChaseCommand());
});

/** Runs a line as the REPL does and returns every write it made. */
async function run(line: string) {
  const writes: unknown[] = [];
  const record =
    (name: string) =>
    async (...input: unknown[]) => {
      writes.push([name, ...input]);
      return ['id'];
    };
  const orders: object[] = [order('order-1001', 1_900_000), order('order-1002', 1)];
  const exchange = {
    name: 'binance',
    store: {
      markets: [
        {
          id: 'BTCUSDT',
          symbol: 'BTCUSDT',
          base: 'BTC',
          quote: 'USDT',
          active: true,
          precision: { amount: 0.000001, price: 0.01 },
          limits: { amount: { min: 0, max: 1e12 }, leverage: { min: 1, max: 1e9 } },
        },
      ],
      tickers: [{ symbol: 'BTCUSDT', last: LAST, mark: LAST, bid: LAST, ask: LAST, index: LAST }],
      positions: [
        {
          symbol: 'BTCUSDT',
          side: PositionSide.Long,
          contracts: 5,
          entryPrice: LAST,
          notional: 5 * LAST,
          leverage: 1,
          marginType: MarginType.Cross,
          unrealizedPnl: 0,
          liquidationPrice: 0,
        },
      ],
      loaded: { positions: true, positionsComplete: true },
      orders,
      balance: { free: 1e9, used: 0, total: 1e9, upnl: 0 },
    },
    placeOrder: async (placed: object) => {
      // `be` succeeds only once the exchange lists its order.
      orders.push({ ...order('id', 0), ...placed });
      return record('place')(placed);
    },
    placeOrders: record('placeAll'),
    updateOrder: record('update'),
    cancelOrders: record('cancel'),
    setLeverage: record('leverage'),
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
  } as unknown as ExchangeLike;
  const adapter = {
    print: vi.fn(),
    printInfo: vi.fn(),
    printError: vi.fn(),
    printSuccess: vi.fn(),
    printWarning: vi.fn(),
  } as unknown as Parameters<typeof executeCommand>[4];
  let error: string | undefined;
  try {
    for (const step of preprocessCommand(line, { exchange, symbol: 'BTCUSDT', store }).steps) {
      const result = await executeCommand(step.command, 'BTCUSDT', 'a', exchange, adapter, undefined, store);
      if (result.taskAction) {
        const params = 'params' in result.taskAction ? result.taskAction.params : undefined;
        writes.push(['task', { ...params, createdAt: 0 }]);
      }
      if (!result.handled || result.success === false) error ??= result.error ?? 'unhandled';
    }
  } catch (thrown) {
    error = (thrown as Error).message;
  }
  writes.push(...startChase.mock.calls);
  startChase.mockClear();
  return { error, writes: JSON.parse(JSON.stringify(writes)) as unknown[] };
}

/** Every slot a trader types a number into. `#` is the number under test, after it a value the slot accepts. */
const SLOTS: [template: string, plain: string, grouped: string][] = [
  ['buy $#', '1234567', '1,234,567'],
  ['buy #$', '1234.5', '1,234.5'],
  ['sell $#', '1234567', '1,234,567'],
  ['buy $5000 at #', '1900000', '1,900,000'],
  ['buy $5000 at $#', '1900000.5', '1,900,000.5'],
  ['buy $5000 at +#', '1234.5', '1,234.5'],
  ['buy $5000 at $last -#', '1234.5', '1,234.5'],
  ['buy $5000 at $last-#', '1234.5', '1,234.5'],
  ['buy $5000 best stop #', '1900000', '1,900,000'],
  ['buy $5000 tp #', '2100000', '2,100,000'],
  ['close $#', '1234567', '1,234,567'],
  ['close all $#', '1234567', '1,234,567'],
  ['stop #', '1900000', '1,900,000'],
  ['stop at #', '1900000', '1,900,000'],
  ['stop sell $# at 1900000', '1234567', '1,234,567'],
  ['stop sell $5000 at 1900000 trigger #', '1900001', '1,900,001'],
  ['be #', '2100000', '2,100,000'],
  ['be +#', '1234.5', '1,234.5'],
  ['trail #', '1234.5', '1,234.5'],
  ['move order-1001 #', '1800000', '1,800,000'],
  ['move order-1001 +#', '1234.5', '1,234.5'],
  ['bump top 1 #', '1234.5', '1,234.5'],
  ['scale buy $# into 2 from 1800000 to 1900000', '1234567', '1,234,567'],
  ['scale buy $5000 into 2 from # to 1900000', '1800000', '1,800,000'],
  ['scale buy $5000 into 2 from 1800000 to #', '1900000', '1,900,000'],
  ['swarm buy $# into 2 reduce', '1234567', '1,234,567'],
  ['swarm buy $# into 2', '1234567', '1,234,567'],
  ['twap buy $# into 2 over 10', '1234567', '1,234,567'],
  ['twap buy $5000 into 2 over #', '1234.5', '1,234.5'],
  ['twap chase buy $# into 2 over 10', '1234567', '1,234,567'],
  ['chase buy $#', '1234567', '1,234,567'],
  ['chase buy $5000 to #', '2100000', '2,100,000'],
  ['chase buy $5000 to $#', '1234.5', '1,234.5'],
  ['cancel from # to 2000000', '1800000', '1,800,000'],
  ['cancel from 1800000 to #', '2000000', '2,000,000'],
  ['lev #', '1234.5', '1,234.5'],
  // Slots too small for grouping to be sensible; the plain form is the one checked.
  ['buy #%', '1.5', '1.5'],
  ['sell #% reduce', '1.5', '1.5'],
  ['close #%', '1.5', '1.5'],
  ['buy $5000 at +#%', '1.5', '1.5'],
  ['buy $5000 stop $last -#%', '1.5', '1.5'],
  ['stop at #%', '1.5', '1.5'],
  ['be +#%', '1.5', '1.5'],
  ['trail #%', '1.5', '1.5'],
  ['scale buy $5000 into # from 1800000 to 1900000', '3', '3'],
  ['swarm buy $5000 into #', '3', '3'],
  ['twap buy $5000 into # over 10', '3', '3'],
  ['twap buy $5000 duration=10m slices=#', '3', '3'],
  ['twap buy $5000 duration=#m', '3', '3'],
  ['twap chase buy $5000 into 2 over 10 timeout #% next', '30.5', '30.5'],
  ['chase buy $5000 to #%', '1.5', '1.5'],
  ['bump top # 5', '1', '1'],
  ['cancel top #', '1', '1'],
];
const fill = (template: string, number: string) => template.replace('#', number);

describe('a typed number in every command slot', () => {
  it.each(SLOTS)('%s takes a plain number, and grouping means the same', async (template, plain, grouped) => {
    const expected = await run(fill(template, plain));
    expect(expected.error).toBeUndefined();
    expect(expected.writes).not.toEqual([]);
    expect(await run(fill(template, grouped))).toEqual(expected);
  });

  it.each(SLOTS)('%s refuses a number it can only partly read, and writes nothing', async (template) => {
    for (const [number, message] of [
      ['1,5', 'Type 1.5 instead of 1,5'],
      ['0,5', 'Type 0.5 instead of 0,5'],
      ['87,500', '87,500 is unclear: type 87500 or 87.500'],
      ['1.234,5', 'Type 1234.5 instead of 1.234,5'],
      ['1,23,456', '"1,23,456" is not a number'],
    ]) {
      const line = fill(template, number);
      const result = await run(line);
      expect(result.writes, line).toEqual([]);
      expect(result.error, line).toContain(message);
    }
    for (const number of ['0.5abc', '1.2.3', '5x', '1e3x', '1_000']) {
      const line = fill(template, number);
      const result = await run(line);
      expect(result.writes, line).toEqual([]);
      expect(result.error, line).toBeDefined();
    }
  });
});

describe('a number typed into a variable', () => {
  it.each([
    ['set @x 1900000; buy $5000 at @x-100', 'set @x 1,900,000; buy $5000 at @x-100'],
    ['set @x 1900000; sets @y @x; buy $5000 at @y', 'set @x 1,900,000; sets @y @x; buy $5000 at @y'],
    ['sets @y 1900000; buy $5000 at @y', 'sets @y 1,900,000; buy $5000 at @y'],
    ['set @x 1900000; if (@x > 1) (lev 5)', 'set @x 1,900,000; if (@x > 1) (lev 5)'],
    ['if (price > 1900000) (lev 5)', 'if (price > 1,900,000) (lev 5)'],
  ])('%s', async (plain, grouped) => {
    // `if` and math read the store while the line is preprocessed, so the setters run first.
    const chain = async (line: string) => {
      const steps = line.split('; ');
      for (const step of steps.slice(0, -1)) expect((await run(step)).error).toBeUndefined();
      return run(steps[steps.length - 1]);
    };
    const expected = await chain(plain);
    expect(expected.error).toBeUndefined();
    expect(expected.writes).toHaveLength(1);
    expect(await chain(grouped)).toEqual(expected);
  });

  it.each(['1,5', '87,500', '0.5abc', '1900000 5', '1900000$', '5%'])(
    'refuses @x = %s in math, a live variable and a condition',
    async (value) => {
      for (const line of ['buy $5000 at @x*2', 'buy $5000 at @y', 'if (@x > 0) (lev 5)', 'if (2 > 1) (lev 5)']) {
        store.setVar('x', value);
        store.setLiveVar('y', '@x');
        const result = await run(line);
        expect(result.writes, line).toEqual([]);
        expect(result.error, line).toBeDefined();
      }
    },
  );

  it('keeps reading the exponent our own substitution writes for a tiny number', async () => {
    store.setVar('x', String(1e-7));
    store.setLiveVar('y', '@x');
    expect(await run('buy $5000 at $last-@x*10000000')).toMatchObject({ error: undefined });
    expect(await run('cancel from @y to 2')).toMatchObject({ writes: [['cancel', [{ id: 'order-1002' }]]] });
  });
});

describe('number settings outside the order commands', () => {
  it.each([
    ['fatfinger #', () => store.getFatfinger('BTCUSDT'), 1234.5],
    ['budget $#', () => store.getBudget(), 1234.5],
  ])('%s', async (template, read, value) => {
    await run(fill(template, '7'));
    for (const number of ['1,5', '87,500', '0.5abc']) {
      expect((await run(fill(template, number))).error, number).toBeDefined();
      expect(read(), number).toBe(7);
    }
    expect((await run(fill(template, '1,234.5'))).error).toBeUndefined();
    expect(read()).toBe(value);
    await run('unfatfinger all');
    await run('budget off');
  });

  it.each(['wait price > 87,500', 'if (price > 87,500) (lev 5)', 'sleep 87,500'])(
    '%s says what to type',
    async (line) => {
      expect(await run(line)).toMatchObject({ writes: [], error: expect.stringContaining('87,500 is unclear') });
    },
  );
});

describe('tokens with commas that are not numbers', () => {
  it('leaves symbol lists and order ids alone', async () => {
    expect((await run('cancel 1001,1002')).writes).toEqual([
      ['cancel', [expect.objectContaining({ id: 'order-1001' }), expect.objectContaining({ id: 'order-1002' })]],
    ]);
    expect((await run('buy BTC,1000PEPE $5')).error).toContain('1000PEPE');
  });
});
