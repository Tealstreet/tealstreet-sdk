import { describe, expect, it } from 'vitest';

import { formatAmountAtStep, formatPriceAtStep, groupThousands } from './formatAtStep';

const market = (price: number, amount: number, contractSize = 1) => ({ contractSize, precision: { price, amount } });
const btc = market(0.1, 0.1, 0.001);

describe('formatPriceAtStep', () => {
  it.each([
    ['noise', 60321.6999999996, btc, '60321.7'],
    ['noise with no market', 60321.6999999996, undefined, '60321.7'],
    ['a real average between two steps', 60321.7333333333, btc, '60321.733'],
    ['a real average with no market', 60321.7333333333, undefined, '60321.7333333'],
    ['a cheap coin', 0.00001234, market(0.00000001, 1), '0.00001234'],
    ['a cheap coin with no market', 0.00001234, undefined, '0.00001234'],
    ['a price String() writes with an exponent', 1.234e-7, market(1e-10, 1), '0.0000001234'],
    ['a price just under the step', 0.00999, market(0.01, 1), '0.00999'],
    ['a price exactly on the step', 0.01, market(0.01, 1), '0.01'],
    ['a price just over the step', 0.010149999, market(0.01, 1), '0.0101'],
    ['zero', 0, btc, '0'],
  ] as const)('writes %s', (_case, price, on, shown) => {
    expect(formatPriceAtStep(price, on)).toBe(shown);
  });
});

describe('formatAmountAtStep', () => {
  it.each([
    ['a binary difference', 0.3 - 0.2, undefined, '0.1'],
    ['a small rest of a large total', 100000.1 - 100000, btc, '0.1'],
    ['a contract market in coins', 0.0002, btc, '0.0002'],
    ['a contract worth many coins', 3000, market(0.0001, 1, 1000), '3000'],
    ['a big amount', 123456789012.5, market(0.00000001, 0.1), '123456789012.5'],
    ['a big amount with no market', 123456789012, undefined, '123456789012'],
  ] as const)('writes %s', (_case, amount, on, shown) => {
    expect(formatAmountAtStep(amount, on)).toBe(shown);
  });
});

it('groups whole digits only', () => {
  expect(['50124.5', '1234567', '999.12345', '-1234.5', '0.00001234'].map(groupThousands)).toEqual([
    '50,124.5',
    '1,234,567',
    '999.12345',
    '-1,234.5',
    '0.00001234',
  ]);
});
