import { ExchangeError } from './host.mjs';
import { venueFamily } from './venues.mjs';

/** The message hosts match to tell the user their browser has WebAssembly turned off. */
export const WASM_UNAVAILABLE_MESSAGE = 'WebAssembly is unavailable in this browser';

/** A working connection, however slow, delivers something in this time. */
const SILENT_DOWNLOAD_MS = 20_000;

const stalled = () =>
  new ExchangeError('The trading engine stopped downloading', {
    kind: 'network',
    outcome: 'notSent',
    causeCode: 'ENGINE_DOWNLOAD_STALLED',
  });

/**
 * Downloads and sets up one family's engine, giving up on a download that delivers nothing for 20 s.
 *
 * Setting up replaces the module's memory, so a second setup beside an unfinished one could swap the memory of an
 * engine that is already running. This therefore settles only once its own setup has ended, aborted or not: until
 * then every caller shares it, and no other setup can begin.
 */
async function setUp(engine, file) {
  const abort = new AbortController();
  let timer;
  let over = false;
  const heard = () => {
    clearTimeout(timer);
    if (!over) timer = setTimeout(() => abort.abort(stalled()), SILENT_DOWNLOAD_MS);
  };
  const finish = () => {
    over = true;
    clearTimeout(timer);
  };
  heard();
  try {
    const response = await fetch(file, { signal: abort.signal });
    // The engine gets the response itself, so the browser can compile it while it arrives and keep the compiled code.
    void follow(response.clone().body, heard).then(finish, () => undefined);
    await engine.default({ module_or_path: response });
  } catch (error) {
    throw abort.signal.aborted ? stalled() : error;
  } finally {
    finish();
  }
}

/** Reads a copy to its end, only to notice each piece; compiling after the last one may take its time. */
async function follow(body, heard) {
  const reader = body?.getReader();
  while (reader && !(await reader.read()).done) heard();
}

/**
 * Loads a venue's family engine once per family. wasm-bindgen initialization
 * replaces module-wide memory, so concurrent and later accounts share one
 * pending or completed initialization; a failure lets the next load retry.
 * `resolveFamily` maps a venue to its family and throws for a venue this loader
 * must not serve, before any import. `fileOf` is where a family's engine file is; without it the engine fetches its
 * own file, and a silent download is waited for. A realm without `WebAssembly` (Safari's
 * Lockdown Mode, hardened browsers) is refused typed before any import, instead
 * of a ReferenceError from inside wasm-bindgen's init.
 */
export function familyLoader(importFamily, resolveFamily = venueFamily, fileOf = undefined) {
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
          await (fileOf ? setUp(engine, fileOf(family)) : engine.default());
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
