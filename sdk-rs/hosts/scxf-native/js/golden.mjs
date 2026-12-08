// The committed corpus: frames plus what the native decoder must write for each,
// derived from wire.mjs through the reference format. tests/corpus.rs reads it.
//
// Layout (little endian): u32 frame count; per frame u32 length and bytes; then
// per frame u8 1 when `new Frame()` accepts it, then u8 section count and per
// section u16 kind, u8 status (2 decoded, 3 refused: Status), u32 + JSON, u32 + patches.
import { corpusFrames, expectations, REFUSED } from './corpus.mjs';
import { toNativeText } from './reference.mjs';

const ascii = (text) => Uint8Array.from(text, (c) => {
  const code = c.charCodeAt(0);
  if (code > 0x7f) throw Error('reference text must be ASCII');
  return code;
});

export function goldenBytes(Frame) {
  const frames = corpusFrames();
  const parts = [];
  const u8 = (n) => parts.push(Uint8Array.of(n));
  const u16 = (n) => parts.push(Uint8Array.of(n & 255, n >>> 8));
  const u32 = (n) => parts.push(new Uint8Array(new Uint32Array([n]).buffer));
  const blob = (bytes) => {
    u32(bytes.length);
    parts.push(bytes);
  };
  u32(frames.length);
  for (const { bytes } of frames) blob(bytes);
  for (const sections of expectations(Frame, frames)) {
    u8(sections ? 1 : 0);
    if (!sections) continue;
    u8(sections.length);
    for (const [kind, value] of sections) {
      u16(kind);
      if (value === REFUSED) {
        u8(3);
        blob(new Uint8Array(0));
        blob(new Uint8Array(0));
        continue;
      }
      const { json, patches } = toNativeText(value);
      u8(2);
      blob(ascii(json));
      blob(ascii(patches));
    }
  }
  const out = new Uint8Array(parts.reduce((sum, part) => sum + part.length, 0));
  let at = 0;
  for (const part of parts) {
    out.set(part, at);
    at += part.length;
  }
  return out;
}
