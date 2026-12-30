import { world } from './world';

/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here for its venue list and `placementAmountOf`. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
/** The sends in flight: a case's openings sent and not yet listed, and the planned-stop family's ledger. */
export const ledgerOf = () => ({ ...world.ledger, sends: [...world.ledger.sends, ...world.opening()] });
/** The web asks this before it loosens a stop (NX #12454). No fill is heard here, so no count leaves one out (TEAL-1150). */
export const countMayBeLow = (): boolean => false;
/** The gate's own book asks this. No send of a case is an unanswered one with a row, so none is left out. */
export const withoutUnansweredSendRows = <T>(_account: string, _symbol: string, rows: T): T => rows;
