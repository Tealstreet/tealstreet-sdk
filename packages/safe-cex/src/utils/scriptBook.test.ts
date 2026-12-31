import type { BookSizeMarket, OrderBook } from './bookSizes';

import { describe, expect, it } from 'vitest';

import { withBookSizes } from './bookSizes';
import { scriptBookUnit, toScriptBook } from './scriptBook';

/** A live book: the exchange's own contracts, plus the coin and dollar sizes the frame reader adds. */
const liveBook = (market: BookSizeMarket, bids: [number, number][]): OrderBook => {
  let total = 0;
  const levels = bids.map(([price, amount]) => ({ price, amount, total: (total += amount) }));
  return withBookSizes({ bids: levels, asks: [] }, market);
};

describe('toScriptBook', () => {
  // Contracts and prices from the exchanges' public books on 2026-12-30.
  it.each([
    ['mexc', 0.0001, 163207, 49694.6],
    ['mexc', 100, 2, 0.05555],
    ['bitrue', 0.0001, 99337, 50003.4],
    ['bitrue', 50, 92680, 0.04744],
    ['okx', 0.01, 0.01, 49640.6],
  ])('%s with contract size %f keeps the number user code read before', (exchange, contractSize, contracts, price) => {
    const [level] = toScriptBook(exchange, liveBook({ contractSize }, [[price, contracts]])).bids;
    // What the engine sent before #4965: contracts times contract size, unrounded.
    expect(level).toMatchObject({ price, amount: contracts * contractSize, total: contracts * contractSize });
  });

  it('gives OKX coins where the old number was neither coins nor contracts', () => {
    expect(toScriptBook('okx', liveBook({ contractSize: 1000 }, [[0.04865, 2.41]])).bids[0].amount).toBe(2410);
    const inverse = liveBook({ contractSize: 100, isInverse: true }, [[50_000, 10]]);
    expect(toScriptBook('okxeu', inverse).bids[0]).toMatchObject({ amount: 0.02, amountQuote: 1000 });
  });

  it('adds the running total up in coins', () => {
    const book = liveBook({ contractSize: 100 }, [
      [2, 3],
      [1, 4],
    ]);
    expect(toScriptBook('mexc', book).bids.map(({ total }) => total)).toEqual([300, 700]);
    expect(book.bids[0].amount).toBe(3);
  });

  it('sizes a book without coin sizes from its market, and never passes contracts off as coins', () => {
    const book = { bids: [{ price: 2, amount: 3, total: 3 }], asks: [] };
    expect(toScriptBook('mexc', book, { contractSize: 100 }).bids[0].amount).toBe(300);
    expect(toScriptBook('mexc', book).bids[0].amount).toBeNaN();
  });

  it.each(['blofin', 'kucoin', 'binanceinverse', 'okxspot'])('leaves %s as it is', (exchange) => {
    const book = liveBook({ contractSize: 0.001 }, [[100, 22]]);
    expect(toScriptBook(exchange, book)).toBe(book);
    expect(scriptBookUnit(exchange)).toBe('exchange');
  });
});
