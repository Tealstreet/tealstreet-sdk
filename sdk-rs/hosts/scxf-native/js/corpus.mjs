// The equivalence corpus: realistic derived-section frames in both text
// revisions, every value-grammar edge, and malformed sections the JS reader
// refuses. `expectations` decodes it with wire.mjs, the oracle.
import { frameOf, nativeValue, rawPayload } from './encode.mjs';
import { derivedSections } from './stream.mjs';

export const KINDS = [26, 27, 28, 29, 30, 31, 32, 33];

const u32 = (n) => [n & 255, (n >>> 8) & 255, (n >>> 16) & 255, n >>> 24];
const f64 = (n) => [...new Uint8Array(new Float64Array([n]).buffer)];
const utf16 = (s) => [...u32(s.length), ...[...s].flatMap((c) => [...Array(c.length).keys()].flatMap((i) => [c.charCodeAt(i) & 255, c.charCodeAt(i) >>> 8]))];
const utf8Bytes = (bytes) => [...u32(bytes.length), ...bytes];

const nested = (depth) => {
  let value = 1;
  for (let i = 0; i < depth; i++) value = i % 2 ? [value] : { v: value };
  return value;
};
const manyKeys = (n) => Object.fromEntries(Array.from({ length: n }, (_, i) => [`key${i}`, i]));

const edgeValues = [
  undefined,
  null,
  true,
  false,
  0,
  -0,
  NaN,
  Infinity,
  -Infinity,
  [undefined, NaN, -0, Infinity, -Infinity, null],
  { a: undefined, b: NaN, c: { d: [1, undefined, { e: -Infinity }] } },
  [5e-324, -5e-324, 1.7976931348623157e308, 1e21, 1e-7, 123456789012345680000, 0.1, 1 / 3, -2.5e-8, 2 ** 53, 2 ** 53 + 2],
  '',
  'plain ascii',
  'quote " backslash \\ slash / tab \t newline \n nul \0 del \x7f',
  'café 中文 \u{1f680}   ',
  '﻿leading byte order mark',
  'middle ﻿ mark',
  { __proto__: null, ['__proto__']: 1, constructor: 2, toString: 3, hasOwnProperty: 4 },
  { b: 1, 10: 2, a: 3, 2: 4, '-1': 5, '01': 6 },
  { '': 'empty key', 'kéy': '\u{1f600}', 'quote"key': 'x' },
  [],
  {},
  [[], {}, [[]], { x: {} }],
  manyKeys(40),
  nested(128),
  'x'.repeat(5000),
];

// Lone surrogates survive only the UTF-16 revision (TextEncoder replaces them).
const utf16Only = ['lone \ud800 high', 'lone \udc00 low', '\udfff\ud800 reversed', { '\ud83d': 'half key' }];

function realistic(revision, n, load) {
  return frameOf(
    derivedSections(n, load).map(([kind, value]) => ({ kind, revision, bytes: nativeValue(value, revision) })),
    n,
  );
}

function edgeFrames(revision) {
  const values = revision === 0 ? [...edgeValues, ...utf16Only] : edgeValues;
  return values.map((value, i) => ({
    name: `edge r${revision} #${i}`,
    bytes: frameOf([{ kind: KINDS[i % KINDS.length], revision, bytes: nativeValue(value, revision) }]),
  }));
}

/** Section payloads the JS reader refuses (or must accept despite looking odd). */
function malformed() {
  const section = (body, revision = 1, declared) => ({ kind: 29, revision, bytes: rawPayload(body, declared) });
  const cases = {
    'unknown tag': section([9]),
    'truncated number': section([4, 0, 0, 0]),
    'truncated text': section([5, ...u32(10), 97]),
    'trailing value bytes': section([1, 1]),
    'declared size past section': section([1], 1, 64),
    'array longer than bytes': section([6, ...u32(1000), 1]),
    'object longer than bytes': section([7, ...u32(3), ...utf8Bytes([97]), 1]),
    'duplicate key': section([7, ...u32(2), ...utf8Bytes([97]), 1, ...utf8Bytes([97]), 2]),
    'duplicate key past the linear scan': section([
      7, ...u32(41),
      ...Array.from({ length: 40 }, (_, i) => [...utf8Bytes([...new TextEncoder().encode(`k${i}`)]), 1]).flat(),
      ...utf8Bytes([...new TextEncoder().encode('k7')]), 2,
    ]),
    'invalid utf-8': section([5, ...utf8Bytes([0xc3, 0x28])]),
    'overlong utf-8': section([5, ...utf8Bytes([0xc0, 0xaf])]),
    'utf-8 surrogate': section([5, ...utf8Bytes([0xed, 0xa0, 0x80])]),
    'utf-8 past U+10FFFF': section([5, ...utf8Bytes([0xf4, 0x90, 0x80, 0x80])]),
    'truncated utf-8': section([5, ...utf8Bytes([0xe2, 0x82])]),
    'nesting past the limit': { kind: 29, revision: 1, bytes: nativeValue(nested(129)) },
    'utf-16 text in revision one reads as other bytes': section([5, ...utf16('ab')], 1),
    'utf-16 odd length': section([5, ...u32(2), 97, 0, 98], 0),
    'number at depth limit': { kind: 29, revision: 1, bytes: nativeValue(nested(128)) },
    'empty object then trailing': section([7, ...u32(0), 0]),
  };
  const frames = Object.entries(cases).map(([name, part]) => ({ name: `malformed: ${name}`, bytes: frameOf([part]) }));
  const padded = rawPayload([1]);
  padded[7] = 1;
  frames.push({ name: 'malformed: nonzero padding', bytes: frameOf([{ kind: 30, revision: 1, bytes: padded }]) });
  frames.push({ name: 'malformed: section under four bytes', bytes: frameOf([{ kind: 30, revision: 1, bytes: new Uint8Array(0) }]) });
  frames.push({
    name: 'malformed: duplicate section beside a good one',
    bytes: frameOf([
      { kind: 31, revision: 1, bytes: nativeValue(1) },
      { kind: 31, revision: 1, bytes: nativeValue(1) },
      { kind: 26, revision: 1, bytes: nativeValue({ ok: true }) },
    ]),
  });
  // An unaligned STRINGS section moves later payloads off 8-byte alignment.
  const strings = new Uint8Array([1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 97]);
  frames.push({
    name: 'misaligned payload after odd STRINGS',
    bytes: frameOf([{ kind: 1, revision: 0, bytes: strings }, { kind: 26, revision: 1, bytes: nativeValue({ ok: 1 }) }]),
  });
  const bad = frameOf([{ kind: 26, revision: 1, bytes: nativeValue(1) }]);
  frames.push({ name: 'frame: trailing byte', bytes: Uint8Array.of(...bad, 0) });
  frames.push({ name: 'frame: revision three', bytes: frameOf([{ kind: 27, revision: 3, bytes: nativeValue(1) }]) });
  return frames;
}

/** Revision-2 sections a fresh decoder can read alone: whole ones decode, patches refuse. */
function deltaFrames() {
  const header = (base, version, value) => {
    const body = nativeValue(value);
    const length = new DataView(body.buffer).getUint32(0, true);
    return rawPayload([...u32(base), ...u32(version), ...body.subarray(4, 4 + length)]);
  };
  const raw = (base, version, body) => rawPayload([...u32(base), ...u32(version), ...body]);
  const load = { orders: 6, positions: 3, algos: 2 };
  return [
    { name: 'whole revision two', bytes: frameOf(derivedSections(0, load).map(([kind, value]) => ({ kind, revision: 2, bytes: header(0, 1, value) }))) },
    { name: 'revision two patch without its base', bytes: frameOf([{ kind: 29, revision: 2, bytes: raw(1, 2, [8, 0, 0, 0, 0]) }]) },
    { name: 'revision two version zero', bytes: frameOf([{ kind: 29, revision: 2, bytes: header(0, 0, 1) }]) },
    { name: 'revision two under twelve bytes', bytes: frameOf([{ kind: 29, revision: 2, bytes: rawPayload([0, 0, 0, 0]) }]) },
    { name: 'revision two patch tag in a whole value', bytes: frameOf([{ kind: 29, revision: 2, bytes: raw(0, 1, [8, 0, 0, 0, 0]) }]) },
  ];
}

export function corpusFrames() {
  const load = { orders: 12, positions: 4, algos: 3 };
  return [
    ...[0, 1].flatMap((revision) =>
      [0, 1, 2].map((n) => ({ name: `realistic r${revision} #${n}`, bytes: realistic(revision, n, load) })),
    ),
    ...edgeFrames(0),
    ...edgeFrames(1),
    ...malformed(),
    ...deltaFrames(),
  ];
}

/**
 * What wire.mjs makes of each frame: `null` when `new Frame()` refuses it,
 * else `[kind, value | REFUSED, revision]` for each native-store section present.
 */
export const REFUSED = Symbol('refused');
export function expectations(Frame, frames) {
  return frames.map(({ bytes }) => {
    let frame;
    try {
      frame = new Frame(bytes.slice().buffer);
    } catch {
      return null;
    }
    return KINDS.filter((kind) => frame.sections.some((section) => section.kind === kind)).map((kind) => {
      const { revision } = frame.sections.find((section) => section.kind === kind);
      try {
        return [kind, frame.nativeStoreSection(kind), revision];
      } catch {
        return [kind, REFUSED, revision];
      }
    });
  });
}
