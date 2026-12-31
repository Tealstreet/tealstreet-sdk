import { describe, expect, it } from 'vitest';

import { fillEventUnits, fillNativeSize } from '../exchanges/fillEventUnits';

describe('fillEventUnits', () => {
  it('counts a Paradex fill as one execution in the unit orders are placed in', () => {
    expect(fillEventUnits('paradex')).toBe('native');
  });

  it('leaves a venue nobody verified out', () => {
    expect(fillEventUnits('phemex')).toBeUndefined();
  });
});

describe('fillNativeSize', () => {
  const inverse = { contractSize: 100, isInverse: true };
  const linear = { contractSize: 0.01, isInverse: false };
  const venues = ['okx', 'kucoin', 'blofin', 'mexc'];

  it.each(venues)('sizes a %s fill on an inverse market by its own price', (venue) => {
    expect(fillNativeSize(venue, inverse, { amount: 0.02, price: 50_000 }, [60_000])).toEqual({ size: 10, exact: true });
  });

  it.each(venues)('keeps the size of a %s inverse fill without a price', (venue) => {
    const unpriced = { amount: 0.02, price: 0 };
    for (const known of [[50_000, 60_000], [undefined, 50_000], [0, 50_000], [NaN, undefined, 50_000]])
      expect(fillNativeSize(venue, inverse, unpriced, known)).toEqual({ size: 10, exact: false });
    expect(fillNativeSize(venue, inverse, unpriced, [undefined, 0])).toEqual({ size: 0, exact: false });
  });

  it.each(venues)('needs no price for a %s linear fill', (venue) => {
    expect(fillNativeSize(venue, linear, { amount: 0.5, price: 0 }, [])).toEqual({ size: 50, exact: true });
  });

  it('takes a fill in placement units as it is, and none of a venue nobody verified', () => {
    expect(fillNativeSize('bybitinverse', inverse, { amount: 7, price: 0 }, [])).toEqual({ size: 7, exact: true });
    expect(fillNativeSize('phemex', linear, { amount: 7, price: 1 }, [])).toBeUndefined();
    expect(fillNativeSize('okx', linear, { amount: 0, price: 1 }, [1])).toBeUndefined();
  });
});
