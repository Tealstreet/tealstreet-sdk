// TEAL-391: the live reader must decode every corpus frame exactly as the frozen
// pre-change reader does: same values, key order, property descriptors, signed zero
// and NaN, and the same error for every malformed frame.
import assert from 'node:assert/strict';
import { test } from 'node:test';

import * as current from './wire.mjs';
import * as reference from './wire-reference.fixture.mjs';
import { accountStream, assembleFrame, nativeValue } from './wire-bench-frames.mjs';

const NATIVE = ['socketHealth', 'activeChasers', 'activeTWAPs', 'ordersRisk', 'displayedPositions', 'displayedMargin', 'balanceInfo', 'managedOrders', 'requestStats'];

/** A structural description that distinguishes everything a consumer could observe. */
function describe(value, seen = new Map()) {
  if (value === undefined) return ['undefined'];
  if (value === null) return ['null'];
  if (typeof value === 'number') return ['number', Object.is(value, -0) ? '-0' : String(value)];
  if (typeof value === 'string' || typeof value === 'boolean') return [typeof value, value];
  if (typeof value === 'function') return ['function'];
  if (ArrayBuffer.isView(value)) return [value.constructor.name, Array.from(value, (n) => describe(n))];
  if (seen.has(value)) return ['cycle'];
  seen.set(value, true);
  const prototype = Object.getPrototypeOf(value);
  const kind = prototype === Array.prototype ? 'array' : prototype === Object.prototype ? 'object' : prototype === Map.prototype ? 'map' : 'other';
  if (kind === 'map') return ['map', [...value].map(([k, v]) => [describe(k, seen), describe(v, seen)])];
  return [kind, Reflect.ownKeys(value).map((key) => {
    const { value: own, get, set, ...flags } = Object.getOwnPropertyDescriptor(value, key);
    return [String(key), flags, get || set ? 'accessor' : describe(own, seen)];
  })];
}

const outcome = (read) => {
  try {
    return ['value', describe(read())];
  } catch (error) {
    return ['error', error?.constructor?.name, error?.message];
  }
};

/** Every reader a consumer can call on a frame, including per-row identity accessors. */
function readAll(wire, buffer) {
  const constructed = outcome(() => new wire.Frame(buffer));
  if (constructed[0] === 'error') return [constructed];
  const frame = new wire.Frame(buffer);
  const out = NATIVE.map((name) => [name, outcome(() => frame[name]())]);
  const rows = (name, accessors) => out.push([name, outcome(() => {
    const table = frame[name]();
    if (!table) return table;
    return Array.from({ length: table.count }, (_, i) => accessors.map((key) => outcome(() => table[key]?.(i))));
  })]);
  rows('orders', ['id', 'clientOrderId', 'parentId', 'symbol', 'tpTriggerType', 'slTriggerType']);
  rows('positions', ['id', 'symbol']);
  const count = frame.strings?.offsets.length ?? 0;
  for (const index of [-1, -0, 0.5, '0', NaN, 2 ** 32, 0n, 1n, Symbol('index'), null, undefined, {}, true, count - 1, count, current.NONE, ...Array.from({ length: Math.min(count, 64) }, (_, i) => i)])
    out.push([`string ${typeof index} ${String(index)}`, outcome(() => frame.string(index))]);
  return out;
}

const assertSame = (buffer, label) => {
  // Reading twice also proves a cached second decode equals the first.
  for (let pass = 0; pass < 2; pass++)
    assert.deepEqual(readAll(current, buffer), readAll(reference, buffer), `${label} (pass ${pass})`);
};

const nativeFrame = (kind, value, revision) => assembleFrame([{ kind, revision, bytes: nativeValue(value, revision) }], 1);

/** A STRINGS section from raw byte strings, so invalid UTF-8 can be encoded. */
const stringsFrame = (texts) => {
  const encoded = texts.map((text) => (typeof text === 'string' ? new TextEncoder().encode(text) : Uint8Array.from(text)));
  const start = 4 + (encoded.length + 1) * 4;
  const bytes = new Uint8Array(Math.ceil((start + encoded.reduce((n, s) => n + s.length, 0)) / 8) * 8);
  const view = new DataView(bytes.buffer);
  view.setUint32(0, encoded.length, true);
  let offset = 0;
  encoded.forEach((s, i) => {
    view.setUint32(4 + i * 4, offset, true);
    bytes.set(s, start + offset);
    offset += s.length;
  });
  view.setUint32(4 + encoded.length * 4, offset, true);
  return assembleFrame([{ kind: current.SECTION.STRINGS, bytes }], 1);
};

// Deterministic pseudo-random source so every run checks the same mutants.
const random = (seed) => () => ((seed = (Math.imul(seed, 1103515245) + 12345) >>> 0) / 2 ** 32);

const TEXTS = [
  '', 'a', 'A', '\u0141', 'A\u0141', '\u0141A', 'BTCUSDT', 'torture-9f2c-order-17', 'Aa', 'BB', 'AaAa', 'BBBB', 'AaBB', 'BBAa', 'a\0b', 'x'.repeat(127), 'x'.repeat(128),
  'x'.repeat(129), 'y'.repeat(4097), 'café', '账户🌊', '🦀', '\ud800', '\udc00\ud800', '__proto__', 'constructor', 'toString', 'hasOwnProperty',
];

test('the TEAL-388 account stream decodes identically in both native text revisions', () => {
  for (const revision of [0, 1]) {
    accountStream({ frames: 40, revision }).forEach((buffer, n) => assertSame(buffer, `revision ${revision} frame ${n}`));
  }
});

test('native values decode identically across text lengths, Unicode, keys and colliding hashes', () => {
  // 'Aa'/'BB' share the reader's text hash, as do UTF-16 'A'/'\u0141' (equal low bytes),
  // so cache verification must separate them.
  const value = {
    texts: TEXTS,
    keyed: Object.fromEntries(TEXTS.filter((t) => t !== '__proto__').map((t, i) => [t, i])),
    numbers: [0, -0, NaN, Infinity, -Infinity, 1e-300, Number.MAX_VALUE, 0.1 + 0.2],
    scalars: [true, false, null, undefined, [], {}, [[[]]], { a: { b: { c: {} } } }],
  };
  Object.defineProperty(value, '__proto__', { value: { polluted: true }, enumerable: true });
  for (const revision of [0, 1]) {
    for (const kind of [current.SECTION.ORDERS_RISK, current.SECTION.BALANCE_INFO, current.SECTION.ACTIVE_CHASERS])
      assertSame(nativeFrame(kind, value, revision), `revision ${revision} section ${kind}`);
    for (const text of TEXTS) assertSame(nativeFrame(current.SECTION.BALANCE_INFO, text, revision), `revision ${revision} ${JSON.stringify(text)}`);
    let nested = 'leaf';
    for (let depth = 0; depth < 131; depth++) {
      nested = depth % 2 ? [nested] : { d: nested };
      if (depth > 125) assertSame(nativeFrame(current.SECTION.BALANCE_INFO, nested, revision), `revision ${revision} depth ${depth}`);
    }
  }
});

test('managed-order ownership validates identically', () => {
  const owners = [
    { 'o-1': { isFromChaser: true, chaserId: 'c-1', chaserAttempts: 2, chaserMaxAttempts: 9 } },
    { 'o-1': { isFromTwap: true, twapId: 't-1' }, 'o-2': { isFromChaser: true, chaserId: 'c-2', chaserAttempts: 0, chaserMaxAttempts: 1 } },
    { 'o-1': { isFromTwap: true, twapId: 't-1', extra: 1 } },
    { 'o-1': { isFromChaser: true } },
    { 'o-1': [] },
    [],
    {},
  ];
  for (const revision of [0, 1]) owners.forEach((value, i) => assertSame(nativeFrame(current.SECTION.MANAGED_ORDERS, value, revision), `owners ${i}`));
});

test('STRINGS tables decode identically, including invalid UTF-8 and every index shape', () => {
  assertSame(stringsFrame(TEXTS), 'texts');
  assertSame(stringsFrame([[0xff], [0xc3], [0xe2, 0x82], [0xed, 0xa0, 0x80], [0x61, 0x80, 0x62], 'ok', [0xf4, 0x90, 0x80, 0x80]]), 'invalid UTF-8');
  assertSame(stringsFrame([]), 'empty');
});

test('object numbers decode identically at the nesting limit and when truncated', () => {
  // Numbers inside objects take an inline path; its depth and bounds edges must match.
  for (const revision of [0, 1]) {
    for (let depth = 124; depth < 131; depth++) {
      let nested = { n: 1.5, z: -0, x: NaN };
      for (let d = 0; d < depth; d++) nested = d % 3 ? { d: nested, n: d } : [nested, d];
      assertSame(nativeFrame(current.SECTION.BALANCE_INFO, nested, revision), `revision ${revision} number depth ${depth}`);
    }
    // {a: 1} with its declared value length cut inside, at and past the number.
    const value = nativeValue({ a: 1 }, revision);
    const length = new DataView(value.buffer).getUint32(0, true);
    for (let cut = length - 9; cut <= length; cut++) {
      const bytes = value.slice();
      new DataView(bytes.buffer).setUint32(0, cut, true);
      assertSame(assembleFrame([{ kind: current.SECTION.BALANCE_INFO, revision, bytes }], 1), `revision ${revision} cut ${cut}`);
    }
  }
});

test('invalid UTF-8 in revision one native text fails identically and is never cached', () => {
  for (const bad of [[0xff], [0x61, 0xc3], [0xed, 0xa0, 0x80], [0x41, 0x80]]) {
    const bytes = Uint8Array.from([5, bad.length, 0, 0, 0, ...bad]);
    const payload = new Uint8Array(Math.ceil((4 + bytes.length) / 8) * 8);
    new DataView(payload.buffer).setUint32(0, bytes.length, true);
    payload.set(bytes, 4);
    const buffer = assembleFrame([{ kind: current.SECTION.BALANCE_INFO, revision: 1, bytes: payload }], 1);
    assertSame(buffer, `bytes ${bad}`);
  }
});

test('mutated and truncated frames fail or decode identically', () => {
  const next = random(391);
  const seeds = [
    ...accountStream({ frames: 1, orders: 6, positions: 3, revision: 0 }),
    ...accountStream({ frames: 1, orders: 6, positions: 3, revision: 1 }),
    nativeFrame(current.SECTION.BALANCE_INFO, { texts: TEXTS.slice(0, 12), n: [1, -0, NaN] }, 0),
    nativeFrame(current.SECTION.BALANCE_INFO, { texts: TEXTS.slice(0, 12), n: [1, -0, NaN] }, 1),
  ];
  let mutants = 0;
  for (const seed of seeds) {
    const original = new Uint8Array(seed);
    for (let i = 0; i < 400; i++) {
      const bytes = original.slice();
      const edits = 1 + Math.floor(next() * 3);
      for (let e = 0; e < edits; e++) {
        const at = 16 + Math.floor(next() * (bytes.length - 16));
        bytes[at] = next() < 0.5 ? Math.floor(next() * 256) : [0, 1, 4, 5, 6, 7, 0x7f, 0x80, 0xff][Math.floor(next() * 9)];
      }
      assertSame(bytes.buffer, `mutant ${mutants++}`);
    }
    for (const cut of [17, 24, 31, Math.floor(original.length / 2), original.length - 1])
      assertSame(original.slice(0, cut).buffer, `truncated at ${cut}`);
  }
});

test('cached text never outlives a change to its bytes or a full cache', () => {
  const frame = (text) => new current.Frame(nativeFrame(current.SECTION.BALANCE_INFO, { [text]: text }, 1));
  assert.deepEqual(frame('order-1').balanceInfo(), { 'order-1': 'order-1' });
  const reused = nativeFrame(current.SECTION.BALANCE_INFO, 'order-1', 1);
  const view = new Uint8Array(reused);
  view[view.lastIndexOf('1'.charCodeAt(0))] = '2'.charCodeAt(0);
  assert.equal(new current.Frame(reused).balanceInfo(), 'order-2');
  // More distinct texts than each cache holds: both start over, stay bounded, and every
  // read stays exact. Revision 1 fills the ASCII cache, revision 0 the UTF-16 cache.
  for (let i = 0; i < current.TEXT_CACHE_LIMIT + 1000; i++) {
    for (const revision of [0, 1])
      assert.equal(new current.Frame(nativeFrame(current.SECTION.BALANCE_INFO, `id-${i}`, revision)).balanceInfo(), `id-${i}`);
    const sizes = current.textCacheSizes();
    assert.ok(sizes.ascii <= current.TEXT_CACHE_LIMIT && sizes.utf16 <= current.TEXT_CACHE_LIMIT, `cache bound at ${i}`);
  }
  assert.ok(current.textCacheSizes().ascii < current.TEXT_CACHE_LIMIT, 'the ASCII cache started over');
  assert.ok(current.textCacheSizes().utf16 < current.TEXT_CACHE_LIMIT, 'the UTF-16 cache started over');
  assert.equal(frame('Aa').balanceInfo().Aa, 'Aa');
  assert.equal(frame('BB').balanceInfo().BB, 'BB');
});
