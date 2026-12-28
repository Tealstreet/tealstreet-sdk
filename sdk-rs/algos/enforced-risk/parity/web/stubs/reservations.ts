import { world } from './world';

/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here for its venue list and `placementAmountOf`. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
/** The case's sends in flight, each of which holds back a leftover stop's cancel. */
export const ledgerOf = () => ({ sends: world.opening() });
/** The web asks this before it loosens a stop (NX #12454). No fill is heard here, so no count leaves one out (TEAL-1150). */
export const countMayBeLow = (): boolean => false;
