// Writes the torture-load derived stream for examples/decode_bench.rs:
// `node sdk-rs/hosts/scxf-native/js/bench-frames.mjs <out.bin> [revision]`.
import { writeFileSync } from 'node:fs';
import { derivedStream } from './stream.mjs';

const [out, revision = '1'] = process.argv.slice(2);
if (!out) throw Error('usage: bench-frames.mjs <out.bin> [revision]');
const frames = derivedStream({ frames: 300, revision: Number(revision) });
const parts = frames.flatMap((bytes) => [new Uint8Array(new Uint32Array([bytes.length]).buffer), bytes]);
writeFileSync(out, Buffer.concat(parts));
console.log(`wrote ${frames.length} frames to ${out}`);
