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
- **Revisions 1 and 2.** `store_frame_wire` writes UTF-8 text (revision 1) and,
  for a connection that negotiated `scxfSectionDeltas` (TEAL-406), keyed patches
  of it (revision 2, `store_frame_wire::delta`). The legacy UTF-16 revision 0
  comes back as `Status::Error`, for wire.mjs to read.
- **A session holds each section for patches.** It keeps each kind as a tree
  whose nodes keep their JSON text, applies each patch to it in place and writes
  the whole section's JSON, the same text revision 1 gives: only what the patch
  changed is formatted again, and unchanged rows' text is copied. Feed one session every frame of one
  stream, in order; `Session::reset` on every snapshot. A patch against a version
  it does not hold is `Status::Error` and that kind waits for a whole section:
  the host asks for a snapshot. Decoding the same frame twice gives the same text.
- **C ABI** in `include/scxf_native.h`. A `Session` is not thread-safe.
- **Not a frame validator.** Hosts decode only frames `new Frame()` accepted; it
  stays the authority on STRINGS and on other sections' revisions.

## Equivalence

`engine/tests/store_frame_delta.rs` checks that revision-2 patches rebuild every
revision-1 table byte for byte, over the burst corpus at 1x, 5x and 10x
(`engine/examples/scxf_delta_corpus`: re-sorts, removals, added rows, fields that
come and go, a section turning null), and that a missed frame refuses every later
patch until a whole section. `tests/fixtures/delta-corpus.bin` is a small copy for
the JS side (`hosts/wasm/js/wire.delta.test.mjs`, FrameStore's
`frameStore.nativeDeltas.test.ts`); the Rust test fails when it is stale.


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

### Whole sections against patches (TEAL-406)

```bash
for s in 1 5 10; do cargo run --release --manifest-path sdk-rs/Cargo.toml -p safe-cex-engine --example scxf_delta_corpus -- /tmp/scxf-${s}x.bin $s 300; done
node sdk-rs/hosts/scxf-native/js/delta-bench.mjs /tmp/scxf-1x.bin /tmp/scxf-5x.bin /tmp/scxf-10x.bin --split /tmp
cargo run --release --manifest-path sdk-rs/Cargo.toml -p safe-cex-scxf-native --example decode_bench -- /tmp/scxf-1x-delta.bin
```

`--split` writes each corpus's whole (`-full`) and patched (`-delta`) streams for
`decode_bench`. For Hermes, bundle `js/delta-bench.hermes.mjs` (esbuild, then
Babel with `@react-native/babel-preset` and `enableBabelRuntime: false`, as the
app builds it), prepend `globalThis.scxfCorpus = { speed, rounds, base64 }` with
one corpus file, and run `hermes -O`. Measured 2026-12-09 on an M-series Mac,
torture load (200 orders, 25 positions, 20 chasers and TWAPs, every price moving
each 60 ms frame), whole → patched, per frame. The frames hold only the native
sections 26–33, so these are those sections' bytes and decode time, not a whole
hosted frame's: ORDERS, POSITIONS, tickers and books are unchanged and not counted.

| Speed | Bytes | Base64 on the wire | V8 decode (wire.mjs) | Hermes decode (wire.mjs) | Native decode (this crate) |
| ----- | ----- | ------------------ | -------------------- | ------------------------ | -------------------------- |
| 1x    | 49,696 → 9,963 (−80%)  | 66,264 → 13,288 | 0.336 → 0.137 ms (−59%) | 2.43 → 1.14 ms (−53%) | 0.143 → 0.102 ms (−29%) |
| 5x    | 49,920 → 10,669 (−79%) | 66,564 → 14,228 | 0.342 → 0.146 ms (−57%) | 2.44 → 1.19 ms (−51%) | 0.145 → 0.112 ms (−23%) |
| 10x   | 50,195 → 11,343 (−77%) | 66,928 → 15,124 | 0.345 → 0.151 ms (−56%) | 2.38 → 1.17 ms (−51%) | 0.148 → 0.120 ms (−19%) |

All rows use 300 frames. The native column was measured 2026-12-09 on another
M-series Mac, `decode_bench` median of 9. When the decoder rebuilt each patched
section's bytes and decoded them whole, patches cost it 0.40, 0.39 and 0.37 ms
there, against 0.17, 0.18 and 0.16 ms for whole sections. Its JSON is unchanged,
and so is the host's `JSON.parse` (0.39 ms per frame on Hermes). About a third
of the corpus's fields change every frame, and formatting their numbers is most
of what is left.
