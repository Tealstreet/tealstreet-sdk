import { world } from './world';

/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here only for its venue list. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
/** The case's sends in flight, each of which holds back a leftover stop's cancel. */
export const ledgerOf = () => ({ sends: world.opening() });
