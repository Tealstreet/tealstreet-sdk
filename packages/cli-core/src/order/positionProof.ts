import type { ExchangeLike, PositionList } from '../types';

import { reduceOnlyMarket } from '@tealstreet/safe-cex/src/exchanges/base';
import { hasFreshPositionsRead } from './enforcedRisk/ledger';

/** When a read still out is given up: Bitget holds one for up to 5 s after a fill. */
export const READ_LIMIT_MS = 10_000;

/** Undefined when `request` has not answered within `waitMs`: the engine lets a read take minutes. */
export const answered = <T>(request: Promise<T>, waitMs: number): Promise<T | undefined> =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => resolve(undefined), Math.max(0, waitMs));
    void request.then(resolve, reject).finally(() => clearTimeout(timer));
  });

/** The private stream dropped and the positions were not listed since: the rows are old. */
export const positionsStale = (exchange: ExchangeLike): boolean => exchange.store?.loaded?.positionsStale === true;

/** The engine keeps `positionsComplete` through a gap, so an out-of-date list needs its own check. */
export const positionsComplete = (exchange: ExchangeLike): boolean =>
  exchange.store?.loaded?.positionsComplete === true && !positionsStale(exchange);

/** A read issued now, its rows in the store. It throws why there is none. */
export const readPositionsNow = async (exchange: ExchangeLike, waitMs = READ_LIMIT_MS): Promise<PositionList> => {
  if (!hasFreshPositionsRead(exchange)) throw new Error('the position list is out of date');
  const read = await answered(exchange.readPositions!(), waitMs);
  if (!read) throw new Error('the exchange didn’t answer in time');
  if (!Array.isArray(read.open) || !Array.isArray(read.skipped)) throw new Error('Invalid positions read result');
  exchange.syncAccountState?.();
  return read;
};

/**
 * A close on `symbol` must not be sized from this list: it is out of date, and the market takes no reduce-only order,
 * so the close is a plain one. Past the position's size it opens the other side.
 */
export const closeNeedsRead = (exchange: ExchangeLike, symbol: string): boolean =>
  positionsStale(exchange) &&
  hasFreshPositionsRead(exchange) &&
  !reduceOnlyMarket(exchange.store?.markets?.find((market) => market.symbol === symbol));

/**
 * The positions the exchange has now, or undefined when nothing proves them: a store row can be missing for a moment,
 * or not listed yet after a fill. Where the exchange can be asked, only a read issued now counts, and its rows are in
 * the store afterwards. Elsewhere the store counts if the engine proved it `complete`.
 */
export const currentPositions = async (
  exchange: ExchangeLike,
  complete: boolean,
  waitMs = READ_LIMIT_MS,
): Promise<PositionList | undefined> => {
  if (!hasFreshPositionsRead(exchange)) {
    const open = exchange.store?.positions;
    return complete && open ? { open, skipped: [] } : undefined;
  }
  try {
    return await readPositionsNow(exchange, waitMs);
  } catch {
    return undefined; // A failed read proves nothing.
  }
};

/**
 * Whether a position missing from the store is really closed. Without a fresh read it relies on the engine's flag as it
 * was at this call. To learn what was open before an order, call it before sending, as a fill can clear the flag. To
 * learn whether a listed position has gone since, call it once the row is gone. The returned function resolves with the
 * symbols the current list leaves out, or undefined when nothing proves that list.
 */
export const provePositions = (exchange: ExchangeLike): (() => Promise<readonly string[] | undefined>) => {
  const complete = positionsComplete(exchange);
  return async () => (await currentPositions(exchange, complete))?.skipped;
};
