# safe-cex-scxf-native

Decodes an SCXF frame's native UI sections (26 to 33: socket health, active
chasers and TWAPs, orders risk, displayed positions and margin, balance info,
managed orders) into JSON text, for app hosts whose JSON parser is native.
`engine/src/store_frame_wire.rs` encodes these sections, and
`engine/tests/store_frame_json.rs` round-trips it through this crate. The engine's
frame-fed ingest (`engine/src/ingest.rs`) skips them, so nothing else in Rust reads
them. It has no dependencies: tealstreet-mobile's `yarn sync` carries
this crate's sources from the pinned tealstreet-next commit, beside `wire.mjs`,
without the engine.

The mobile app (tealstreet-mobile `modules/scxf-native`) links the static library
and calls it over JSI. On Hermes, `JSON.parse` of this text replaces the
interpreted tagged-value reader in `hosts/wasm/js/wire.mjs`
(`Frame.nativeStoreSection`), which is most of the JS thread's ingest cost at
16.67 account frames a second (TEAL-388).

## Contract

- **Same values as wire.mjs.** The grammar, limits and refusals follow
  `nativeStoreSection`. A section this crate refuses comes back as
  `Status::Error`, and the host reads it with wire.mjs so the thrown error stays
  the reader's own.
- **JSON plus patches.** `undefined`, `NaN` and the infinities are written as
  `null` and listed in a patch array `[[code, ...path], ...]`. `-0` is kept as
  `-0`; other numbers use Rust's shortest round-trip `{:e}`, which `JSON.parse`
  reads back to the same double. Text is the section's validated UTF-8, with one
  leading byte order mark dropped per string, as `TextDecoder` does.
- **Revision 1 only.** `store_frame_wire` writes UTF-8 text (revision 1). The
  legacy UTF-16 revision 0 comes back as `Status::Error`, for wire.mjs to read.
- **No cache.** Each decode returns fresh text. The hosted server already omits
  an unchanged derived section (`hosts/store-frames`).
- **C ABI** in `include/scxf_native.h`. A `Session` is not thread-safe.
- **Not a frame validator.** Hosts decode only frames `new Frame()` accepted; it
  stays the authority on STRINGS and on other sections' revisions.

## Equivalence

`tests/fixtures/corpus.bin` holds realistic frames in both text revisions, every
grammar edge and the malformed sections the reader refuses, with the output
`js/golden.mjs` derives from wire.mjs. `tests/corpus.rs` checks the Rust output
byte for byte. `harness/scxf-native-corpus.test.mjs` fails when wire.mjs and the
corpus drift, and checks that the text decodes to exactly the reader's values.
After a wire.mjs change, run `node sdk-rs/hosts/scxf-native/js/write-golden.mjs`.

## Benchmark

```bash
node sdk-rs/hosts/scxf-native/js/bench-frames.mjs /tmp/scxf-frames.bin 1
cargo run --release --manifest-path sdk-rs/Cargo.toml -p safe-cex-scxf-native --example decode_bench -- /tmp/scxf-frames.bin
```
