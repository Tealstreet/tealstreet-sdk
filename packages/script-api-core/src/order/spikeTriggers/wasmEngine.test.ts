import { expect, it, vi } from 'vitest';

import { createWasmSpikeEngine } from './wasmEngine';

const view = { venue: 'bybit', markets: [], positions: [], locked: [], hedged: false, autoStopLabels: [] };

it('sends each call as the export reads it and keeps what the answer says beside its steps', () => {
  const step = { step: 'record', id: 'f1' };
  const left = { firingId: 'f1', claimed: false, message: null, resting: [] };
  const call = vi.fn((_input: string) =>
    JSON.stringify({ steps: [step], nextWake: 61_000, watchedSymbols: ['BTCUSDT'], unfinished: [left] }),
  );
  const engine = createWasmSpikeEngine({ call, free: vi.fn() });
  expect([engine.nextWake(), engine.watchedSymbols(), engine.unfinished()]).toEqual([undefined, [], []]);
  expect(engine.observe('BTCUSDT', null, view, 5)).toEqual([step]);
  expect(JSON.parse(call.mock.calls[0][0])).toEqual({
    now: 5,
    view,
    call: { op: 'observe', symbol: 'BTCUSDT', last: null },
  });
  expect([engine.nextWake(), engine.watchedSymbols(), engine.unfinished()]).toEqual([61_000, ['BTCUSDT'], [left]]);
});
