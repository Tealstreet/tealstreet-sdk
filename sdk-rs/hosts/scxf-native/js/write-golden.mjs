// Regenerates tests/fixtures/corpus.bin from the current wire.mjs:
// `node sdk-rs/hosts/scxf-native/js/write-golden.mjs`.
import { writeFileSync } from 'node:fs';
import { Frame } from '../../wasm/js/wire.mjs';
import { goldenBytes } from './golden.mjs';

const file = new URL('../tests/fixtures/corpus.bin', import.meta.url);
const bytes = goldenBytes(Frame);
writeFileSync(file, bytes);
console.log(`wrote ${bytes.length} bytes to ${file.pathname}`);
