// Account-frame ingest benchmark (TEAL-391): the live reader against the frozen
// pre-change reader, over the torture harness's 200-order / 25-position stream.
// Each frame is read the way FrameStore.apply reads it. Engine-neutral, so the same
// file can be bundled for the Hermes CLI; run on Node with `yarn bench-wire`.
import * as current from './wire.mjs';
import * as reference from './wire-reference.fixture.mjs';
import { accountStream } from './wire-bench-frames.mjs';

const now = globalThis.performance?.now ? () => globalThis.performance.now() : () => Date.now();
const log = typeof globalThis.print === 'function' && typeof globalThis.console === 'undefined' ? globalThis.print : console.log;

function ingest(wire, buffer) {
  const frame = new wire.Frame(buffer);
  let sink = 0;
  const orders = frame.orders();
  for (let i = 0; i < orders.count; i++) {
    sink += orders.id(i).length + orders.symbol(i).length;
    sink += (orders.clientOrderId(i)?.length ?? 0) + (orders.parentId(i)?.length ?? 0);
    sink += orders.price[i] + orders.amount[i] + orders.enums[i];
  }
  const positions = frame.positions();
  for (let i = 0; i < positions.count; i++) sink += positions.id(i).length + positions.symbol(i).length;
  for (const read of ['requestStats', 'socketHealth', 'activeChasers', 'activeTWAPs', 'ordersRisk', 'displayedPositions', 'displayedMargin', 'balanceInfo', 'managedOrders'])
    if (frame[read]() !== undefined) sink++;
  return sink;
}

const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];

function bench({ frames = 1000, rounds = 9 } = {}) {
  const results = [];
  for (const revision of [1, 0]) {
    const stream = accountStream({ frames, revision });
    const timings = { reference: [], current: [] };
    for (let round = -2; round < rounds; round++) {
      for (const [name, wire] of round % 2 ? [['current', current], ['reference', reference]] : [['reference', reference], ['current', current]]) {
        const start = now();
        for (const buffer of stream) ingest(wire, buffer);
        if (round >= 0) timings[name].push(now() - start);
      }
    }
    const before = median(timings.reference);
    const after = median(timings.current);
    results.push({ revision, frames, before, after, saved: 1 - after / before });
    log(`native text revision ${revision}: ${before.toFixed(1)} ms -> ${after.toFixed(1)} ms per ${frames} frames (${((1 - after / before) * 100).toFixed(1)}% less)`);
  }
  return results;
}

// A Hermes bundle may set `globalThis.wireBench` ({ frames, rounds }) for a shorter run.
bench(globalThis.wireBench);
