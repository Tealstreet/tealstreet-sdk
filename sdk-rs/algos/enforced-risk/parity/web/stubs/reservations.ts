/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here for its venue list and `placementAmountOf`. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
/** No send is in flight in a case, so none holds back a leftover stop's cancel. */
export const ledgerOf = (): { sends: [] } => ({ sends: [] });
