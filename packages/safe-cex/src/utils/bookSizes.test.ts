import type { OrderBook } from './bookSizes';

import { describe, expect, it } from 'vitest';

import { bookContractSize, withBookSizes } from './bookSizes';

describe('withBookSizes', () => {
  const level = { price: 100, amount: 3, total: 3 };

  it('sizes a queried book and keeps whatever else the exchange put on it', () => {
    const queried = { bids: [{ id: '100.00', ...level }], asks: [], lastUpdateId: '90071992547409931234567890' };
    expect(withBookSizes(queried, { contractSize: 0.1 })).toEqual({
      bids: [{ id: '100.00', ...level, amountBase: expect.closeTo(0.3), amountQuote: expect.closeTo(30) }],
      asks: [],
      lastUpdateId: '90071992547409931234567890',
    });
    expect(queried.bids[0]).toEqual({ id: '100.00', ...level });
  });

  it('counts an inverse contract in dollars', () => {
    expect(withBookSizes({ bids: [], asks: [level] }, { contractSize: 10, isInverse: true }).asks[0]).toEqual({
      ...level,
      amountBase: 0.3,
      amountQuote: 30,
    });
  });

  it('returns a sized, empty or unknown-market book as it is', () => {
    const sized: OrderBook = { bids: [{ ...level, amountBase: 1, amountQuote: 2 }], asks: [] };
    const empty: OrderBook = { bids: [], asks: [] };
    const unsized: OrderBook = { bids: [level], asks: [] };
    expect(withBookSizes(sized, { contractSize: 5 })).toBe(sized);
    expect(withBookSizes(empty, { contractSize: 5 })).toBe(empty);
    expect(withBookSizes(unsized, undefined)).toBe(unsized);
  });

  it('takes a missing or zero contract size as 1, as the sizing helpers do', () => {
    expect([undefined, 0, Number.NaN, 0.01].map((contractSize) => bookContractSize({ contractSize }))).toEqual([
      1, 1, 1, 0.01,
    ]);
  });
});
