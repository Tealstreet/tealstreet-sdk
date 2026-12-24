import type { ExchangeLike, PositionList } from '../types';

import { hasFreshPositionsRead } from './enforcedRisk/ledger';

/** When a read still out is given up: Bitget holds one for up to 5 s after a fill. */
export const READ_LIMIT_MS = 10_000;

export const positionsComplete = (exchange: ExchangeLike): boolean =>
  exchange.store?.loaded?.positionsComplete === true;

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
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const read = await Promise.race([
      exchange.readPositions!(),
      new Promise<undefined>((resolve) => {
        timer = setTimeout(() => resolve(undefined), waitMs);
      }),
    ]);
    if (!Array.isArray(read?.open) || !Array.isArray(read.skipped)) return undefined;
    exchange.syncAccountState?.();
    return read;
  } catch {
    return undefined; // A failed read proves nothing.
  } finally {
    clearTimeout(timer);
  }
};

/**
 * Whether a position missing from the store is really closed. Call this before sending anything, since the engine's
 * flag can clear once an order fills. The returned function resolves with the symbols the current list leaves out, or
 * undefined when nothing proves that list.
 */
export const provePositions = (exchange: ExchangeLike): (() => Promise<readonly string[] | undefined>) => {
  const complete = positionsComplete(exchange);
  return async () => (await currentPositions(exchange, complete))?.skipped;
};
