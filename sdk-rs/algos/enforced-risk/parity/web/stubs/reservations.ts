/** `scheduleVenueReads`: no venue read loop (the maintainer tests mock it). */
export const scheduleVenueReads = (): void => undefined;

/** The real gate module registers these two on load. */
export const setReadBinding = (): void => undefined;
export const setSendsDroppedListener = (): void => undefined;
