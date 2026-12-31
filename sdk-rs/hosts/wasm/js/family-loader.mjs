import { ExchangeError } from './host.mjs';
import { venueFamily } from './venues.mjs';

/** The message hosts match to tell the user their browser has WebAssembly turned off. */
export const WASM_UNAVAILABLE_MESSAGE = 'WebAssembly is unavailable in this browser';

/**
 * Loads a venue's family engine once per family. wasm-bindgen initialization
 * replaces module-wide memory, so concurrent and later accounts share one
 * pending or completed initialization; a failure lets the next load retry.
 * `resolveFamily` maps a venue to its family and throws for a venue this loader
 * must not serve, before any import. A realm without `WebAssembly` (Safari's
 * Lockdown Mode, hardened browsers) is refused typed before any import, instead
 * of a ReferenceError from inside wasm-bindgen's init.
 */
export function familyLoader(importFamily, resolveFamily = venueFamily) {
  const initialized = new Map();
  return async (venue) => {
    const family = resolveFamily(venue);
    if (typeof WebAssembly !== 'object' || WebAssembly === null) {
      throw new ExchangeError(WASM_UNAVAILABLE_MESSAGE, {
        kind: 'unsupported',
        outcome: 'notSent',
        causeCode: 'WASM_UNAVAILABLE',
      });
    }
    let loading = initialized.get(family);
    if (!loading) {
      loading = Promise.resolve(family)
        .then(importFamily)
        .then(async (engine) => {
          await engine.default();
          return engine;
        });
      initialized.set(family, loading);
      loading.catch(() => {
        if (initialized.get(family) === loading) initialized.delete(family);
      });
    }
    return loading;
  };
}
