import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';

import { PositionSide } from '@tealstreet/safe-cex/src/types';

type PositionStore = Pick<Exchange['store'], 'loaded' | 'positions'> &
  Partial<Pick<Exchange['store'], 'positionsCompleteExcept'>> & {
    readonly marketsBySymbol?: Readonly<Record<string, { readonly id: string } | undefined>>;
  };
type Side = 'long' | 'short';

/** The private connection dropped and the positions have not been listed since: the list proves nothing (TEAL-1099). */
export const positionsOutOfDate = ({ loaded }: PositionStore): boolean => loaded?.positionsStale === true;

/** What a list that is whole but for positions on markets we do not list can't show, by their symbol or market id. */
export const positionsMissedByName = (store: Partial<PositionStore>): readonly string[] | undefined => {
  const { loaded, positionsCompleteExcept: names } = store;
  return loaded?.positions === true && loaded.positionsComplete !== true && names?.length ? names : undefined;
};

/**
 * No row for `symbol` means no position there: the list is complete, or names all it misses and not this market
 * (TEAL-1258, the SDK's `positions_complete_for`). A market we do not list needs the whole list. Says nothing of the
 * list's age: check `positionsOutOfDate` too.
 */
export const listCovers = (store: Partial<PositionStore>, symbol: string): boolean => {
  if (store.loaded?.positions !== true) return false;
  if (store.loaded.positionsComplete === true) return true;
  const names = positionsMissedByName(store);
  const market = store.marketsBySymbol?.[symbol];
  return names !== undefined && market !== undefined && !names.includes(symbol) && !names.includes(market.id);
};

const listedOpen = (store: PositionStore, symbol: string, side: Side): boolean | undefined => {
  const { loaded, positions } = store;
  if (loaded?.positions !== true) return undefined;
  const positionSide = side === 'long' ? PositionSide.Long : PositionSide.Short;
  // every row for the side: a venue may report more than one, and one open row makes the side open
  const rows = (positions ?? []).filter((p) => p.symbol === symbol && p.side === positionSide);
  if (rows.length === 0) return listCovers(store, symbol) ? false : undefined;
  if (rows.some((row) => Number.isFinite(row.contracts) && row.contracts !== 0)) return true;
  return rows.every((row) => row.contracts === 0 && row.notional === 0) ? false : undefined;
};

/**
 * Open, flat or unknown. A missing row is flat only on a list that covers its market, and an out-of-date list proves
 * neither open nor flat, however long it lasts.
 */
export const sideOpen = ({ store }: { readonly store: PositionStore }, symbol: string, side: Side) =>
  positionsOutOfDate(store) ? undefined : listedOpen(store, symbol, side);

/**
 * The list shows a position on the side, out of date or not. No proof: only for what goes on protecting a position that
 * may be there (a first stop, more cover, a nearer stop), never to end, cancel or loosen anything.
 */
export const sideShown = ({ store }: { readonly store: PositionStore }, symbol: string, side: Side): boolean =>
  listedOpen(store, symbol, side) === true;
