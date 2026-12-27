import { describe, expect, it } from 'vitest';
import {
  MAX_ORDER_COMMAND_LENGTH,
  classifyOrderCommand,
  type ClassifiedOrderAction,
  type OrderCommandClassification,
  type PriceSpec,
} from './orderCommandAllowlist';

const REASONS = new Set([
  'empty',
  'tooLarge',
  'notOrderCommand',
  'resends',
  'accountChange',
  'notCarried',
  'unfilledPlaceholder',
  'missingSymbol',
  'symbolList',
  'invalidSymbol',
  'missingSize',
  'invalidSize',
  'plainSize',
  'missingPrice',
  'invalidPrice',
  'unsupportedPrice',
  'duplicateModifier',
  'conflictingModifiers',
  'unknownArgument',
]);

const finite = (value: number) => typeof value === 'number' && Number.isFinite(value);
const wellFormedPrice = (spec: PriceSpec | undefined) =>
  spec === undefined ||
  (spec.kind === 'absolute'
    ? finite(spec.price) && spec.price > 0
    : spec.offset === undefined ||
      (spec.offset.kind === 'percent' ? finite(spec.offset.percent) : finite(spec.offset.amount)));
const wellFormedAction = (action: ClassifiedOrderAction) => {
  const size = action.size;
  const sized =
    size === undefined ||
    (size.kind === 'usd' ? finite(size.usd) && size.usd > 0 : finite(size.percent) && size.percent > 0);
  if (action.kind === 'close') return action.kind === 'close' && sized;
  const entry = action.entry.kind === 'limit' ? wellFormedPrice(action.entry.price) : true;
  return (
    sized &&
    entry &&
    wellFormedPrice(action.stopLoss) &&
    wellFormedPrice(action.takeProfit) &&
    /^[A-Za-z0-9\-_/.:]{1,40}$/.test(action.symbol)
  );
};

function assertWellFormed(text: string, result: OrderCommandClassification): void {
  if (result.ok) {
    expect(result.actions.length, text).toBeGreaterThan(0);
    for (const action of result.actions)
      expect(wellFormedAction(action), `${text} -> ${JSON.stringify(action)}`).toBe(true);
  } else {
    expect(REASONS.has(result.refusal.reason), text).toBe(true);
    expect(
      Object.keys(result.refusal).every((key) => ['reason', 'segment', 'token'].includes(key)),
      text,
    ).toBe(true);
    expect(Number.isInteger(result.refusal.segment), text).toBe(true);
  }
}

function generator(seed: number) {
  let state = seed >>> 0;
  const next = () => {
    state = (state * 1664525 + 1013904223) >>> 0;
    return state / 2 ** 32;
  };
  return {
    int: (n: number) => Math.floor(next() * n),
    pick: <T>(items: readonly T[]): T => items[Math.floor(next() * items.length)],
  };
}

const TOKENS = [
  '-100%',
  '-250%',
  '$bid',
  `+${'9'.repeat(320)}`,
  `${'9'.repeat(320)}%`,
  'buy',
  'sell',
  'close',
  'BUY',
  'c',
  'lev',
  'retry',
  'twap',
  'at',
  'stop',
  'tp',
  'po',
  'reduce',
  'best',
  'long',
  'longs',
  'all',
  'BTCUSDT',
  'BINANCE:BTCUSDT.P',
  '{{ticker}}',
  '$100',
  '100$',
  '$',
  '%',
  '50%',
  '50%bal',
  '%pos',
  '-1%',
  '+1%',
  '$last',
  '$entry',
  '$roe-5',
  '$mid',
  '1e9',
  'NaN',
  'Infinity',
  '0x10',
  '-',
  '--',
  ';',
  ';;',
  '=',
  'sl=1',
  'tp=',
  ',',
  'A,B',
  '$1,234.5',
  '1,000,000',
  '87,500',
  '1,5%',
  ' ',
  '\n',
  '\t',
  '​',
  '🚀',
  '$9999999999999999999999999999999999999999999999999',
  '0'.repeat(500),
];
const CHARS = 'abcXYZ019$%+-.,:;/_=@&()"\'\\{} \t\n é🚀';

describe('malformed input never throws', () => {
  it('random characters', () => {
    const { int, pick } = generator(1);
    for (let i = 0; i < 5000; i++) {
      const text = Array.from({ length: int(80) }, () => pick([...CHARS])).join('');
      assertWellFormed(text, classifyOrderCommand(text));
    }
  });

  it('random tokens', () => {
    const { int, pick } = generator(2);
    for (let i = 0; i < 5000; i++) {
      const text = Array.from({ length: int(12) }, () => pick(TOKENS)).join(pick([' ', ' ', '  ', '\t', ';', ' ; ']));
      assertWellFormed(text, classifyOrderCommand(text));
    }
  });

  it('non-strings', () => {
    for (const value of [undefined, null, 0, {}, [], Symbol('x')]) {
      const result = classifyOrderCommand(value as unknown as string);
      expect(result.ok).toBe(false);
    }
  });

  it('stays fast on the largest command it admits', () => {
    const chain = Array.from({ length: 1000 }, () => 'buy BTCUSDT $1 at 1 po stop $last -1% tp 2').join(';');
    const worst = [
      chain.slice(0, MAX_ORDER_COMMAND_LENGTH).replace(/;[^;]*$/, ''),
      `buy ${'$1 '.repeat(MAX_ORDER_COMMAND_LENGTH / 3 - 2)}`.slice(0, MAX_ORDER_COMMAND_LENGTH),
      ' '.repeat(MAX_ORDER_COMMAND_LENGTH),
      ';'.repeat(MAX_ORDER_COMMAND_LENGTH),
    ];
    for (const text of worst) {
      expect(text.length).toBeLessThanOrEqual(MAX_ORDER_COMMAND_LENGTH);
      const started = performance.now();
      assertWellFormed(text.slice(0, 40), classifyOrderCommand(text));
      // A generous bound for a shared CI runner; the measured figure is in the PR.
      expect(performance.now() - started).toBeLessThan(250);
    }
  });
});
