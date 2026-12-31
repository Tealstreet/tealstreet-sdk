import type { Market } from '../generated/Market';

/** One price level of an order book: the generated wire level plus the two sizes the reader adds. */
export interface OrderBookOrders {
  price: number;
  /**
   * The size exactly as the exchange sends it: contracts where the market has a `contractSize` other
   * than 1, dollars on an inverse market without one, coins everywhere else. An order's `amount` uses
   * that unit. In a book given to a script or module, `amount` and `total` are coins on OKX, MEXC and
   * Bitrue, so an order of that size is wrong there. `amountBase` and `amountQuote` are for showing
   * and comparing only: never order with them.
   */
  amount: number;
  /** Running sum of `amount` from the best price to this level, in the same unit as `amount`. */
  total: number;
  /**
   * The size in the market's base coin. Not rounded. Set on every live book. Can be missing on a book
   * built elsewhere, or on one an exchange server answered a query with.
   */
  amountBase?: number;
  /**
   * The size in the market's quote currency (US dollars on most markets), at this level's price.
   * Not rounded. Set wherever `amountBase` is.
   */
  amountQuote?: number;
}

export interface OrderBook {
  bids: OrderBookOrders[];
  asks: OrderBookOrders[];
}

/** A level whose coin and dollar sizes are known. */
export type SizedOrderBookOrders = Required<OrderBookOrders>;

export interface SizedOrderBook {
  bids: SizedOrderBookOrders[];
  asks: SizedOrderBookOrders[];
}

export type BookSizeMarket = Pick<Market, 'contractSize' | 'isInverse'>;

/** The contract size a book is sized with: 1 where the market publishes none. */
export const bookContractSize = (market: BookSizeMarket): number => market.contractSize || 1;

/**
 * One level with its coin and dollar sizes. A linear contract is worth a fixed number of coins, an
 * inverse one a fixed number of dollars; this level's own price turns one into the other.
 * `store/bookFrames.ts` writes this out for speed; bookSizes.recorded.test.ts holds the two equal.
 */
const sizedLevel = (
  price: number,
  amount: number,
  total: number,
  contractSize: number,
  isInverse: boolean,
): SizedOrderBookOrders => {
  const size = amount * contractSize;
  return isInverse
    ? { price, amount, total, amountBase: size / price, amountQuote: size }
    : { price, amount, total, amountBase: size, amountQuote: size * price };
};

const sizedSide = (levels: readonly OrderBookOrders[], market: BookSizeMarket): SizedOrderBookOrders[] => {
  const contractSize = bookContractSize(market);
  const isInverse = market.isInverse === true;
  return levels.map((level) => ({
    ...level,
    ...sizedLevel(level.price, level.amount, level.total, contractSize, isInverse),
  }));
};

/**
 * Size a book that did not come through a frame, such as a queried one. A sized book is returned as
 * it is. Whatever else an exchange puts on a book or a level (an update id, a level id) is kept.
 */
export const withBookSizes = (book: OrderBook, market: BookSizeMarket | undefined): OrderBook => {
  const first = book.bids[0] ?? book.asks[0];
  if (!market || !first || first.amountBase !== undefined) return book;
  return { ...book, bids: sizedSide(book.bids, market), asks: sizedSide(book.asks, market) };
};
