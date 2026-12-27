import type { Position } from '@tealstreet/safe-cex/src/types';

type OpenRow = Pick<Position, 'symbol' | 'side' | 'contracts'>;

/** What is open now, and the symbols whose rows could not be kept: nothing is known of those. */
export interface PositionList {
  readonly open: readonly OpenRow[];
  readonly skipped: readonly string[];
}

/** What a host's exchange needs for a proof. A page hands over its worker call as `readPositions`. */
export interface PositionsExchange {
  /** A positions read issued by this call, in the store when it resolves; only with `capabilities.freshPositions`. */
  readonly readPositions?: () => Promise<unknown>;
  readonly capabilities?: { readonly freshPositions?: boolean };
  /** Brings the store level with the engine. */
  readonly syncAccountState?: () => void;
  readonly store?: {
    readonly positions?: readonly OpenRow[];
    readonly loaded?: { readonly positionsComplete?: boolean; readonly positionsStale?: boolean };
  };
}

/** When a read still out is given up: Bitget holds one for up to 5 s after a fill. */
export const READ_LIMIT_MS = 10_000;

/** Undefined when `request` has not answered within `waitMs`: the engine lets a read take minutes. */
export const answered = <T>(request: Promise<T>, waitMs: number): Promise<T | undefined> =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => resolve(undefined), Math.max(0, waitMs));
    void request.then(resolve, reject).finally(() => clearTimeout(timer));
  });

/** The venue can prove its positions with a read issued now (the engine refuses `readPositions` otherwise). */
export const hasFreshPositionsRead = (exchange: PositionsExchange): boolean =>
  typeof exchange.readPositions === 'function' && exchange.capabilities?.freshPositions === true;

/** The stored list names every open position, and the connection that keeps it current has not dropped since. */
export const positionsComplete = (exchange: PositionsExchange): boolean =>
  exchange.store?.loaded?.positionsComplete === true && exchange.store.loaded.positionsStale !== true;

/** The answer of `readPositions`, or undefined where any part of it is unreadable: then it proves nothing. */
const positionList = (answer: unknown): PositionList | undefined => {
  const { open, skipped } = (answer ?? {}) as { open?: unknown; skipped?: unknown };
  if (!Array.isArray(open) || !Array.isArray(skipped)) return undefined;
  const readable = (open as Partial<Record<keyof OpenRow, unknown>>[]).every(
    (row) =>
      typeof row?.symbol === 'string' && (row.side === 'long' || row.side === 'short') && Number.isFinite(row.contracts),
  );
  return readable && skipped.every((symbol) => typeof symbol === 'string') ? { open, skipped } : undefined;
};

/**
 * The positions the exchange has now, or undefined when nothing proves them: a store row can be missing for a moment,
 * or not listed yet after a fill. Where the exchange can be asked, only a read issued now counts, and its rows are in
 * the store afterwards. Elsewhere the store counts if the engine proved it `complete`.
 */
export const currentPositions = async (
  exchange: PositionsExchange,
  complete: boolean,
  waitMs = READ_LIMIT_MS,
): Promise<PositionList | undefined> => {
  if (!hasFreshPositionsRead(exchange)) {
    const open = exchange.store?.positions;
    return complete && open ? { open, skipped: [] } : undefined;
  }
  try {
    const read = positionList(await answered(exchange.readPositions!(), waitMs));
    if (read) exchange.syncAccountState?.();
    return read;
  } catch {
    return undefined; // A failed read proves nothing.
  }
};

/** Both sides of one symbol in a proven list, base units; undefined where the list could not keep its rows. */
export const sideContracts = (
  { open, skipped }: PositionList,
  symbol: string,
): { readonly long: number; readonly short: number } | undefined => {
  if (skipped.includes(symbol)) return undefined;
  const sizeOf = (side: 'long' | 'short') =>
    open
      .filter((row) => row.symbol === symbol && row.side === side)
      .reduce((sum, row) => sum + Math.abs(row.contracts), 0);
  return { long: sizeOf('long'), short: sizeOf('short') };
};

/**
 * Whether a position missing from the store is really closed. Without a fresh read it relies on the engine's flag as it
 * was at this call. To learn what was open before an order, call it before sending, as a fill can clear the flag. To
 * learn whether a listed position has gone since, call it once the row is gone. The returned function resolves with the
 * symbols the current list leaves out, or undefined when nothing proves that list.
 */
export const provePositions = (exchange: PositionsExchange): (() => Promise<readonly string[] | undefined>) => {
  const complete = positionsComplete(exchange);
  return async () => (await currentPositions(exchange, complete))?.skipped;
};
