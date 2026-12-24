// The native-store decoder's corpus (hosts/scxf-native) must stay what the current
// wire.mjs reader makes of it, and its text format must decode to the reader's values.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { Frame } from '../hosts/wasm/js/wire.mjs';
import { corpusFrames, expectations, REFUSED } from '../hosts/scxf-native/js/corpus.mjs';
import { goldenBytes } from '../hosts/scxf-native/js/golden.mjs';
import { fromNativeText, sameValue, toNativeText } from '../hosts/scxf-native/js/reference.mjs';
import { derivedStream } from '../hosts/scxf-native/js/stream.mjs';

test('the committed native-store corpus matches wire.mjs', () => {
  const committed = readFileSync(new URL('../hosts/scxf-native/tests/fixtures/corpus.bin', import.meta.url));
  assert.ok(
    Buffer.from(goldenBytes(Frame)).equals(committed),
    'run node sdk-rs/hosts/scxf-native/js/write-golden.mjs and commit the corpus',
  );
});

test('native text decodes to exactly the value wire.mjs reads', () => {
  const frames = [
    ...corpusFrames(),
    ...[0, 1].flatMap((revision) => derivedStream({ frames: 20, revision }).map((bytes) => ({ bytes }))),
  ];
  let checked = 0;
  for (const sections of expectations(Frame, frames)) {
    for (const [kind, value] of sections ?? []) {
      if (value === REFUSED) continue;
      const { json, patches } = toNativeText(value);
      assert.equal(sameValue(fromNativeText(json, patches), value), undefined, `kind ${kind}`);
      checked++;
    }
  }
  assert.ok(checked > 150, `checked ${checked} sections`);
});

test('the corpus covers the refusals and the specials', () => {
  const frames = corpusFrames();
  const results = expectations(Frame, frames).flatMap((sections) => sections ?? []);
  assert.ok(results.filter(([, value]) => value === REFUSED).length >= 20);
  assert.ok(expectations(Frame, frames).filter((sections) => sections === null).length >= 2);
  const patched = results.filter(([, value]) => value !== REFUSED && toNativeText(value).patches !== '');
  assert.ok(patched.length >= 8);
});
