import { describe, expect, it, vi } from 'vitest';

import { Frame, SECTION } from '@tealstreet/safe-cex-wasm/wire';
import { RustEngineExchange } from '../exchanges/rust/rust.exchange';
import { MarginType, PositionSide } from '../types';
import { FrameStore } from './frameStore';
import { secondPositionOf } from './secondPosition';

const ROW = {
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  side: PositionSide.Long,
  marginType: MarginType.Isolated,
  contracts: 0.5,
};
const bytes = (rows?: unknown[]) => [1, 2, ...(rows ? new TextEncoder().encode(JSON.stringify(rows)) : [])];

/** One frame carrying these VENUE_STATE bytes, or no section at all. */
const frame = (state?: number[]) => {
  const padded = state ? Math.ceil((state.length + 4) / 8) * 8 : 0;
  const buffer = new ArrayBuffer(state ? 24 + padded : 16);
  const view = new DataView(buffer);
  view.setUint32(0, 0x46584353, true);
  view.setUint16(4, 1, true);
  view.setUint16(6, state ? 1 : 0, true);
  if (state) {
    view.setUint16(16, SECTION.VENUE_STATE, true);
    view.setUint32(20, padded, true);
    view.setUint32(24, state.length, true);
    new Uint8Array(buffer, 28).set(state);
  }
  return new Frame(buffer);
};

describe('FrameStore.secondPositions', () => {
  it('reads the rows, keeps them across deltas without the section, and forgets them when they end', () => {
    const store = new FrameStore();
    expect(store.secondPositions).toEqual([]);
    store.ingest(frame(bytes([ROW])), { snapshot: true });
    expect(store.secondPositions).toEqual([ROW]);
    store.ingest(frame());
    expect(store.secondPositions).toBe(store.secondPositions);
    expect(store.secondPositions).toEqual([ROW]);
    store.ingest(frame(bytes()));
    expect(store.secondPositions).toEqual([]);
  });

  it.each([
    ['an engine with none', bytes([]), {}, true],
    ['one with some', bytes([ROW]), {}, true],
    ['an older one, which writes nothing', bytes(), {}, false],
    ['a list still being read', bytes([]), { positionsComplete: undefined }, false],
    ['a list from before the connection dropped', bytes([ROW]), { positionsStale: true }, false],
    ['no list yet', bytes([]), { positions: false }, false],
  ])('knows whether the rows are all there is: %s', (_what, state, loaded, known) => {
    const store = new FrameStore();
    store.ingest(frame(state), { snapshot: true });
    vi.spyOn(store, 'loaded', 'get').mockReturnValue({
      ...store.loaded,
      positions: true,
      positionsComplete: true,
      ...loaded,
    });
    expect(store.secondPositionsKnown).toBe(known);
  });

  // The last fill's ID, then its two numbers: what `export_venue_state` of `sdk-rs/venues/blofin` ends with.
  const blofin = (text: string) => [2, 1, ...new TextEncoder().encode(`order-1...${text}`), ...Array(16).fill(0)];
  it.each([
    ['one', blofin(`second-positions:${JSON.stringify([ROW])}`), [ROW], true],
    ['none', blofin('second-positions:[]'), [], true],
    ['an older server, which writes nothing', blofin(''), [], false],
    // Version 1: the flags, the number of sources (91 is `[`) and their bytes.
    ['a version 1 server with no order', [1, 3, ...Array(8).fill(0)], [], false],
    ['a version 1 server with 91 orders', [1, 3, 91, 0, 0, 0, 2, 0, 0, 0, 49, 50, ...Array(16).fill(0)], [], false],
    ['rows it cannot read', blofin('second-positions:[{'), [], false],
  ])('reads them behind the last fill of a BloFin stream: %s', (_what, state, rows, known) => {
    const store = new FrameStore();
    store.ingest(frame(state), { snapshot: true });
    vi.spyOn(store, 'loaded', 'get').mockReturnValue({ ...store.loaded, positions: true, positionsComplete: true });
    expect(store.secondPositions).toEqual(rows);
    expect(store.secondPositionsKnown).toBe(known);
  });

  it('is empty on another version', () => {
    const store = new FrameStore();
    store.ingest(frame([2, ...bytes([ROW]).slice(1)]), { snapshot: true });
    expect(store.secondPositions).toEqual([]);
  });
});

it.each([
  ['okx', [ROW]],
  ['okxeu', [ROW]],
  ['blofin', [ROW]],
  // Its bytes mean something else.
  ['bitget', []],
])('RustEngineExchange.secondPositions on %s', (name, rows) => {
  const store = { secondPositions: [ROW] };
  expect(Reflect.get(RustEngineExchange.prototype, 'secondPositions', { name, store })).toEqual(rows);
});

it.each([
  ['okx', false, false],
  ['okx', true, true],
  ['blofin', false, false],
  // Only those two have them, so elsewhere "none" is always known.
  ['bybit', false, true],
])('RustEngineExchange.secondPositionsKnown on %s with %s', (name, written, known) => {
  const store = { secondPositionsKnown: written };
  expect(Reflect.get(RustEngineExchange.prototype, 'secondPositionsKnown', { name, store })).toBe(known);
});

it('finds the one behind a listed position by the ID they share', () => {
  expect(secondPositionOf([ROW], { id: 'BTCUSDT' })).toBe(ROW);
  expect(secondPositionOf([ROW], { id: 'BTCUSDT:short' })).toBeUndefined();
  expect(secondPositionOf(undefined, ROW)).toBeUndefined();
});
