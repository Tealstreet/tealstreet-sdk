import { describe, expect, it } from 'vitest';

import { Frame, SECTION } from '@tealstreet/safe-cex-wasm/wire';
import { RustEngineExchange } from '../exchanges/rust/rust.exchange';
import { FrameStore } from './frameStore';

/** One frame carrying `[version, flags]` as VENUE_STATE, or no section at all. */
const frame = (state?: number[]) => {
  const buffer = new ArrayBuffer(state ? 32 : 16);
  const view = new DataView(buffer);
  view.setUint32(0, 0x46584353, true);
  view.setUint16(4, 1, true);
  view.setUint16(6, state ? 1 : 0, true);
  if (state) {
    view.setUint16(16, SECTION.VENUE_STATE, true);
    view.setUint32(20, 8, true);
    view.setUint32(24, state.length, true);
    new Uint8Array(buffer, 28).set(state);
  }
  return new Frame(buffer);
};
const DETECTED = 1;
const UTA = 2;

// TEAL-1090: the close sizing counts stops unless this says 'uta', so every doubt must read as unknown.
describe('FrameStore.bitgetAccountMode', () => {
  it.each([
    ['nothing yet', undefined, undefined],
    ['an undetected account', [2, 0], undefined],
    ['a promotion still being confirmed', [2, UTA], undefined],
    ['a detected Classic account', [2, DETECTED], 'classic'],
    ['a detected unified account', [2, DETECTED | UTA], 'uta'],
    ['a version 1 source', [1, DETECTED | UTA], 'uta'],
    ['a version it does not know', [3, DETECTED | UTA], undefined],
    ['a cut-off section', [2], undefined],
  ])('reads %s', (_name, state, mode) => {
    const store = new FrameStore();
    store.ingest(frame(state), { snapshot: true });
    expect(store.bitgetAccountMode).toBe(mode);
  });

  it('is known from the first snapshot, as a reload or a second tab receives it', () => {
    const late = new FrameStore();
    late.ingest(frame([2, DETECTED]), { snapshot: true });
    expect(late.bitgetAccountMode).toBe('classic');
  });

  it('follows a promotion to unified and keeps the mode across deltas that do not repeat it', () => {
    const store = new FrameStore();
    store.ingest(frame([2, DETECTED]), { snapshot: true });
    store.ingest(frame());
    expect(store.bitgetAccountMode).toBe('classic');
    store.ingest(frame([2, UTA]));
    expect(store.bitgetAccountMode).toBeUndefined();
    store.ingest(frame([2, DETECTED | UTA]));
    expect(store.bitgetAccountMode).toBe('uta');
  });

  it('forgets the mode on a snapshot without it and on reset', () => {
    const store = new FrameStore();
    store.ingest(frame([2, DETECTED | UTA]), { snapshot: true });
    store.ingest(frame(), { snapshot: true });
    expect(store.bitgetAccountMode).toBeUndefined();
    store.ingest(frame([2, DETECTED | UTA]));
    store.reset();
    expect(store.bitgetAccountMode).toBeUndefined();
  });
});

describe('RustEngineExchange.bitgetAccountMode', () => {
  const mode = (name: string) =>
    Reflect.get(RustEngineExchange.prototype, 'bitgetAccountMode', { name, store: { bitgetAccountMode: 'uta' } });

  it.each(['bitget', 'bitgetusdc', 'bitgetinverse'])('reads its store on %s', (name) => {
    expect(mode(name)).toBe('uta');
  });

  // OKX and others put their own bytes in VENUE_STATE.
  it('answers nothing on another venue', () => {
    expect(mode('okx')).toBeUndefined();
  });
});
