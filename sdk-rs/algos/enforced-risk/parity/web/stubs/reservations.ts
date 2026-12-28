import { world } from './world';

/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here for its venue list and `placementAmountOf`. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
/** No send is in flight in a case, so none holds back a leftover stop's cancel. */
export const ledgerOf = (): { sends: [] } => ({ sends: [] });
/** The web asks this before it loosens a stop (NX #12454). The case says for which side, and from when to when (TEAL-1214). */
export const countMayBeLow = (_account: string, _symbol: string, side: 'long' | 'short'): boolean =>
  world.lowSide === side;
