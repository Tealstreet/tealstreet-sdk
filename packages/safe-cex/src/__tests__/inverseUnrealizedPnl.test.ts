import { describe, expect, it } from 'vitest';

import { inverseUnrealizedPnlInQuote } from './reference/inverseUnrealizedPnl';

describe('inverse PnL output', () => {
  it.each([0.25, -0.25, 0])('values %s coin at mark before the older sizing price', (coin) => {
    expect(inverseUnrealizedPnlInQuote(coin, 1000, 0.5, 4000)).toBe(coin * 4000);
  });

  it.each([undefined, 0, -1, NaN, Infinity, -Infinity])(
    'uses the snapshot valuation without a valid mark (%s)',
    (mark) => {
      expect(inverseUnrealizedPnlInQuote(0.25, 1000, 0.5, mark)).toBe(500);
    },
  );

  it('can value a coin amount at mark without a known sizing price', () => {
    expect(inverseUnrealizedPnlInQuote(0.25, null, 0, 4000)).toBe(1000);
  });

  it('publishes the existing zero display default when neither valuation is known', () => {
    expect(inverseUnrealizedPnlInQuote(0.25, null, 0)).toBe(0);
    expect(inverseUnrealizedPnlInQuote(0.25, 1000, Infinity)).toBe(0);
  });
});
