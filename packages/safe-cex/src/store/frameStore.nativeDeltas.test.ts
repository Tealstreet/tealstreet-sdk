import { readFileSync } from 'node:fs';

import { describe, expect, it } from 'vitest';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { FrameStore } from './frameStore';

// TEAL-406: the Rust encoder's burst (engine/examples/scxf_delta_corpus), each
// frame as a full-table client and as a revision-2 (patch) client receives it.
function corpus(): { full: ArrayBuffer; delta: ArrayBuffer }[] {
  const bytes = readFileSync('../../sdk-rs/hosts/scxf-native/tests/fixtures/delta-corpus.bin');
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let at = 4;
  const blob = () => {
    const n = view.getUint32(at, true);
    const out = new Uint8Array(bytes.subarray(at + 4, at + 4 + n));
    at += 4 + n;
    return out.buffer;
  };
  const frames = [];
  for (let n = view.getUint32(0, true); n > 0; n--) frames.push({ full: blob(), delta: blob() });
  return frames;
}

const derived = (store: FrameStore) => ({
  socketHealth: store.data.socketHealth,
  activeChasers: store.data.activeChasers,
  activeTWAPs: store.data.activeTWAPs,
  ordersRisk: store.data.ordersRisk,
  displayedPositions: store.data.displayedPositions,
  displayedMargin: store.data.displayedMargin,
  balanceInfo: store.data.balance.info,
});

describe('native section patches (TEAL-406)', () => {
  it('publish the same account state as whole tables, frame by frame', () => {
    const whole = new FrameStore();
    const patched = new FrameStore();
    for (const [index, { full, delta }] of corpus().entries()) {
      const options = { snapshot: index === 0, seq: index + 1 };
      whole.ingest(new Frame(full), options);
      patched.ingest(new Frame(delta), options);
      expect(derived(patched)).toEqual(derived(whole));
    }
  });

  it('keep an unchanged section identical and refuse a broken chain until a snapshot', () => {
    const frames = corpus();
    const store = new FrameStore();
    store.ingest(new Frame(frames[0].delta), { snapshot: true, seq: 1 });
    store.ingest(new Frame(frames[1].delta), { seq: 2 });
    const twaps = store.data.activeTWAPs;
    // A frame applied out of its stream (as after a lost one) cannot patch.
    expect(() => store.apply(new Frame(frames[3].delta))).toThrow();
    // The snapshot (the server's new pump starts whole) recovers.
    store.ingest(new Frame(frames[0].delta), { snapshot: true, seq: 1 });
    store.ingest(new Frame(frames[1].delta), { seq: 2 });
    expect(store.data.activeTWAPs).toEqual(twaps);
  });
});
