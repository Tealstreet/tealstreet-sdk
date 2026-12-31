// TEAL-406 before/after on Node (V8). See delta-measure.mjs and the README:
//   cargo run --release --manifest-path sdk-rs/Cargo.toml -p safe-cex-engine --example scxf_delta_corpus -- /tmp/scxf-1x.bin 1
//   node sdk-rs/hosts/scxf-native/js/delta-bench.mjs /tmp/scxf-1x.bin /tmp/scxf-5x.bin /tmp/scxf-10x.bin
// `--split <dir>` also writes each corpus's two streams for examples/decode_bench.rs.
import { readFileSync, writeFileSync } from 'node:fs';
import { basename } from 'node:path';
import { measure, parseCorpus, report } from './delta-measure.mjs';

const args = process.argv.slice(2);
const split = args.indexOf('--split');
const dir = split >= 0 ? args.splice(split, 2)[1] : undefined;
for (const path of args) {
  const frames = parseCorpus(new Uint8Array(readFileSync(path)));
  const speed = basename(path).match(/(\d+)x/)?.[1] ?? basename(path, '.bin');
  report(measure(speed, frames), console.log);
  if (dir) {
    for (const stream of ['full', 'delta']) {
      const parts = frames.flatMap((frame) => [
        new Uint8Array(new Uint32Array([frame[stream].byteLength]).buffer),
        new Uint8Array(frame[stream]),
      ]);
      writeFileSync(`${dir}/scxf-${speed}x-${stream}.bin`, Buffer.concat(parts));
    }
  }
}
