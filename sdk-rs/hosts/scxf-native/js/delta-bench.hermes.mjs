// Hermes entry for delta-measure.mjs. The Hermes CLI has no file system, so the
// bundle starts with `globalThis.scxfCorpus = { speed, rounds, base64 }`, one
// scxf_delta_corpus file (see README, Benchmark).
import { measure, parseCorpus, report } from './delta-measure.mjs';

const ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';

function decodeBase64(text) {
  const lookup = new Uint8Array(128);
  for (let i = 0; i < ALPHABET.length; i++) lookup[ALPHABET.charCodeAt(i)] = i;
  const padding = text.endsWith('==') ? 2 : text.endsWith('=') ? 1 : 0;
  const out = new Uint8Array((text.length / 4) * 3 - padding);
  for (let i = 0, j = 0; i < text.length; i += 4) {
    const n =
      (lookup[text.charCodeAt(i)] << 18) |
      (lookup[text.charCodeAt(i + 1)] << 12) |
      (lookup[text.charCodeAt(i + 2)] << 6) |
      lookup[text.charCodeAt(i + 3)];
    if (j < out.length) out[j++] = n >> 16;
    if (j < out.length) out[j++] = (n >> 8) & 255;
    if (j < out.length) out[j++] = n & 255;
  }
  return out;
}

const { speed, base64, rounds } = globalThis.scxfCorpus;
report(measure(speed, parseCorpus(decodeBase64(base64)), rounds), globalThis.print);
