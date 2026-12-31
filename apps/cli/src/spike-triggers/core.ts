import type { SpikeEngineHostClass } from '@tealstreet/script-api-core/src/order/spikeTriggers/wasmEngine';

let hostClass: SpikeEngineHostClass | undefined;

/** `rust-engine.ts` registers the class when it loads, as it does Auto SL's maintainer. */
export const setSpikeEngineHostClass = (next: SpikeEngineHostClass | undefined): void => {
  hostClass = next;
};

/** Imports the engine only when a rule needs it: loading it reads the wasm asset. */
export const loadSpikeEngineHost = async (): Promise<SpikeEngineHostClass> => {
  if (!hostClass) await (await import('../rust-engine')).loadBundledRustEngine();
  if (!hostClass) throw new Error('this CLI build has no spike rule engine; update the CLI');
  return hostClass;
};
