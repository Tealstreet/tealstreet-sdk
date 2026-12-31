import { describe, expect, it, vi } from 'vitest';
import {
  MarginType,
  OrderSide,
  PositionMode,
  PositionSide,
  type Market,
  type PlaceOrderOpts,
  type Position,
} from '@tealstreet/safe-cex/src/types';
import { executeCommand } from '../commands/CommandExecutor';
import { CommandCategory, type CommandContext, type CommandResult } from '../commands/Command';
import { TradingBaseCommand } from '../commands/trading/TradingBaseCommand';
import { MemoryPreprocessStore } from '../preprocess/memoryStore';
import { preprocessCommand } from '../preprocess/preprocess';
import { add } from '@tealstreet/safe-cex/src/utils/safe-math';
import { prepareCliOrder } from './prepareCliOrder';
import { BUY_SELL_MODIFIERS, CLOSE_SELECTOR_WORDS } from './orderTokens';
import { resolveMarketSymbol } from '../utils/resolveMarketSymbol';
import type { ExchangeLike } from '../types';
import {
  classifyOrderCommand,
  type ClassifiedOrderAction,
  type OrderCommandRefusalReason,
  type OrderSize,
  type PriceSpec,
} from './orderCommandAllowlist';

/**
 * The classifier against the CLI itself. Every generated command goes through
 * the CLI's own path (preprocess, `executeCommand`, the command), and:
 *  - a classified command must place exactly the orders its actions describe;
 *  - a command refused for its grammar must be refused by the CLI too.
 * Refusals a trigger adds on purpose (no focused symbol, one market per action,
 * the anchors and commands it does not carry, a lowercase modifier word read as
 * the leading market) are stricter than the CLI.
 */

// This compares the orders sent; the mock's positions never move, so do not wait for them to close.
vi.mock('./confirmClosed', async (original) => ({
  ...(await original<typeof import('./confirmClosed')>()),
  confirmClosed: vi.fn(async () => ({})),
}));

const TICKERS: Record<string, { symbol: string; last: number; bid: number; ask: number; mark: number; index: number }> =
  {
    BTCUSDT: { symbol: 'BTCUSDT', last: 50_000, bid: 49_990, ask: 50_010, mark: 50_005, index: 50_001 },
    ETHUSDT: { symbol: 'ETHUSDT', last: 3_000, bid: 2_999, ask: 3_001, mark: 3_000.5, index: 3_000.25 },
    // Markets whose base is spelled like a buy/sell modifier, where a case slip would pick a market.
    REDUCEUSDT: { symbol: 'REDUCEUSDT', last: 2, bid: 1.99, ask: 2.01, mark: 2, index: 2 },
    POUSDT: { symbol: 'POUSDT', last: 5, bid: 4.99, ask: 5.01, mark: 5, index: 5 },
    // And like close selectors.
    LONGUSDT: { symbol: 'LONGUSDT', last: 1, bid: 0.99, ask: 1.01, mark: 1, index: 1 },
    SHORTUSDT: { symbol: 'SHORTUSDT', last: 1, bid: 0.99, ask: 1.01, mark: 1, index: 1 },
    ALLUSDT: { symbol: 'ALLUSDT', last: 1, bid: 0.99, ask: 1.01, mark: 1, index: 1 },
    LONGSUSDT: { symbol: 'LONGSUSDT', last: 1, bid: 0.99, ask: 1.01, mark: 1, index: 1 },
    // A half-tick offset here rounds a tick apart under float and decimal addition.
    TICKUSDT: { symbol: 'TICKUSDT', last: 0.03, bid: 0.03, ask: 0.04, mark: 0.03, index: 0.03 },
  };

function position(side: PositionSide, contracts: number, positionMode = PositionMode.OneWay): Position {
  return {
    id: `pos-${side}`,
    symbol: 'BTCUSDT',
    side,
    entryPrice: 50_000,
    notional: contracts * 50_000,
    leverage: 1,
    marginType: MarginType.Cross,
    positionMode,
    unrealizedPnl: 0,
    contracts,
    liquidationPrice: 0,
  } as Position;
}

const MARKETS = [
  { id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 } },
  { id: 'ETHUSDT', symbol: 'ETHUSDT', base: 'ETH', quote: 'USDT', precision: { amount: 0.01, price: 0.01 } },
  { id: 'REDUCEUSDT', symbol: 'REDUCEUSDT', base: 'REDUCE', quote: 'USDT', precision: { amount: 1, price: 0.0001 } },
  { id: 'POUSDT', symbol: 'POUSDT', base: 'PO', quote: 'USDT', precision: { amount: 1, price: 0.0001 } },
  ...['LONG', 'SHORT', 'ALL', 'LONGS'].map((base) => ({
    id: `${base}USDT`,
    symbol: `${base}USDT`,
    base,
    quote: 'USDT',
    precision: { amount: 1, price: 0.0001 },
  })),
  { id: 'TICKUSDT', symbol: 'TICKUSDT', base: 'TICK', quote: 'USDT', precision: { amount: 1, price: 0.01 } },
] as unknown as Market[];

/** The listing the CLI resolves written symbols against, through the shared resolver. */
const CATALOG = { name: 'binance', store: { markets: MARKETS } } as unknown as ExchangeLike;

/** The resident's resolver stands in as the CLI's: the symbol as written, matched to a listed market. */
const resolveSymbol = (written: string): string => {
  const symbol = resolveMarketSymbol(CATALOG, written);
  if (symbol === undefined) throw new Error(`noMarket ${written}`);
  return symbol;
};

function makeExchange(positions: Position[]): ExchangeLike {
  return {
    name: 'binance',
    store: {
      markets: MARKETS,
      tickers: Object.values(TICKERS),
      orders: [],
      positions,
      loaded: { positions: true, positionsComplete: true },
      balance: { free: 1000, used: 0, total: 1000, upnl: 0 },
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    placeOrder: vi.fn().mockResolvedValue(['order-1']),
  } as unknown as ExchangeLike;
}

const adapter = {
  print: vi.fn(),
  printInfo: vi.fn(),
  printError: vi.fn(),
  printSuccess: vi.fn(),
  printWarning: vi.fn(),
} as unknown as Parameters<typeof executeCommand>[4];

type PlacedOrder = Record<string, unknown>;
const project = (order: PlacedOrder): PlacedOrder =>
  Object.fromEntries(
    ['symbol', 'side', 'type', 'reduceOnly', 'timeInForce', 'price', 'stopLoss', 'takeProfit', 'amount']
      .filter((key) => order[key] !== undefined)
      .map((key) => [key, typeof order[key] === 'number' ? Number((order[key] as number).toFixed(8)) : order[key]]),
  );

// The CLI reads anchors from the focused symbol and a trigger from the order's market, so
// the CLI runs focused on the classified market: that is the one difference on purpose.
async function runCli(
  line: string,
  positions: Position[],
  focus: string,
): Promise<{ success: boolean; orders: PlacedOrder[] }> {
  const exchange = makeExchange(positions);
  const store = new MemoryPreprocessStore();
  let success = true;
  try {
    const { steps } = preprocessCommand(line, { exchange, symbol: focus, store });
    for (const step of steps) {
      const result = await executeCommand(step.command, focus, 'parity', exchange, adapter, undefined, store);
      if (!result.handled || result.success === false) {
        success = false;
        break;
      }
    }
  } catch {
    success = false;
  }
  const calls = (exchange.placeOrder as unknown as { mock: { calls: [PlacedOrder][] } }).mock.calls;
  return { success, orders: calls.map(([order]) => project(order)) };
}

/** The CLI's own converter, fed the classified size. */
class SizeConverter extends TradingBaseCommand {
  readonly name = 'parity-size';
  readonly description = '';
  readonly category = CommandCategory.Trading;
  readonly aliases: string[] = [];
  readonly examples: string[] = [];
  async execute(_ctx: CommandContext): Promise<CommandResult> {
    return this.success();
  }
  override sizingSide(...args: Parameters<TradingBaseCommand['sizingSide']>) {
    return super.sizingSide(...args);
  }
  convert(
    exchange: ExchangeLike,
    symbol: string,
    size: OrderSize,
    side: PositionSide | undefined,
    price?: number,
    closing = false,
  ) {
    // A USD size goes straight to the notional conversion: `${usd}` turns exponential at 1e21.
    if (size.kind === 'usd') return this.notionalToSize(exchange, symbol, size.usd, price, false, closing);
    const token = `${size.percent}${size.scope === 'balance' ? '%bal' : '%pos'}`;
    return this.parseSizeAndConvertIfUsd(exchange, symbol, token, true, side, size.defaultScope, price);
  }
}
const converter = new SizeConverter();

/** What the resident does with a price: resolve it on the order's market, and refuse one at or below zero. */
function resolvePrice(spec: PriceSpec, symbol: string): number {
  const base = spec.kind === 'absolute' ? spec.price : TICKERS[symbol][spec.anchor];
  const offset = spec.kind === 'relative' ? spec.offset : undefined;
  const price = !offset
    ? base
    : offset.kind === 'percent'
      ? base + base * (offset.percent / 100)
      : add(base, offset.amount);
  if (!(price > 0) || !Number.isFinite(price)) throw new Error(`price ${price} is not positive`);
  return price;
}

/** The orders a classification describes, on this account. */
function expectedOrders(actions: ClassifiedOrderAction[], positions: Position[]): PlacedOrder[] {
  const exchange = makeExchange(positions);
  const positive = (amount: number) => {
    if (!(amount > 0)) throw new Error('size rounds to zero');
    return amount;
  };
  // Tick rounding and the order policy are the CLI's own, as the resident's prepare is.
  const prepared = (order: PlacedOrder) =>
    project(prepareCliOrder(exchange, order as unknown as PlaceOrderOpts) as unknown as PlacedOrder);
  return actions.flatMap((action): PlacedOrder[] => {
    if (action.kind === 'order') {
      const symbol = resolveSymbol(action.symbol);
      const side = action.side === 'buy' ? OrderSide.Buy : OrderSide.Sell;
      const price =
        action.entry.kind === 'limit'
          ? resolvePrice(action.entry.price, symbol)
          : action.entry.kind === 'best'
            ? side === OrderSide.Buy
              ? TICKERS[symbol].bid
              : TICKERS[symbol].ask
            : undefined;
      const sizedOn = converter.sizingSide(exchange, symbol, side, action.reduceOnly);
      return [
        prepared({
          symbol,
          side,
          type: price === undefined ? 'market' : 'limit',
          reduceOnly: action.reduceOnly,
          timeInForce: price === undefined ? undefined : action.postOnly ? 'PostOnly' : 'GoodTillCancel',
          price,
          stopLoss: action.stopLoss && resolvePrice(action.stopLoss, symbol),
          takeProfit: action.takeProfit && resolvePrice(action.takeProfit, symbol),
          amount: positive(converter.convert(exchange, symbol, action.size, sizedOn, price, action.reduceOnly)),
        }),
      ];
    }
    const target =
      action.target.kind === 'symbol'
        ? { ...action.target, symbol: resolveSymbol(action.target.symbol) }
        : action.target;
    const targets = positions.filter(
      (p) =>
        p.contracts !== 0 &&
        (target.kind === 'all' ||
          (target.kind === 'longs' && p.side === PositionSide.Long) ||
          (target.kind === 'shorts' && p.side === PositionSide.Short) ||
          (target.kind === 'symbol' && p.symbol === target.symbol && (!target.side || p.side === target.side))),
    );
    // A sized close on a symbol holding both legs needs a side (CloseCommand refuses it).
    if (target.kind === 'symbol' && action.size && targets.length > 1) throw new Error('two legs, no side');
    return targets.map((p) =>
      prepared({
        symbol: p.symbol,
        side: p.side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
        type: 'market',
        reduceOnly: true,
        amount: action.size
          ? Math.min(converter.convert(exchange, p.symbol, action.size, p.side), p.contracts)
          : p.contracts,
      }),
    );
  });
}

// Refusals the CLI must share. The rest are a trigger's own (see the file comment).
const GRAMMAR_REFUSALS = new Set<OrderCommandRefusalReason>([
  'unknownArgument',
  'invalidSize',
  'missingSize',
  'invalidPrice',
  'missingPrice',
  'duplicateModifier',
  'conflictingModifiers',
]);

const ACCOUNTS: Record<string, Position[]> = {
  long: [position(PositionSide.Long, 1)],
  short: [position(PositionSide.Short, 1)],
  flat: [],
  hedge: [position(PositionSide.Long, 1, PositionMode.Hedge), position(PositionSide.Short, 0.5, PositionMode.Hedge)],
};
const ACCOUNT_NAMES = Object.keys(ACCOUNTS);

const focusOf = (actions: ClassifiedOrderAction[]): string => {
  for (const action of actions) {
    const written =
      action.kind === 'order' ? action.symbol : action.target.kind === 'symbol' ? action.target.symbol : '';
    const symbol = written && resolveMarketSymbol(CATALOG, written);
    if (symbol) return symbol;
  }
  return 'BTCUSDT';
};

/**
 * A keyword the CLI reads as a listed market, where a trigger refuses rather than guess: `buy po 2%`
 * buys POUSDT, and `close BTCUSDT long` also closes LONGUSDT. Only ever excuses a trigger's refusal.
 */
function keywordAsMarket(line: string): boolean {
  const [verb, ...rest] = line.split(/[ \t]+/);
  const listed = (token: string) => resolveMarketSymbol(CATALOG, token) !== undefined;
  if (['close', 'c'].includes(verb.toLowerCase())) {
    return rest.some((token, index) => index >= 1 && CLOSE_SELECTOR_WORDS.includes(token) && listed(token));
  }
  return (BUY_SELL_MODIFIERS as readonly string[]).includes(rest[0] ?? '') && listed(rest[0]);
}

async function compare(line: string, account: string): Promise<string | undefined> {
  const positions = ACCOUNTS[account];
  const classified = classifyOrderCommand(line);
  const cli = await runCli(line, positions, classified.ok ? focusOf(classified.actions) : 'BTCUSDT');
  if (classified.ok) {
    let expected: PlacedOrder[];
    try {
      expected = expectedOrders(classified.actions, positions);
    } catch (error) {
      // The account cannot place it (no such market, no position to size from, a zero size,
      // a price at or below zero): the CLI must refuse.
      return cli.success
        ? `${account}: CLI sized what the account cannot (${(error as Error).message}): ${line}`
        : undefined;
    }
    if (!cli.success) return `${account}: classified, CLI refused: ${line}`;
    if (JSON.stringify(cli.orders) !== JSON.stringify(expected)) {
      return `${account}: orders differ for ${line}\n  cli:      ${JSON.stringify(cli.orders)}\n  expected: ${JSON.stringify(expected)}`;
    }
    return undefined;
  }
  // A refusal only has to stop an order: on a flat account `close BTCUSDT 0%` succeeds by placing nothing.
  if (GRAMMAR_REFUSALS.has(classified.refusal.reason) && cli.orders.length > 0 && !keywordAsMarket(line)) {
    return `${account}: refused ${classified.refusal.reason}, CLI accepted: ${line}`;
  }
  return undefined;
}

// A deterministic generator, so a failure names a reproducible command.
function generator(seed: number) {
  let state = seed >>> 0;
  const next = () => {
    state = (state * 1664525 + 1013904223) >>> 0;
    return state / 2 ** 32;
  };
  return <T>(items: readonly T[]): T => items[Math.floor(next() * items.length)];
}

// Thousands of CLI runs: past vitest's 5 s default on a loaded CI runner (5.3 s, run 49633128672).
const GENERATED_CORPUS_TIMEOUT_MS = 60_000;

const VERBS = ['buy', 'sell', 'b', 's', 'close', 'c', 'BUY', 'Sell', 'Close'];
const HUGE = '9'.repeat(320);
const BUY_SELL_TOKENS = [
  // Every shared modifier, so one added to the CLI is generated here without a hand edit.
  ...BUY_SELL_MODIFIERS,
  'BTCUSDT',
  'BTCUSDT',
  'ETHUSDT',
  '+5%bal',
  '+5%pos',
  '$1,234.5',
  '1,000,000$',
  '$1,5',
  '49,000',
  '49,000.5',
  '$last +1,234.5',
  '$last +1,234',
  'PO',
  'AT',
  'Reduce',
  'REDUCE',
  'Po',
  'TP',
  'Stop',
  'BEST',
  'reduceusdt',
  '$last -100%',
  '$bid -200%',
  '$ask -60000',
  `+${HUGE}`,
  `${HUGE}%`,
  `$last +${HUGE}%`,
  '0%',
  '$100',
  '100$',
  '50%',
  '20%bal',
  '50%pos',
  '+5%',
  '$0',
  '0.01',
  'at',
  'at',
  'stop',
  'tp',
  'po',
  'reduce',
  'best',
  '49000',
  '51000',
  '$49000',
  '+100',
  '2%',
  '$last',
  '$bid',
  '+5',
  '-1%',
  'foo',
  'sl=49000',
];
const CLOSE_TOKENS = [
  'ETHUSDT',
  '0%',
  '$0',
  '+5%bal',
  '$1,234.5',
  '$87,500',
  'LONG',
  'Longs',
  'BTCUSDT',
  'long',
  'short',
  'longs',
  'shorts',
  'all',
  'allpos',
  '$100',
  '50%',
  '200%',
  '25%pos',
  '0.5',
  'foo',
];

describe('classifier and CLI agree', () => {
  it.each([
    'buy $100 BTCUSDT',
    'sell 100$ BTCUSDT',
    'buy BTCUSDT $100 at 48210.5 po',
    'buy $100 at 48210.5 po BTCUSDT',
    'buy BTCUSDT $100 at 48210.5 po stop $last -1%',
    'buy $100 at 48210.5 po stop $last -1% BTCUSDT',
    'buy $100 BTCUSDT at 48210.5 po',
    'buy $100 BTCUSDT at 48210.5 po stop $last -1%',
    'close longs; buy $500 BTCUSDT',
    'buy 20%bal BTCUSDT stop $bid -2% tp $ask +2%',
    'sell 50% BTCUSDT reduce',
    'buy 50% BTCUSDT reduce',
    'sell BTCUSDT $100 best po',
    'close BTCUSDT 50%',
    'close long BTCUSDT $10000',
    'close all 200%',
    'buy BTCUSDT 0.01',
    'buy $100 BTCUSDT stop -1%',
    'buy TICKUSDT $100 at +0.005',
    'buy TICKUSDT $100 at $last +0.005',
    'sell TICKUSDT $100 stop $last +0.005 tp $bid -0.005',
    'sell TICKUSDT $100 stop +0.005 tp -0.005',
  ])('%s', async (line) => {
    for (const account of Object.keys(ACCOUNTS)) expect(await compare(line, account)).toBeUndefined();
  });

  // Token soup: mostly refusals, which must be the CLI's refusals too.
  it(
    'on generated token soup',
    async () => {
      const pick = generator(566);
      const failures: string[] = [];
      for (let i = 0; i < 1500; i++) {
        const verb = pick(VERBS);
        const vocabulary = verb === 'close' || verb === 'c' ? CLOSE_TOKENS : BUY_SELL_TOKENS;
        const length = 1 + pick([0, 1, 2, 3, 4, 5, 6]);
        const line = [verb, ...Array.from({ length }, () => pick(vocabulary))].join(' ');
        const failure = await compare(line, pick(ACCOUNT_NAMES));
        if (failure) failures.push(failure);
      }
      expect(failures).toEqual([]);
    },
    GENERATED_CORPUS_TIMEOUT_MS,
  );

  // Well-formed parts in random order, then sometimes one mutation: mostly acceptances.
  it(
    'on generated orders',
    async () => {
      const pick = generator(656);
      const failures: string[] = [];
      let classified = 0;
      const prices = [
        '49000',
        '51000',
        '$49500.5',
        '+100',
        '2%',
        '$last',
        '$last -1%',
        '$bid +5',
        '$ask -0.5%',
        '$mark',
        '$index +1%',
        '$last -100%',
        '$ask -60000',
        `$bid +${HUGE}%`,
      ];
      for (let i = 0; i < 2000; i++) {
        const buySell = pick([true, true, false]);
        const parts: string[][] = [];
        let head: string[];
        if (buySell) {
          head = [pick(['buy', 'sell', 'b', 's'])];
          const size = pick(['$100', '100$', '$2500', '20%', '20%bal', '50%pos', '+5%', '+5%bal', '+5%pos']);
          const symbol = pick(['BTCUSDT', 'BTCUSDT', 'ETHUSDT', 'REDUCE', 'Po', 'POUSDT']);
          const leading = pick([true, false]);
          if (leading) head.push(symbol, size);
          else head.push(size);
          const entry = pick(['market', 'at', 'best']);
          if (entry === 'at') parts.push(['at', pick(prices)]);
          if (entry === 'best') parts.push(['best']);
          if (entry !== 'market' && pick([true, false])) parts.push(['po']);
          const reduce = pick([false, false, true]);
          if (reduce) parts.push(['reduce']);
          // Mostly without legs on a reduce-only order, which the CLI refuses: keep that refusal sampled.
          const legs = !reduce || pick([false, false, false, false, true]);
          if (legs && pick([true, false])) parts.push(['stop', pick(prices)]);
          if (legs && pick([true, false, false])) parts.push(['tp', pick(prices)]);
          if (!leading) parts.push([symbol]);
        } else {
          head = [pick(['close', 'c'])];
          const selector = pick([
            '',
            'long',
            'short',
            'longs',
            'shorts',
            'all',
            'allpos',
            'LONG',
            'Short',
            'LONGS',
            'All',
          ]);
          if (selector) head.push(selector);
          if (!['longs', 'shorts', 'all', 'allpos'].includes(selector.toLowerCase()) || pick([false, false, true]))
            parts.push([pick(['BTCUSDT', 'BTCUSDT', 'LONG', 'short', 'SHORT', 'ALL'])]);
          if (pick([true, false])) parts.push([pick(['$100', '50%', '200%', '25%pos', '30%bal'])]);
        }
        for (let j = parts.length - 1; j > 0; j--) {
          const k = Math.floor(pick([0, 0.2, 0.4, 0.6, 0.8, 0.99]) * (j + 1));
          [parts[j], parts[k]] = [parts[k], parts[j]];
        }
        const tokens = [...head, ...parts.flat()];
        const mutation = pick(['none', 'none', 'none', 'drop', 'duplicate', 'junk']);
        if (mutation !== 'none' && tokens.length > 1) {
          const at = 1 + Math.floor(pick([0, 0.25, 0.5, 0.75, 0.99]) * (tokens.length - 1));
          if (mutation === 'drop') tokens.splice(at, 1);
          if (mutation === 'duplicate') tokens.splice(at, 0, tokens[at]);
          if (mutation === 'junk')
            tokens.splice(at, 0, pick(['10', 'foo', '-5', 'po', 'at', 'ETHUSDT', '$last', 'REDUCE', 'Po', 'TP']));
        }
        const line = tokens.join(' ');
        if (classifyOrderCommand(line).ok) classified++;
        const failure = await compare(line, pick(ACCOUNT_NAMES));
        if (failure) failures.push(failure);
      }
      expect(failures).toEqual([]);
      expect(classified).toBeGreaterThan(600);
    },
    GENERATED_CORPUS_TIMEOUT_MS,
  );
});
