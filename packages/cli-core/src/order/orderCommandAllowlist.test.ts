import { describe, expect, it } from 'vitest';
import {
  ACCOUNT_CHANGE_COMMANDS,
  CARRIED_ORDER_COMMANDS,
  BUY_SELL_MODIFIER_MEANINGS,
  MAX_ORDER_COMMAND_LENGTH,
  UNCARRIED_ORDER_COMMANDS,
  classifyOrderCommand,
  type ClassifiedOrderAction,
  type OrderCommandRefusalReason,
} from './orderCommandAllowlist';
import { commandRegistry } from '../commands/CommandRegistry';
import { ensureCommandsRegistered } from '../commands/CommandExecutor';
import { CommandCategory } from '../commands/Command';
import { refusedOrderToken } from '../commands/parseArgs';
import { BUY_SELL_MODIFIERS } from './orderTokens';
import { TEAL_566_FILLED, TEAL_566_PLAIN_SIZE_EXAMPLE } from './teal566Examples';
import { existsSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';

const HUGE = '9'.repeat(320);

const actions = (text: string): ClassifiedOrderAction[] => {
  const result = classifyOrderCommand(text);
  if (!result.ok) throw new Error(`refused: ${JSON.stringify(result.refusal)}`);
  return result.actions;
};
const refusal = (text: string) => {
  const result = classifyOrderCommand(text);
  if (result.ok) throw new Error(`classified: ${JSON.stringify(result.actions)}`);
  return result.refusal;
};

const usd = (amount: number) => ({ kind: 'usd', usd: amount }) as const;
const market = { kind: 'market' } as const;
const order = (side: 'buy' | 'sell', symbol: string, extra: Partial<ClassifiedOrderAction> = {}) => ({
  kind: 'order',
  side,
  symbol,
  size: usd(100),
  entry: market,
  reduceOnly: false,
  postOnly: false,
  ...extra,
});

// TEAL-566's copyable TradingView messages, as TradingView sends them once it
// has filled `{{ticker}}`, `{{close}}` and `{{strategy.order.action}}`.
describe('TEAL-566 examples', () => {
  const tickers = ['BTCUSDT.P', 'BINANCE:BTCUSDT.P', 'BTCUSDT', 'BYBIT:BTCUSDT.P'];

  it.each(tickers)('buy $100 {{ticker}} with %s', (ticker) => {
    expect(actions(`buy $100 ${ticker}`)).toEqual([order('buy', ticker)]);
  });

  it.each(tickers)('sell $100 {{ticker}} with %s', (ticker) => {
    expect(actions(`sell $100 ${ticker}`)).toEqual([order('sell', ticker)]);
  });

  it.each(['buy', 'sell'] as const)('{{strategy.order.action}} $100 {{ticker}} filled as %s', (side) => {
    expect(actions(`${side} $100 BTCUSDT.P`)).toEqual([order(side, 'BTCUSDT.P')]);
  });

  it('close longs; buy $500 {{ticker}}', () => {
    expect(actions('close longs; buy $500 BTCUSDT.P')).toEqual([
      { kind: 'close', target: { kind: 'longs' } },
      order('buy', 'BTCUSDT.P', { size: usd(500) }),
    ]);
  });

  // TEAL-566 writes its limit examples with the symbol between the size and `at`, the
  // CLI's own form too (`buy $500 SOLUSDT at 75800`, unknownOrderArguments.test.ts).
  it.each(['buy $100 BTCUSDT.P at 48210.5 po', 'buy BTCUSDT.P $100 at 48210.5 po', 'buy $100 at 48210.5 po BTCUSDT.P'])(
    'classifies %s',
    (text) => {
      expect(actions(text)).toEqual([
        order('buy', 'BTCUSDT.P', {
          entry: { kind: 'limit', price: { kind: 'absolute', price: 48210.5 } },
          postOnly: true,
        }),
      ]);
    },
  );

  it.each([
    'buy $100 BTCUSDT.P at 48210.5 po stop $last -1%',
    'buy BTCUSDT.P $100 at 48210.5 po stop $last -1%',
    'buy $100 at 48210.5 po stop $last -1% BTCUSDT.P',
  ])('classifies %s with a stop relative to the order market', (text) => {
    expect(actions(text)).toEqual([
      order('buy', 'BTCUSDT.P', {
        entry: { kind: 'limit', price: { kind: 'absolute', price: 48210.5 } },
        postOnly: true,
        stopLoss: { kind: 'relative', anchor: 'last', offset: { kind: 'percent', percent: -1 } },
      }),
    ]);
  });

  it.each(TEAL_566_FILLED)('classifies %s', (text) => {
    expect(classifyOrderCommand(text).ok).toBe(true);
  });

  it('refuses a second market beside the limit price', () => {
    expect(refusal('buy $100 BTCUSDT.P at 48210.5 ETHUSDT')).toMatchObject({
      reason: 'unknownArgument',
      token: 'BTCUSDT.P',
    });
  });

  // The issue description's `buy {{ticker}} 0.01`: the CLI takes no plain size, and says which form it was.
  it('refuses a plain size with its own reason', () => {
    expect(refusal(TEAL_566_PLAIN_SIZE_EXAMPLE)).toEqual({ reason: 'plainSize', segment: 0, token: '0.01' });
  });

  it('refuses a placeholder TradingView did not fill', () => {
    expect(refusal('buy $100 {{ticker}}')).toMatchObject({ reason: 'unfilledPlaceholder', token: '{{ticker}}' });
    expect(refusal('{{strategy.order.action}} $100 BTCUSDT')).toMatchObject({
      reason: 'unfilledPlaceholder',
      token: '{{strategy.order.action}}',
    });
  });
});

describe('size forms', () => {
  it.each([
    ['buy $100 BTCUSDT', usd(100)],
    ['buy 100$ BTCUSDT', usd(100)],
    ['buy $12.5 BTCUSDT', usd(12.5)],
    ['buy 50% BTCUSDT', { kind: 'percent', percent: 50, scope: 'balance', defaultScope: 'balance' }],
    ['buy +5% BTCUSDT', { kind: 'percent', percent: 5, scope: 'balance', defaultScope: 'balance' }],
    ['buy 50%bal BTCUSDT', { kind: 'percent', percent: 50, scope: 'balance', defaultScope: 'balance' }],
    ['buy 50%pos BTCUSDT', { kind: 'percent', percent: 50, scope: 'position', defaultScope: 'balance' }],
    ['buy 50% BTCUSDT reduce', { kind: 'percent', percent: 50, scope: 'position', defaultScope: 'position' }],
    ['sell 25%bal BTCUSDT reduce', { kind: 'percent', percent: 25, scope: 'balance', defaultScope: 'position' }],
  ])('%s', (text, size) => {
    const [action] = actions(text);
    expect(action).toMatchObject({ kind: 'order', size });
  });

  it.each([
    ['close 50% BTCUSDT', { kind: 'percent', percent: 50, scope: 'position', defaultScope: 'position' }],
    ['close $250 BTCUSDT', usd(250)],
    ['close longs 50%bal', { kind: 'percent', percent: 50, scope: 'balance', defaultScope: 'position' }],
  ])('%s', (text, size) => {
    expect(actions(text)[0]).toMatchObject({ kind: 'close', size });
  });

  // The CLI's symbol check does not class a signed `%bal` / `%pos` as a size, so it refuses them.
  it.each(['buy BTCUSDT +5%bal', 'buy BTCUSDT +5%pos', 'sell BTCUSDT +50%pos reduce', 'buy +5%bal BTCUSDT'])(
    'refuses a signed scoped percent: %s',
    (text) => {
      expect(refusal(text)).toMatchObject({
        reason: 'unknownArgument',
        token: text.split(' ').find((t) => t.startsWith('+')),
      });
    },
  );

  it.each(['buy -5% BTCUSDT', 'buy 0% BTCUSDT', 'buy $0 BTCUSDT', `buy $${'9'.repeat(400)} BTCUSDT`])(
    'refuses %s',
    (text) => {
      expect(['invalidSize', 'unknownArgument']).toContain(refusal(text).reason);
    },
  );
});

describe('price forms', () => {
  const stopOf = (operand: string) => {
    const [action] = actions(`buy $100 BTCUSDT stop ${operand}`);
    return action.kind === 'order' ? action.stopLoss : undefined;
  };

  it.each([
    ['47000', { kind: 'absolute', price: 47000 }],
    ['$47000.5', { kind: 'absolute', price: 47000.5 }],
    ['1%', { kind: 'relative', anchor: 'last', offset: { kind: 'percent', percent: 1 } }],
    ['+100', { kind: 'relative', anchor: 'last', offset: { kind: 'amount', amount: 100 } }],
    ['$last', { kind: 'relative', anchor: 'last' }],
    ['$last -1%', { kind: 'relative', anchor: 'last', offset: { kind: 'percent', percent: -1 } }],
    ['$bid +5', { kind: 'relative', anchor: 'bid', offset: { kind: 'amount', amount: 5 } }],
    ['$ask -0.5%', { kind: 'relative', anchor: 'ask', offset: { kind: 'percent', percent: -0.5 } }],
    ['$mark', { kind: 'relative', anchor: 'mark' }],
    ['$index +1%', { kind: 'relative', anchor: 'index', offset: { kind: 'percent', percent: 1 } }],
  ])('stop %s', (operand, spec) => {
    expect(stopOf(operand)).toEqual(spec);
  });

  it('carries at, best, tp, po and reduce', () => {
    expect(actions('sell BTCUSDT $100 at 52000 tp 48000 stop 53000')[0]).toEqual(
      order('sell', 'BTCUSDT', {
        entry: { kind: 'limit', price: { kind: 'absolute', price: 52000 } },
        stopLoss: { kind: 'absolute', price: 53000 },
        takeProfit: { kind: 'absolute', price: 48000 },
      }),
    );
    expect(actions('buy $100 best po BTCUSDT')[0]).toEqual(
      order('buy', 'BTCUSDT', { entry: { kind: 'best' }, postOnly: true }),
    );
    expect(actions('sell $100 BTCUSDT reduce')[0]).toEqual(order('sell', 'BTCUSDT', { reduceOnly: true }));
  });

  it.each([
    ['buy $100 BTCUSDT stop -1%', 'unknownArgument'],
    ['buy $100 BTCUSDT stop', 'missingPrice'],
    ['buy $100 BTCUSDT stop 0', 'invalidPrice'],
    ['buy BTCUSDT $100 at 50000 stop po', 'invalidPrice'],
    ['buy $100 BTCUSDT stop $entry -1%', 'unsupportedPrice'],
    ['buy $100 BTCUSDT stop $mid', 'unsupportedPrice'],
    ['buy $100 BTCUSDT stop $roe25', 'unsupportedPrice'],
    ['buy $100 BTCUSDT stop $last 1%', 'unknownArgument'],
    ['buy $100 BTCUSDT $last', 'unknownArgument'],
    ['buy $100 at BTCUSDT', 'missingSymbol'],
    // A percent offset at or below -100% leaves no price, and a digit run too long for a double is Infinity.
    ['buy $100 BTCUSDT stop $last -100%', 'invalidPrice'],
    ['buy BTCUSDT $100 at $bid -200%', 'invalidPrice'],
    ['buy $100 BTCUSDT tp $ask -100.5%', 'invalidPrice'],
    [`buy $100 BTCUSDT tp +${HUGE}`, 'invalidPrice'],
    [`buy BTCUSDT $100 at ${HUGE}%`, 'invalidPrice'],
    [`buy $100 BTCUSDT stop $last +${HUGE}%`, 'invalidPrice'],
    [`buy $100 BTCUSDT stop $last +${HUGE}`, 'invalidPrice'],
  ] as const)('refuses %s as %s', (text, reason) => {
    expect(refusal(text).reason).toBe(reason);
  });
});

describe('close forms', () => {
  it.each([
    ['close longs', { kind: 'longs' }],
    ['close SHORTS', { kind: 'shorts' }],
    ['close allpos', { kind: 'all' }],
    ['close all', { kind: 'all' }],
    ['c longs', { kind: 'longs' }],
    ['close BTCUSDT', { kind: 'symbol', symbol: 'BTCUSDT' }],
    ['close long BTCUSDT', { kind: 'symbol', symbol: 'BTCUSDT', side: 'long' }],
    ['close LONG BTCUSDT', { kind: 'symbol', symbol: 'BTCUSDT', side: 'long' }],
    ['close Short BTCUSDT 50%', { kind: 'symbol', symbol: 'BTCUSDT', side: 'short' }],
    ['close ALLPOS', { kind: 'all' }],
    ['close short BINANCE:BTCUSDT.P 50%', { kind: 'symbol', symbol: 'BINANCE:BTCUSDT.P', side: 'short' }],
  ])('%s', (text, target) => {
    expect(actions(text)[0]).toMatchObject({ kind: 'close', target });
  });

  it.each([
    ['close', 'missingSymbol'],
    ['close 50%', 'missingSymbol'],
    ['close long', 'missingSymbol'],
    ['close long short', 'conflictingModifiers'],
    // Close selectors match in any case, as `CloseCommand` reads them (`closeSelectorOf`).
    ['close long SHORT', 'conflictingModifiers'],
    ['close Long Short', 'conflictingModifiers'],
    ['close short LONG', 'conflictingModifiers'],
    ['close longs BTCUSDT', 'unknownArgument'],
    ['close BTCUSDT ETHUSDT', 'symbolList'],
    ['close BTCUSDT,ETHUSDT', 'symbolList'],
    ['close BTCUSDT 50% 25%', 'unknownArgument'],
    ['close BTCUSDT sl=1', 'unknownArgument'],
    ['close BTCUSDT -5', 'unknownArgument'],
  ] as const)('refuses %s as %s', (text, reason) => {
    expect(refusal(text).reason).toBe(reason);
  });
});

describe('refusals are typed', () => {
  it.each([
    ['', 'empty'],
    [' ; ; ', 'empty'],
    ['x'.repeat(MAX_ORDER_COMMAND_LENGTH + 1), 'tooLarge'],
    ['buy $100 BTCUSDT & sell $100 BTCUSDT', 'notOrderCommand'],
    ['repeat 2 (buy $100 BTCUSDT)', 'notOrderCommand'],
    ['@o = buy $100 BTCUSDT', 'notOrderCommand'],
    ['buy @size BTCUSDT', 'notOrderCommand'],
    ['buy $size BTCUSDT', 'notOrderCommand'],
    ['buy "$100" BTCUSDT', 'notOrderCommand'],
    ['sleep 5s; buy $100 BTCUSDT', 'notOrderCommand'],
    ['set ro; buy $100 BTCUSDT', 'notOrderCommand'],
    ['loop longs: close', 'notOrderCommand'],
    ['myalias', 'notOrderCommand'],
    ['accounts list', 'notOrderCommand'],
    ['retry 3 buy $100 BTCUSDT', 'resends'],
    ['lev 50 BTCUSDT', 'accountChange'],
    ['marginmode isolated BTCUSDT', 'accountChange'],
    ['twap buy $500 BTCUSDT into 5 over 10', 'notCarried'],
    ['cancel all', 'notCarried'],
    ['buy $100', 'missingSymbol'],
    ['buy BTCUSDT', 'missingSize'],
    ['buy BTCUSDT,ETHUSDT $100', 'symbolList'],
    ['buy $100 BTC%USDT', 'unknownArgument'],
    [`buy $100 ${'A'.repeat(41)}`, 'invalidSymbol'],
    ['buy $100 BTCUSDT po', 'conflictingModifiers'],
    ['buy $100 BTCUSDT reduce stop 1%', 'conflictingModifiers'],
    ['buy $100 BTCUSDT tp 1 tp 2', 'duplicateModifier'],
    ['buy $100 best at 5 BTCUSDT', 'duplicateModifier'],
    ['buy $100 BTCUSDT 48000', 'unknownArgument'],
    ['buy $100 BTCUSDT --force', 'unknownArgument'],
    ['buy $100 BTCUSDT tp=51000', 'unknownArgument'],
  ] as [string, OrderCommandRefusalReason][])('%s -> %s', (text, reason) => {
    const refused = refusal(text);
    expect(refused.reason).toBe(reason);
    // Hosts word the refusal from its reason and token: the Worker bundle carries no UI text.
    expect(Object.keys(refused).every((key) => ['reason', 'segment', 'token'].includes(key))).toBe(true);
  });

  // The CLI refuses a modifier in another case after the leading slot, so a typo never names a market.
  it.each([
    'buy $500 REDUCE',
    'buy $100 at 49000 PO',
    'buy $100 TP',
    'buy $100 BEST',
    'buy $500 at 75800 Stop',
    'buy BTCUSDT $100 Po',
  ])('refuses a case variant of a modifier: %s', (text) => {
    expect(refusal(text).reason).toBe('unknownArgument');
  });

  it('reads a leading case variant as the symbol, as the CLI does', () => {
    expect(actions('buy REDUCE $500')).toEqual([order('buy', 'REDUCE', { size: usd(500) })]);
  });

  it.each([
    // Arithmetic is not a market: a symbol needs a letter.
    ['buy $100 100/2', 'unknownArgument'],
    ['close 100/2', 'unknownArgument'],
    ['buy $100 }}', 'unfilledPlaceholder'],
  ] as [string, OrderCommandRefusalReason][])('refuses %s as %s', (text, reason) => {
    expect(refusal(text).reason).toBe(reason);
  });

  it('reads verbs in any case, as the registry does', () => {
    expect(actions('BUY $100 BTCUSDT')).toEqual([order('buy', 'BTCUSDT')]);
    expect(actions('Sell $100 BTCUSDT')).toEqual([order('sell', 'BTCUSDT')]);
    expect(actions('CLOSE longs')).toEqual([{ kind: 'close', target: { kind: 'longs' } }]);
  });

  it('names the refused segment and refuses the whole chain', () => {
    expect(refusal('buy $100 BTCUSDT; lev 5; sell $100 BTCUSDT')).toMatchObject({
      reason: 'accountChange',
      segment: 1,
      token: 'lev',
    });
  });

  it('refuses a non-string without throwing', () => {
    expect(classifyOrderCommand(undefined as unknown as string)).toMatchObject({
      ok: false,
      refusal: { reason: 'empty' },
    });
  });
});

// The allowlist names commands by hand, so it is pinned to the registry.
describe('the allowlist matches the command registry', () => {
  ensureCommandsRegistered();
  const namesOf = (name: string) => {
    const command = commandRegistry.find(name);
    if (!command) throw new Error(`${name} is not registered`);
    return [command.name, ...command.aliases].map((alias) => alias.toLowerCase());
  };
  // Trading commands that only read. A new trading command must be placed in one of these sets.
  const READ_ONLY = [
    'orders',
    'positions',
    'position',
    'margin',
    'max',
    'last-price',
    'mark-price',
    'index-price',
    'chart',
    'chasers',
    'options',
  ];

  it('carries buy, sell and close under every registered name', () => {
    const expected = Object.fromEntries(
      ['buy', 'sell', 'close'].flatMap((name) => namesOf(name).map((alias) => [alias, name])),
    );
    expect(CARRIED_ORDER_COMMANDS).toEqual(expected);
  });

  it('refuses leverage and margin mode under every registered name', () => {
    expect([...ACCOUNT_CHANGE_COMMANDS].sort()).toEqual([...namesOf('leverage'), ...namesOf('marginmode')].sort());
  });

  it('classifies every registered trading command', () => {
    const uncarried = new Set<string>();
    for (const command of commandRegistry.getByCategory(CommandCategory.Trading)) {
      const name = command.name.toLowerCase();
      if (name in CARRIED_ORDER_COMMANDS || ACCOUNT_CHANGE_COMMANDS.has(name) || READ_ONLY.includes(name)) continue;
      namesOf(name).forEach((alias) => uncarried.add(alias));
    }
    // `kill` is a utility command that stops running algos, so it is refused with them.
    namesOf('kill').forEach((alias) => uncarried.add(alias));
    expect([...UNCARRIED_ORDER_COMMANDS].sort()).toEqual([...uncarried].sort());
  });

  // Typecheck already refuses a modifier with no meaning; this holds it where only tests run.
  it('gives every shared buy/sell modifier a meaning', () => {
    expect(Object.keys(BUY_SELL_MODIFIER_MEANINGS).sort()).toEqual([...BUY_SELL_MODIFIERS].sort());
  });

  it('refuses dash tokens for every carried command, as the executor does', () => {
    for (const name of ['buy', 'sell', 'close']) expect(refusedOrderToken(name, `${name} -1`)).toBeDefined();
  });
});

// `SYMBOL_RE` restates the events crate's `valid_symbol`, which every `trigger.*` symbolInput must pass.
const EVENTS_V1 = resolve(__dirname, '../../../../sdk-rs/events/src/v1.rs');
describe.skipIf(!existsSync(EVENTS_V1))('symbols match the events crate', () => {
  it('pins valid_symbol', () => {
    const rust = readFileSync(EVENTS_V1, 'utf8');
    const body = rust.slice(rust.indexOf('pub fn valid_symbol'), rust.indexOf('pub fn valid_venue'));
    expect(body).toContain('symbol.len() <= 40');
    expect(body).toContain('b.is_ascii_alphanumeric() || b"-_/.:".contains(&b)');
    expect(actions(`buy $100 ${'A'.repeat(40)}`)).toHaveLength(1);
    expect(actions('buy $100 a-_/.:Z9')).toHaveLength(1);
  });
});
