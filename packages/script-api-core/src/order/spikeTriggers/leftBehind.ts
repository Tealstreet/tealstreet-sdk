import type { SpikeMessage, SpikeUnfinished } from './engine';
import type { SpikeFirings } from './types';

/** What an earlier page or session left behind that is worth telling: its unsent steps and its limits still open. */
export const spikeLeftovers = (
  rows: readonly SpikeUnfinished[],
  firings: SpikeFirings,
  isOpen: (orderId: string) => boolean,
): { readonly messages: readonly SpikeMessage[]; readonly open: readonly SpikeMessage[] } => {
  const recorded = new Set(Object.values(firings).flatMap((list) => list.map((firing) => firing.id)));
  // a claim the server never got fired nothing
  const fired = rows.filter((row) => row.claimed || recorded.has(row.firingId));
  return {
    messages: fired.flatMap((row) => [
      ...(row.message ? [row.message] : []),
      ...(row.stops?.orderIds.some(isOpen) ? [row.stops.message] : []),
    ]),
    open: fired.flatMap((row) =>
      row.resting.filter((limit) => limit.orderIds.some(isOpen)).map((limit) => limit.order),
    ),
  };
};
