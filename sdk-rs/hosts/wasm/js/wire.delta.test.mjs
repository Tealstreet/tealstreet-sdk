// TEAL-406: revision-2 native sections through NativeSectionState reproduce the
// revision-1 table byte for byte. The fixture is the Rust encoder's own burst
// (engine/examples/scxf_delta_corpus, checked current by engine/tests/store_frame_delta.rs):
// each frame both as a pre-TEAL-406 client receives it and as revision-2 patches.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { Frame, NativeSectionState, NATIVE_DELTA_REVISION, SECTION } from './wire.mjs';
import { frameOf, nativeValue, rawPayload } from '../../scxf-native/js/encode.mjs';

const KINDS = [26, 27, 28, 29, 30, 31, 32, 33, 39];

function corpus() {
  const bytes = readFileSync(new URL('../../scxf-native/tests/fixtures/delta-corpus.bin', import.meta.url));
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let at = 0;
  const blob = () => {
    const n = view.getUint32(at, true);
    const out = new Uint8Array(bytes.subarray(at + 4, at + 4 + n));
    at += 4 + n;
    return out.buffer;
  };
  const frames = [];
  at = 4;
  for (let n = view.getUint32(0, true); n > 0; n--) frames.push({ full: blob(), delta: blob() });
  assert.equal(at, bytes.length);
  return frames;
}

/** The section's revision-1 payload as written in the frame. */
const payloadOf = (frame, kind) => {
  const section = frame.first(kind);
  return section && new Uint8Array(frame.buffer, section.offset, section.length);
};

test('patches reproduce every full table byte for byte', () => {
  const state = new NativeSectionState();
  let patched = 0;
  let compared = 0;
  for (const [n, { full, delta }] of corpus().entries()) {
    const whole = new Frame(full);
    const frame = new Frame(delta);
    for (const kind of KINDS) {
      const section = frame.first(kind);
      if (!section) continue;
      assert.equal(section.revision, NATIVE_DELTA_REVISION);
      if (frame.view.getUint32(section.offset + 4, true) !== 0) patched++;
      const value = state.read(frame, kind);
      // Re-encoding the held value gives the Rust encoder's revision-1 bytes.
      assert.deepEqual(nativeValue(value), payloadOf(whole, kind), `frame ${n} kind ${kind}`);
      assert.deepEqual(value, whole.nativeStoreSection(kind), `frame ${n} kind ${kind}`);
      compared++;
    }
  }
  assert.ok(patched > 150, `patched ${patched}`);
  assert.ok(compared > 200, `compared ${compared}`);
});

test('unchanged rows keep their identity across patches', () => {
  const state = new NativeSectionState();
  let kept = 0;
  let previous;
  for (const { delta } of corpus()) {
    const twaps = new Frame(delta).activeTWAPs(state);
    if (previous) {
      for (const row of twaps) {
        const before = previous.find((old) => old.id === row.id);
        if (before && JSON.stringify(before) === JSON.stringify(row)) {
          assert.equal(row, before);
          kept++;
        }
      }
    }
    previous = twaps;
  }
  assert.ok(kept > 20, `kept ${kept}`);
});

test('a missed frame refuses every later patch until a whole section, then recovers', () => {
  const frames = corpus();
  const state = new NativeSectionState();
  for (const { delta } of frames.slice(0, 5)) for (const kind of KINDS) state.read(new Frame(delta), kind);
  const next = new Frame(frames[6].delta);
  const patchedKind = KINDS.find((kind) => next.first(kind) && next.view.getUint32(next.first(kind).offset + 4, true) !== 0);
  assert.throws(() => state.read(next, patchedKind), /base mismatch; snapshot required/);
  assert.throws(() => state.read(new Frame(frames[7].delta), patchedKind), /base mismatch/);
  // The snapshot resets the state and the server's baseline; its first section is whole.
  state.reset();
  const whole = new Frame(frames[0].delta);
  assert.deepEqual(state.read(whole, SECTION.ORDERS_RISK), new Frame(frames[0].full).ordersRisk());
});

test('without a state a whole revision-2 section reads and a patch refuses', () => {
  const [first, second] = corpus();
  assert.deepEqual(new Frame(first.delta).displayedPositions(), new Frame(first.full).displayedPositions());
  assert.throws(() => new Frame(second.delta).ordersRisk(), /snapshot required/);
  // Managed-order validation still runs on the patched table.
  const state = new NativeSectionState();
  for (const { delta, full } of corpus().slice(0, 4)) {
    assert.deepEqual(new Frame(delta).managedOrders(state), new Frame(full).managedOrders());
  }
});

/** One revision-2 section: base, version, then raw value bytes. */
const deltaFrame = (kind, base, version, body) => {
  const payload = rawPayload([...u32(base), ...u32(version), ...body]);
  return new Frame(frameOf([{ kind, revision: 2, bytes: payload }]).buffer);
};
const u32 = (n) => [n & 255, (n >>> 8) & 255, (n >>> 16) & 255, n >>> 24];
const text = (s) => [...u32(s.length), ...new TextEncoder().encode(s)];
const tagged = (value) => [...nativeValue(value).subarray(4, 4 + new DataView(nativeValue(value).buffer).getUint32(0, true))];

test('malformed patches refuse and forget only their kind', () => {
  const kind = SECTION.ACTIVE_CHASERS;
  const rows = [{ id: 'a', n: 1 }, { id: 'b', n: 2 }];
  const fresh = () => {
    const state = new NativeSectionState();
    state.read(deltaFrame(kind, 0, 1, tagged(rows)), kind);
    state.read(deltaFrame(SECTION.ORDERS_RISK, 0, 1, tagged({ x: 1 })), SECTION.ORDERS_RISK);
    return state;
  };
  const good = [8, 1, 1, 2, ...tagged({ id: 'b', n: 3 }), 0, 0];
  assert.deepEqual(fresh().read(deltaFrame(kind, 1, 2, good), kind), [{ id: 'a', n: 1 }, { id: 'b', n: 3 }]);
  const cases = {
    'unknown shape': [8, 3, 0, 0, 0],
    'position past the end': [8, 1, 1, 4, ...tagged({ id: 'c' }), 0, 0],
    'row changes its id': [8, 1, 1, 2, ...tagged({ id: 'z', n: 3 }), 0, 0],
    'added row reuses an id': [8, 1, 1, 1, ...tagged({ id: 'a' }), 0, 0],
    'the same child twice': [8, 1, 2, 0, ...tagged({ id: 'a' }), 0, ...tagged({ id: 'a' }), 0, 0],
    'deleting a replaced child': [8, 1, 1, 0, ...tagged({ id: 'a' }), 1, 0, 0],
    'order count wrong': [8, 1, 0, 0, 2, 0],
    'order repeats a child': [8, 1, 0, 0, 3, 0, 0],
    'overlong varint': [8, 1, 0x80, 0x00, 0, 0],
    'patch of an added child': [8, 1, 1, 1, 8, 0, 0, 0, 0, 0, 0],
    'patch of a record as an array': [8, 0, 0, 0, 0],
    'trailing bytes': [8, 1, 0, 0, 0, 1],
  };
  for (const [name, body] of Object.entries(cases)) {
    const state = fresh();
    assert.throws(() => state.read(deltaFrame(kind, 1, 2, body), kind), Error, name);
    assert.throws(() => state.read(deltaFrame(kind, 2, 3, [8, 1, 0, 0, 0]), kind), /base mismatch/, name);
    assert.deepEqual(state.read(deltaFrame(SECTION.ORDERS_RISK, 1, 2, [8, 0, 1, 0, ...tagged(2), 0, 0]), SECTION.ORDERS_RISK), { x: 2 }, name);
  }
  // A record names old keys in JS property order and adds new keys by text.
  const state = new NativeSectionState();
  state.read(deltaFrame(SECTION.DISPLAYED_MARGIN, 0, 1, tagged({ b: 1, 10: 2 })), SECTION.DISPLAYED_MARGIN);
  const patch = [8, 0, 2, 2, ...tagged(5), 3, ...text('c').slice(4), ...tagged(6), 0, 0];
  assert.deepEqual(state.read(deltaFrame(SECTION.DISPLAYED_MARGIN, 1, 2, patch), SECTION.DISPLAYED_MARGIN), { 10: 2, b: 5, c: 6 });
});

test('reading the same patched frame again gives the same table', () => {
  const [first, second] = corpus();
  const state = new NativeSectionState();
  new Frame(first.delta).ordersRisk(state);
  const frame = new Frame(second.delta);
  const once = frame.ordersRisk(state);
  assert.equal(new Frame(second.delta).ordersRisk(state), once);
  assert.deepEqual(once, new Frame(second.full).ordersRisk());
});

test('the JS reader refuses what the native decoder refuses (review A)', () => {
  const kind = SECTION.ACTIVE_CHASERS;
  // A keyed add onto rows without distinct string ids.
  const state = new NativeSectionState();
  state.read(deltaFrame(kind, 0, 1, tagged([{ a: 1 }])), kind);
  assert.throws(() => state.read(deltaFrame(kind, 1, 2, [8, 1, 1, 1, ...tagged({ id: 'x' }), 0, 0]), kind), /invalid native store patch/);
  // Non-zero padding refuses even on the idempotent re-read path.
  const held = new NativeSectionState();
  held.read(deltaFrame(kind, 0, 1, tagged([])), kind);
  const frame = deltaFrame(kind, 1, 1, [8, 1, 0, 0, 0]);
  const section = frame.first(kind);
  frame.bytes[section.offset + section.length - 1] = 1;
  assert.throws(() => held.read(frame, kind), /padding/);
});

test('a whole section keeps the identity of every equal row', () => {
  const kind = SECTION.DISPLAYED_POSITIONS;
  const rows = [{ id: 'a', n: 1, nested: { x: -0 } }, { id: 'b', n: 2 }];
  const state = new NativeSectionState();
  const first = state.read(deltaFrame(kind, 0, 1, tagged(rows)), kind);
  const again = state.read(deltaFrame(kind, 0, 2, tagged([{ id: 'b', n: 3 }, rows[0]])), kind);
  assert.equal(again[1], first[0]);
  assert.notEqual(again[0], first[1]);
  assert.deepEqual(again, [{ id: 'b', n: 3 }, rows[0]]);
  // -0 and 0 are different values, so a row whose -0 became 0 is new.
  const changed = state.read(deltaFrame(kind, 0, 3, tagged([{ id: 'b', n: 3 }, { id: 'a', n: 1, nested: { x: 0 } }])), kind);
  assert.notEqual(changed[1], first[0]);
  assert.equal(changed[0], again[0]);
  const margin = SECTION.DISPLAYED_MARGIN;
  const records = new NativeSectionState();
  const before = records.read(deltaFrame(margin, 0, 1, tagged({ a: { v: 1 }, b: { v: 2 } })), margin);
  const after = records.read(deltaFrame(margin, 0, 2, tagged({ a: { v: 1 }, b: { v: 3 } })), margin);
  assert.equal(after.a, before.a);
  assert.deepEqual(after.b, { v: 3 });
});

test('an equal whole section, then a one-row patch, keeps every untouched row', () => {
  const kind = SECTION.ACTIVE_CHASERS;
  const rows = [{ id: 'a', n: 1 }, { id: 'b', n: 2 }, { id: 'c', n: 3 }];
  const state = new NativeSectionState();
  const first = state.read(deltaFrame(kind, 0, 1, tagged(rows)), kind);
  const whole = state.read(deltaFrame(kind, 0, 2, tagged(rows)), kind);
  assert.ok(whole.every((row, i) => row === first[i]));
  // Patch row b only (position 1): a and c stay the objects first decoded.
  const patched = state.read(deltaFrame(kind, 2, 3, [8, 1, 1, 2, 8, 0, 1, 2, ...tagged(9), 0, 0, 0, 0]), kind);
  assert.deepEqual(patched, [{ id: 'a', n: 1 }, { id: 'b', n: 9 }, { id: 'c', n: 3 }]);
  assert.equal(patched[0], first[0]);
  assert.equal(patched[2], first[2]);
  assert.notEqual(patched[1], first[1]);
});
