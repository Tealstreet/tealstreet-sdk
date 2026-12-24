import type { ExchangeLike } from '../types';

import { hasFreshPositionsRead } from './enforcedRisk/ledger';

/**
 * Whether a position missing from the store is really closed: a row can be missing for a moment, or not listed yet
 * after a fill. Call this before sending anything, since the engine's flag can clear once an order fills. The returned
 * function reads the positions into the store where the exchange has a fresh read, and relies on that flag elsewhere.
 * It resolves with the symbols the list leaves out, or undefined when nothing proves the list.
 */
export const provePositions = (exchange: ExchangeLike): (() => Promise<string[] | undefined>) => {
  const complete = exchange.store?.loaded?.positionsComplete === true;
  return async () => {
    if (!hasFreshPositionsRead(exchange)) return complete ? [] : undefined;
    try {
      const { skipped } = await exchange.readPositions!();
      exchange.syncAccountState?.();
      return skipped;
    } catch {
      return undefined;
    }
  };
};
