/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here only for its venue list. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
/** No send is in flight in a case, so none holds back a leftover stop's cancel. */
export const ledgerOf = (): { sends: [] } => ({ sends: [] });
/** The web asks this before it loosens a stop (NX #12454). No fill is heard here, so no count leaves one out (TEAL-1150). */
export const countMayBeLow = (): boolean => false;
