/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;
/** The real gate registers these as it loads, and it is loaded here only for its venue list. */
export const setSendsDroppedListener = (): void => undefined;
export const setReadBinding = (): void => undefined;
