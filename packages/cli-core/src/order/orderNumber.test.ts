import { describe, expect, it } from 'vitest';
import { classifyOrderCommand } from './orderCommandAllowlist';
import { commaNumberHint, parseOrderNumber, parseSubstitutedNumber } from './orderNumber';

describe('parseOrderNumber', () => {
  it.each([
    ['5', 5],
    ['0.5', 0.5],
    ['.5', 0.5],
    ['5.', 5],
    ['+5', 5],
    ['-5.25', -5.25],
    ['007', 7],
    ['1,234.56', 1234.56],
    ['1,000,000', 1_000_000],
    ['-1,000,000.5', -1_000_000.5],
  ])('%s -> %d', (text, value) => expect(parseOrderNumber(text)).toBe(value));

  it.each([
    ...['', ' ', '5 ', '5 6', 'abc', '0.5abc', '5x', '1e5', '0x10', 'Infinity', 'NaN', '1.2.3', '--5', '1_000'],
    ...['1,5', '0,5', '87,500', '1,000', '1,5.5', '1,23,456', '1234,567.8', '0,123,456', '1,234.', ',5', '5,'],
    ...['1.234,56', '1.234.567', '1,234,56'],
  ])('refuses %j', (text) => expect(parseOrderNumber(text)).toBeNaN());

  it('refuses a missing token', () => expect(parseOrderNumber(undefined)).toBeNaN());
});

describe('parseSubstitutedNumber', () => {
  it('reads what String() writes for a tiny or huge number, and nothing looser', () => {
    expect(parseSubstitutedNumber(String(1.5e-7))).toBe(1.5e-7);
    expect(parseSubstitutedNumber(String(1e21))).toBe(1e21);
    expect(parseSubstitutedNumber('1,234.5')).toBe(1234.5);
    for (const text of ['1e5', '0x10', 'Infinity', '', '87,500', '100$', '5%', undefined]) {
      expect(parseSubstitutedNumber(text), text).toBeNaN();
    }
  });
});

describe('commaNumberHint', () => {
  it.each([
    ['87,500', '87,500 is unclear: type 87500 or 87.500'],
    ['$1,000', '1,000 is unclear: type 1000 or 1.000'],
    ['+12,500%', '12,500 is unclear: type 12500 or 12.500'],
    ['1,5', 'Type 1.5 instead of 1,5'],
    ['0,5%bal', 'Type 0.5 instead of 0,5'],
    ['slices=1,5', 'Type 1.5 instead of 1,5'],
    ['1,5h', 'Type 1.5 instead of 1,5'],
    ['$entry+1,5', 'Type 1.5 instead of 1,5'],
    ['1,234.5+1,5', 'Type 1.5 instead of 1,5'],
    ['1.234,5', 'Type 1234.5 instead of 1.234,5'],
    ['1,23,456', '"1,23,456" is not a number. Use a dot for decimals, like 1234.5'],
  ])('%s', (text, hint) => expect(commaNumberHint(text)).toBe(hint));

  it.each(['100', '1.5', '$1,000,000', '1,234.56', 'BTC,ETH', '1000PEPE,1INCH', 'BTCUSDT,1000PEPEUSDT', 'a1,b2', ','])(
    'has nothing to say about %s',
    (text) => expect(commaNumberHint(text)).toBeUndefined(),
  );
});

describe('the trigger classifier reads numbers whole', () => {
  it('takes clear grouping in every slot', () => {
    expect(classifyOrderCommand('buy BTCUSDT $1,234.5 at 1,000,000 stop $last -1,234.5 tp $bid +1,234.5%')).toEqual(
      classifyOrderCommand('buy BTCUSDT $1234.5 at 1000000 stop $last -1234.5 tp $bid +1234.5%'),
    );
    expect(classifyOrderCommand('close BTCUSDT $1,234.5')).toEqual(classifyOrderCommand('close BTCUSDT $1234.5'));
  });

  it.each(['1,5', '87,500', '0.5abc', '1,23,456'])('refuses %s in every slot', (number) => {
    for (const line of [
      `buy BTCUSDT $${number}`,
      `buy BTCUSDT ${number}%`,
      `buy BTCUSDT $5 at ${number}`,
      `buy BTCUSDT $5 stop $last -${number}%`,
      `buy BTCUSDT $5 tp +${number}`,
      `close BTCUSDT $${number}`,
      `close longs ${number}%`,
    ]) {
      expect(classifyOrderCommand(line).ok, line).toBe(false);
    }
  });
});
