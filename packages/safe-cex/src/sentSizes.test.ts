// @vitest-environment node
import { describe, expect, it } from 'vitest';

import { sentSizesOf } from './sentSizes';

describe('the sizes on the error of a failed command (TEAL-1400)', () => {
  const sentSizes = [0, 1].map((index) => ({ index, symbol: 'BTCUSDT', unit: 'base', entered: 0.0123, sent: 0.012 }));
  const placed = { index: 0, status: 'placed', orderIds: ['a'] };
  const notSent = { index: 1, status: 'notSent' };

  it.each([
    ['nothing was sent', [{ ...notSent, index: 0 }, notSent], []],
    ['one of two orders was sent', [placed, notSent], sentSizes],
    // The first order's stop is element 1, so the second order, element 2, is live although element 1 was not sent.
    ['an order was sent without its stop', [placed, notSent, { ...placed, index: 2 }], sentSizes],
    ['an outcome is unknown', [{ index: 0, status: 'unknown', error: { message: 'x' } }, notSent], sentSizes],
    ['it does not say what became of the orders', undefined, sentSizes],
    ['it lists no writes', [], sentSizes],
  ])('when %s', (_case, elements, wanted) => {
    expect(sentSizesOf(Object.assign(new Error('Failed.'), { sentSizes, elements }))).toEqual(wanted);
  });
});
