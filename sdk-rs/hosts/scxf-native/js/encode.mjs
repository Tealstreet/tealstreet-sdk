// A test producer for native-store sections in either text revision, mirroring
// engine/src/store_frame_wire.rs (revision 1, UTF-8) and the older UTF-16 form.

const utf8 = new TextEncoder();

/** One section payload: u32 size, the tagged value, zero padding to 8 bytes. */
export function nativeValue(value, revision = 1) {
  const bytes = [];
  const scratch = new DataView(new ArrayBuffer(8));
  const u32 = (n) => {
    for (let i = 0; i < 4; i++) bytes.push((n >>> (i * 8)) & 255);
  };
  const text = (s) => {
    if (revision === 1) {
      const encoded = utf8.encode(s);
      u32(encoded.length);
      for (const byte of encoded) bytes.push(byte);
      return;
    }
    u32(s.length);
    for (let i = 0; i < s.length; i++) {
      const unit = s.charCodeAt(i);
      bytes.push(unit & 255, unit >>> 8);
    }
  };
  const write = (v) => {
    if (v === undefined) bytes.push(0);
    else if (v === null) bytes.push(1);
    else if (typeof v === 'boolean') bytes.push(v ? 3 : 2);
    else if (typeof v === 'number') {
      bytes.push(4);
      scratch.setFloat64(0, v, true);
      for (let i = 0; i < 8; i++) bytes.push(scratch.getUint8(i));
    } else if (typeof v === 'string') {
      bytes.push(5);
      text(v);
    } else if (Array.isArray(v)) {
      bytes.push(6);
      u32(v.length);
      for (let i = 0; i < v.length; i++) write(v[i]);
    } else {
      const keys = Object.keys(v);
      bytes.push(7);
      u32(keys.length);
      for (const key of keys) {
        text(key);
        write(v[key]);
      }
    }
  };
  write(value);
  return rawPayload(bytes);
}

/** Wraps already-tagged bytes (possibly malformed) as a section payload. */
export function rawPayload(body, declared = body.length) {
  const out = new Uint8Array(Math.ceil((4 + body.length) / 8) * 8);
  new DataView(out.buffer).setUint32(0, declared, true);
  out.set(body, 4);
  return out;
}

/** An SCXF format-1 frame of `{ kind, revision, bytes }` sections. */
export function frameOf(sections, time = 0) {
  const length = 16 + sections.reduce((sum, section) => sum + 8 + section.bytes.length, 0);
  const out = new Uint8Array(length);
  const view = new DataView(out.buffer);
  view.setUint32(0, 0x46584353, true);
  view.setUint16(4, 1, true);
  view.setUint16(6, sections.length, true);
  view.setFloat64(8, time, true);
  let at = 16;
  for (const { kind, revision = 1, bytes } of sections) {
    view.setUint16(at, kind, true);
    view.setUint16(at + 2, revision, true);
    view.setUint32(at + 4, bytes.length, true);
    out.set(bytes, at + 8);
    at += 8 + bytes.length;
  }
  return out;
}
