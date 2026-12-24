// TEAL-406 before/after: bytes and JS decode time per frame for the native UI
// sections, whole tables (today) against revision-2 patches. Engine-neutral, so
// delta-bench.mjs (Node) and delta-bench.hermes.mjs (Hermes CLI) share it.
import { Frame, NativeSectionState } from '../../wasm/js/wire.mjs';

const KINDS = [26, 27, 28, 29, 30, 31, 32, 33];
const now = globalThis.performance?.now ? () => globalThis.performance.now() : () => Date.now();
const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];
/** The base64 text the hosted envelope carries for a frame. */
const base64Length = (bytes) => Math.ceil(bytes / 3) * 4;

/** The scxf_delta_corpus layout: u32 count, then per frame u32 + full, u32 + delta. */
export function parseCorpus(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let at = 4;
  const blob = () => {
    const n = view.getUint32(at, true);
    const out = bytes.slice(at + 4, at + 4 + n).buffer;
    at += 4 + n;
    return out;
  };
  const frames = [];
  for (let n = view.getUint32(0, true); n > 0; n--) frames.push({ full: blob(), delta: blob() });
  return frames;
}

function decodeWhole(frames) {
  let sink = 0;
  for (const { full } of frames) {
    const frame = new Frame(full);
    for (const kind of KINDS) if (frame.nativeStoreSection(kind) !== undefined) sink++;
  }
  return sink;
}

function decodePatched(frames) {
  const state = new NativeSectionState();
  let sink = 0;
  for (const { delta } of frames) {
    const frame = new Frame(delta);
    for (const kind of KINDS) if (frame.nativeStoreSection(kind, state) !== undefined) sink++;
  }
  return sink;
}

/**
 * `JSON.parse` of the whole-table JSON hosts/scxf-native writes for each section
 * (whole or patched alike), the JS-thread share of the native decoder path.
 * The corpus has no NaN or undefined, so `JSON.stringify` gives that text.
 */
function parseNativeJson(texts) {
  let sink = 0;
  for (const text of texts) sink += JSON.parse(text) === undefined ? 0 : 1;
  return sink;
}

/** `{ speed, bytes, base64, ms, nativeJsonMs }` per frame, whole then patched; medians of `rounds`. */
export function measure(speed, frames, rounds = 9) {
  let whole = 0;
  let patched = 0;
  const texts = [];
  for (const { full, delta } of frames) {
    whole += full.byteLength;
    patched += delta.byteLength;
    const frame = new Frame(full);
    for (const kind of KINDS) {
      const value = frame.nativeStoreSection(kind);
      if (value !== undefined) texts.push(JSON.stringify(value));
    }
  }
  const timings = { whole: [], patched: [], json: [] };
  const run = { whole: () => decodeWhole(frames), patched: () => decodePatched(frames), json: () => parseNativeJson(texts) };
  for (let round = -2; round < rounds; round++) {
    const order = round % 2 ? ['whole', 'patched', 'json'] : ['json', 'patched', 'whole'];
    for (const name of order) {
      const start = now();
      if (run[name]() === 0) throw Error('nothing decoded');
      if (round >= 0) timings[name].push((now() - start) / frames.length);
    }
  }
  const n = frames.length;
  return {
    speed,
    frames: n,
    bytes: [whole / n, patched / n],
    base64: [base64Length(whole / n), base64Length(patched / n)],
    ms: [median(timings.whole), median(timings.patched)],
    nativeJsonMs: median(timings.json),
  };
}

export function report(result, log) {
  const pct = (before, after) => `${((1 - after / before) * 100).toFixed(1)}% less`;
  const { speed, frames, bytes, base64, ms, nativeJsonMs } = result;
  log(
    `${speed}x (${frames} frames): bytes/frame ${bytes[0].toFixed(0)} -> ${bytes[1].toFixed(0)} (${pct(...bytes)}), ` +
      `base64 ${base64[0]} -> ${base64[1]}, JS decode ms/frame ${ms[0].toFixed(3)} -> ${ms[1].toFixed(3)} (${pct(...ms)}), ` +
      `JSON.parse of native whole-table text ${nativeJsonMs.toFixed(3)} ms/frame`,
  );
}
