// Order book ingest benchmark (TEAL-1400): 1,000 levels a side, read the way a live book is.
// Run `yarn bench:books` from packages/safe-cex; with NODE_OPTIONS=--jitless it approximates
// Hermes (mobile), an interpreter. NODE_OPTIONS=--expose-gc adds the memory one book holds.
import type { FixtureLevel } from '../cutover/bookFrameFixture';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { FrameStore } from '../../store/frameStore';
import { bookDeltaFrame, bookMarket, bookSnapshotFrame } from '../cutover/bookFrameFixture';

const LEVELS = 1000;
const CHANGED = 20;
const FRAMES = 300;
const ROUNDS = 15;

const bids = Array.from({ length: LEVELS }, (_, i): FixtureLevel => [50_000 - i * 0.1, 1 + (i % 97)]);
const asks = Array.from({ length: LEVELS }, (_, i): FixtureLevel => [50_000.1 + i * 0.1, 1 + (i % 89)]);
/** `n` resizes a different run of levels each frame; no level is added or removed. */
const changes = (side: FixtureLevel[], n: number) =>
  Array.from({ length: CHANGED }, (_, i): FixtureLevel => [side[(n * 7 + i * 31) % LEVELS][0], 1 + ((n + i) % 101)]);

/** The fastest round: other work on the machine only ever adds time. */
const best = (values: number[]) => Math.min(...values);

for (const [name, market] of Object.entries({
  linear: bookMarket('LINEAR', 0.001),
  inverse: bookMarket('INVERSE', 100, true),
})) {
  const snapshot = bookSnapshotFrame(market, bids, asks);
  const deltas = Array.from({ length: FRAMES }, (_, n) => bookDeltaFrame(market, changes(bids, n), changes(asks, n)));
  const timings: Record<'snapshot' | 'delta', number[]> = { snapshot: [], delta: [] };
  for (let round = -3; round < ROUNDS; round++) {
    const store = new FrameStore();
    let start = performance.now();
    for (let i = 0; i < 50; i++) store.ingest(new Frame(snapshot), { snapshot: true });
    if (round >= 0) timings.snapshot.push((performance.now() - start) / 50);
    let levels = 0;
    start = performance.now();
    for (const buffer of deltas) {
      const frame = new Frame(buffer);
      store.ingest(frame);
      levels = store.books(frame)[0].orderbook.bids.length;
    }
    if (round >= 0) timings.delta.push((performance.now() - start) / FRAMES);
    if (levels !== LEVELS) throw new Error('benchmark store lost book levels');
  }
  for (const kind of ['snapshot', 'delta'] as const)
    console.log(`${name} ${kind}: ${(best(timings[kind]) * 1000).toFixed(0)} µs per frame, ${LEVELS} levels a side`);
  // Both markets make the same objects, so one measurement speaks for both.
  if (globalThis.gc && name === 'linear') {
    globalThis.gc();
    const store = new FrameStore();
    const frames = deltas.slice(0, 100).map((buffer) => new Frame(buffer));
    store.ingest(new Frame(snapshot), { snapshot: true });
    globalThis.gc();
    const before = process.memoryUsage().heapUsed;
    const held = frames.map((frame) => {
      store.ingest(frame);
      return store.books(frame);
    });
    globalThis.gc();
    const bytes = process.memoryUsage().heapUsed - before;
    // Read after the collection, so every book is still alive when it is measured.
    const alive = held.filter(([book]) => book.orderbook.bids.length === LEVELS).length;
    console.log(`${name} memory: ${(bytes / alive / 1024).toFixed(0)} KB per book`);
  }
}
