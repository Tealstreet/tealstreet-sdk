import { AsyncLocalStorage } from 'node:async_hooks';

/** How many typed symbols fitted no market, so the symbol selected before them came back. */
let refusals = 0;
const whenTyped = new AsyncLocalStorage<number>();

export const noteSymbolRefused = (): void => void (refusals += 1);
export const symbolRefusals = (): number => refusals;

/** Runs a command line as typed after `typedAt` refusals: a later one means it was meant for another symbol. */
export const runAsTyped = <T>(typedAt: number, run: () => T): T => whenTyped.run(typedAt, run);
export const refusalsWhenTyped = (): number => whenTyped.getStore() ?? refusals;
export const symbolRefusedSince = (typedAt = refusalsWhenTyped()): boolean => typedAt !== refusals;
