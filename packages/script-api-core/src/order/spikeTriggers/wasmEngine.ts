import type { SpikeAccountView, SpikeEngine, SpikeStep, SpikeUnfinished } from './engine';

/** The wasm module's `SpikeEngineHost` (SDK `hosts/wasm/js/engine.d.mts`): every call and answer is JSON text. */
export interface SpikeEngineHost {
  call: (input: string) => string;
  free: () => void;
}

export type SpikeEngineHostClass = new (setup: string) => SpikeEngineHost;

type Answer = {
  readonly steps: SpikeStep[];
  readonly nextWake: number | null;
  readonly watchedSymbols: string[];
  readonly unfinished: readonly SpikeUnfinished[];
};

const NO_VIEW: SpikeAccountView = {
  venue: '',
  markets: [],
  positions: [],
  locked: [],
  hedged: false,
  autoStopLabels: [],
};

export const createWasmSpikeEngine = (host: SpikeEngineHost): SpikeEngine => {
  let latest: Omit<Answer, 'steps'> = { nextWake: null, watchedSymbols: [], unfinished: [] };
  const call = (now: number, view: SpikeAccountView, input: { readonly op: string } & Record<string, unknown>) => {
    const { steps, ...rest } = JSON.parse(host.call(JSON.stringify({ now, view, call: input }))) as Answer;
    latest = rest;
    return steps;
  };
  return {
    configure: (rules, firings, view, now) => call(now, view, { op: 'configure', rules, firings }),
    setSettingsCurrent: (current, revision, view, now) =>
      call(now, view, { op: 'setSettingsCurrent', current, revision }),
    // these two read no account
    setStanding: (standing, takeover, now) => call(now, NO_VIEW, { op: 'setStanding', standing, takeover }),
    resetSymbol: (symbol, now) => call(now, NO_VIEW, { op: 'resetSymbol', symbol }),
    observe: (symbol, last, view, now) => call(now, view, { op: 'observe', symbol, last }),
    recordResult: (firing, result, view, now) => call(now, view, { op: 'recordResult', firing, result }),
    resolve: (id, result, view, now) => call(now, view, { op: 'resolve', id, result }),
    onAccount: (view, now) => call(now, view, { op: 'onAccount' }),
    tick: (view, now) => call(now, view, { op: 'tick' }),
    nextWake: () => latest.nextWake ?? undefined,
    watchedSymbols: () => latest.watchedSymbols,
    unfinished: () => latest.unfinished,
    free: () => host.free(),
  };
};
