import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { SpikeMessage, SpikeStopsHeld, SpikeUnfinished } from './engine';
import type { SpikeFirings } from './types';

import { positionsOutOfDate } from '../positionSideOpen';
import { spikeStopsLeftMessage } from './stopsLeft';

/**
 * Whether an order missing from the list is gone. A list that is not loaded, or out of date since the private connection
 * dropped, may miss one that is still open: what was left behind is handed out only once, so it waits for a current list.
 */
export const ordersCurrent = ({ loaded }: Pick<Exchange['store'], 'loaded'>): boolean =>
  loaded.orders === true && loaded.ordersStale !== true;

/** What was left behind is worded from the positions too, so its one telling waits for both lists. */
export const leftBehindReady = (store: Pick<Exchange['store'], 'loaded' | 'positions'>): boolean =>
  ordersCurrent(store) && store.loaded.positions === true && !positionsOutOfDate(store);

export type IsFlat = (symbol: string, side: 'long' | 'short') => boolean;

/** Looked at afresh: the earlier host ended before it knew, and the position may be proven closed by now. */
const stopsMessage = (
  { orderIds, message, close }: SpikeStopsHeld,
  isOpen: (orderId: string) => boolean,
  isFlat: IsFlat | undefined,
): readonly SpikeMessage[] => {
  const open = orderIds.filter(isOpen);
  if (open.length === 0) return [];
  if (!close || !isFlat?.(close.symbol, close.positionSide)) return [message];
  const unknown = open.filter((id) => close.unknownIds.includes(id));
  const ownLeft = unknown.length < open.length;
  return [
    spikeStopsLeftMessage(close, {
      cause: ownLeft ? 'unconfirmed' : 'sideUnknown',
      mayOpen: open.some((id) => close.openingIds.includes(id)),
      ...(ownLeft && unknown.length > 0 ? { keptUnknown: true } : {}),
    }),
  ];
};

/** What an earlier page or session left behind that is worth telling: its unsent steps and its limits still open. */
export const spikeLeftovers = (
  rows: readonly SpikeUnfinished[],
  firings: SpikeFirings,
  isOpen: (orderId: string) => boolean,
  /** Whether a current list proves the side has no position; without it the saved words stand. */
  isFlat?: IsFlat,
): { readonly messages: readonly SpikeMessage[]; readonly open: readonly SpikeMessage[] } => {
  const recorded = new Set(Object.values(firings).flatMap((list) => list.map((firing) => firing.id)));
  // a claim the server never got fired nothing
  const fired = rows.filter((row) => row.claimed || recorded.has(row.firingId));
  return {
    messages: fired.flatMap((row) => [
      ...(row.message ? [row.message] : []),
      ...(row.stops ? stopsMessage(row.stops, isOpen, isFlat) : []),
    ]),
    open: fired.flatMap((row) =>
      row.resting.filter((limit) => limit.orderIds.some(isOpen)).map((limit) => limit.order),
    ),
  };
};
