export { loadEngine } from './loader.mjs';

/** Loads the standalone policy wasm and creates one page tracker. */
export function loadPlannedStopPolicy(): Promise<{ command(json: string): string; free(): void }>;
