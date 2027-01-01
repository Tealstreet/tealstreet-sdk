import { describe, expect, it } from 'vitest';

import { Frame, SECTION } from '@tealstreet/safe-cex-wasm/wire';
import { RustEngineExchange } from '../exchanges/rust/rust.exchange';
import { MarginType, PositionSide } from '../types';
import { FrameStore } from './frameStore';
import { secondPositionOf } from './secondPosition';

const ROW = { symbol: 'BTCUSDT', side: PositionSide.Long, marginType: MarginType.Isolated, contracts: 0.5 };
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

  it('is empty on another version', () => {
    const store = new FrameStore();
    store.ingest(frame([2, ...bytes([ROW]).slice(1)]), { snapshot: true });
    expect(store.secondPositions).toEqual([]);
  });
});

it.each([
  ['okx', [ROW]],
  ['okxeu', [ROW]],
  // Its bytes mean something else.
  ['bitget', []],
])('RustEngineExchange.secondPositions on %s', (name, rows) => {
  const store = { secondPositions: [ROW] };
  expect(Reflect.get(RustEngineExchange.prototype, 'secondPositions', { name, store })).toEqual(rows);
});

it('finds the one behind a listed position by market and side', () => {
  expect(secondPositionOf([ROW], { symbol: 'BTCUSDT', side: PositionSide.Long })).toBe(ROW);
  expect(secondPositionOf([ROW], { symbol: 'BTCUSDT', side: PositionSide.Short })).toBeUndefined();
  expect(secondPositionOf(undefined, ROW)).toBeUndefined();
});
