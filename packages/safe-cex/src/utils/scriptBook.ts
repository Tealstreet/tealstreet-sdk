import type { BookSizeMarket, OrderBook, OrderBookOrders } from './bookSizes';

import { withBookSizes } from './bookSizes';

/**
 * Exchanges whose book sizes scripts, modules and recordings read in coins. The engine scaled these
 * itself until #4965 and now sends plain contracts, so user code gets coins from here, once (TEAL-1400).
 */
const COIN_BOOK_EXCHANGES = new Set(['bitrue', 'mexc', 'okx', 'okxdemo', 'okxeu', 'okxeudemo']);

/** What `amount` means in a book from `toScriptBook`: coins, or whatever the exchange sends. */
export type ScriptBookUnit = 'coins' | 'exchange';

export const scriptBookUnit = (exchangeName: string): ScriptBookUnit =>
  COIN_BOOK_EXCHANGES.has(exchangeName) ? 'coins' : 'exchange';

const inCoins = (levels: readonly OrderBookOrders[]): OrderBookOrders[] => {
  let total = 0;
  return levels.map((level) => {
    // Unknown stays unknown: contracts must never pass for coins.
    const amount = level.amountBase ?? Number.NaN;
    total += amount;
    return { ...level, amount, total };
  });
};

/**
 * The book as user code reads it. `market` is only needed for a book that did not come through a frame.
 * Never convert the result again. Every other exchange's book is returned as it is.
 */
export const toScriptBook = <T extends OrderBook>(exchangeName: string, book: T, market?: BookSizeMarket): T => {
  if (scriptBookUnit(exchangeName) !== 'coins') return book;
  const { bids, asks } = withBookSizes(book, market);
  return { ...book, bids: inCoins(bids), asks: inCoins(asks) };
};
