# Rust harness: replay evidence and WASM budgets

AGT-97 shared chaser/TWAP amendments change LOCAL and hosted algo inputs.
Fresh optimized family/combined artifacts and executed native/SDK consumers
must cover future-only edits, immutable quantities and retained issued outcomes.
No profile, byte ceiling or replay policy is relaxed by this change.

Incremental algo-store reads (TEAL-1021) change the shared Store, algo projection and WASM
algo host, so every family needs fresh artifacts. Existing profiles and caps are unchanged.

BloFin whole-position trigger projection recognizes native `size: -1` without
negative display quantities. Its hedge closing-side controls preserve wire behavior;
native changes require fresh BloFin/combined artifacts with existing caps and flags.

Bybit create-batch peer acknowledgement matching changes native venue inputs;
it needs fresh optimized family/combined artifacts and executed native consumers.
The bounded server audit projection grants no resend or reconciliation authority.
Its peer scope decoder and identity checks share existing codec/sort machinery;
size-only changes still require fresh canonical artifacts, with profiles and caps unchanged.

Aster's independent request oracle validates every authenticated V3 method with
network-specific EIP-712 exact-query signing and a fresh, unreused agent nonce.
Timestamp/recvWindow and ABI/EIP-191 requests are rejected; V1 HMAC stays independent.

Sam removed the CPU gate matrix, shared certification, Bitget paired ratio gate,
planner and nightly monitor on 2026-11-17, for both master and pull requests.
The root `CLAUDE.md` records that decision; historical CPU thresholds and
certification instructions are not current CI requirements.

- Replay measurement and correctness jobs remain. Public replays retain CPU and
  memory evidence; private tapes remain correctness-only. Retained CPU metrics
  are observations, not the removed CPU gate statuses.
- Required coverage, actually executed combined consumers, strict replay
  validation and declared-known-failure checks remain required. A fast but
  incomplete replay cannot replace the audited correctness workload.
- The retained offline performance helpers still implement their historical
  comparisons, including the 10% retained-memory rule. Removing CPU gate jobs
  does not waive correctness, memory validation or WASM artifact budgets.
- Fingerprint movers still need fresh optimized web/Node CI size evidence;
  the module must fit its current cap (see Generated WASM caps).

## Hyperliquid grid proof

`grid-proof-hyperliquid.mjs` measures how the venue treats a grid level and its attached
stop (`normalTpsl`). It is a manual probe: without `--live` it only reads public data, and
CI runs it only against the scripted `grid-proof-venue.mjs`, which is not venue evidence.

- A case the market did not produce stays `unproven`. Never turn a timeout into a pass.
- Verdicts come from fresh `/info` reads by client ID. The SDK lookup is reported beside
  them, so an SDK gap is not mistaken for a venue answer.
- "No client connected" disposes the engine and its sockets; only address reads continue.
- Partial fills in `partial-cancel` and `stop-fires` are forced by taking a thin best ask,
  so those entries are not post-only. The post-only partial in `fills` rests alone at the
  best bid of a quiet market, and is not forced.
- After a lost reply the engine refuses new orders until it reads the account afresh. The
  probe reconnects after each dropped case; it never works around the hold.
- Measured live 2026-12-22: the venue reports a waiting attached stop as `open`, so `open`
  does not prove it is live. Only `attached-fires` does. A level the venue ends may hide its
  partial fill in `sz`, so `stop-fires` counts fills.
- Notional caps are constants. Cleanup asks for every order by its own ID, because the
  open-order lists can omit a waiting stop.

## Older apps read the server's account record (TEAL-1307)

`Rust / native released-reader` loads every exchange's account record from this checkout with
the reader of the phone app people have today, with the oldest one a fresh install starts on, and with
the oldest one that still connects. It fails naming the exchange, field and value.

- **Pin owner: after each phone update is live, the mobile release lane sets `app` and `sdkCommit` in `sdk-rs/harness/released-app.json` to that update's version and the SDK commit it contains.** `oldest` moves to a new store build's own version and commit only once the previous store build is out of use: a phone that has it can still open with its own reader.
- The same step looks up `oldestInUse`: the oldest app version that connected in the last 7 days.
  Move it only when that version has gone. A value only it refuses is sent the older way, like one `oldest` refuses.
- Version 53.1 only logs a capability it cannot read and still loads the account, so the check prints
  "Not fatal there" for one and goes on; a row it reads wrongly still fails.
- A phone learns a new value only from a reader already on master. So: a PR where the readers
  accept the value and nothing sends it, then a phone update, then the pin, then the PR that sends it.
- A value only `oldest` refuses waits for a new store build, or the server keeps sending the older
  value: `app_capabilities` in `hosts/native/src/app_record.rs` does that for Bybit's history reader (8, sent as 3).
  When `oldest` reads 8, the test that it refuses 8 fails: then remove that arm and send 8.
  An engine in the browser keeps the newer value.
- A value the released reader does not know passes when the account still loads with every
  other row right, so a tolerant field needs no pin move.
- Not covered: values that only live exchange data produces, and the server's JSON messages.
- Run it from `sdk-rs/` with the two commands of that row in `.github/workflows/rust.yml`.

`released-server.mjs` checks ONE running server the same way, from the repository root:
`node --import tsx sdk-rs/harness/released-server.mjs <server url> <account file>`. It joins with a
test account as the released app does and prints a line each for balance, positions, orders and
candles, or stops at the first one missing within 60 s and exits 1.

- Use only one of the team's own test accounts from `yarn keys list` in tealstreet-next, never a
  customer's, and one nobody has open in the app.
- The account file holds `exchange`, `apiKey`, `secret`, optional `passphrase`, and `proxyToken`.
  Keep it 0600 and delete it afterwards.
- `proxyToken` is the test user's own token: run `yarn keys login` in tealstreet-next, sign in as the
  test user, and copy `accessToken` from `~/.tealstreet-audit/auth.json`. It lasts 7 days.
- A server that enforces router ownership also needs the router's lease for that token's user on
  that server; without it the socket closes with 4100, as it does while draining.
- It sends no order, cancel or setting. At the end it removes the account from the server, unless a
  chase or TWAP runs or may run there, which that would stop. An account not confirmed as removed
  is named with how to remove it, and the command exits 1.

## Binance replay isolation (Lever 9)

The former eleven-case Binance suite is partitioned across `binance`,
`binancespot`, `binanceinverse`, `binancepm` and `binanceoptions` in both correctness
and measurement matrices. The union, exact tapes/books and 16 public pairs are
unchanged; each physical measurement row seals and verifies its complete subset.
Every product still builds and compares the `binance` family against that same
family at the authenticated baseline, including baselines predating this split.

The measurement lane's native wire/fixture assertions run in
`Rust / replay native consumers`; its combined build, budget and WASM consumer
assertions run in `Rust / replay combined consumers`, parallel to the five rows. Nothing is
skipped or run concurrently inside a measured process. Truncated corpora, missing
cases and mismatched family seals still fail; budgets and policy are unchanged.
Full harness preflights serialize unit-test files on each runner to avoid
CPU-contention timeouts in scripted child fixtures. The full test glob, per-child
10-second timeout and replay assertions stay unchanged.

## Generated WASM caps (AGT-23, 2026-11-19)

Phemex family and combined builds run Binaryen's instruction outlining pass
after the two standard size passes. Both shipped bindings retain their existing
caps and go through the same replay validation.

Sam approved generated caps in place of hand-edited rule-17 commits: on #3640
those cap raises cost four extra CI/review rounds and `wasm-budget.mjs` was the
recurring merge conflict.

- **The numbers live in `wasm-caps.json`**, one cap per venue FAMILY plus
  `combined`; aliases resolve through `venues.mjs`. `readWasmCaps` in
  `artifact-census.mjs` refuses raw duplicates, unknown/missing families (against
  `artifact-census.json` `budgetVenues`), non-KiB values and any reserve other
  than 128 KiB. `wasm-budget.mjs` holds only the mechanism.
- **PRs fail only on the byte ceiling** (`wasmBudgetError`: measured > current
  cap). Under 32 KiB left is a `::warning::` and step-summary line
  (`wasmReserveWarning`), never a failure, and the bot restores it.
- **Over-cap uploads are PR-only (rule-17 owner, 2026-11-19).** On a PR a
  successfully sealed family stays downloadable after a failed byte ceiling or
  isolation check, so the author can run `update-wasm-caps.mjs` on it. On master
  (push or dispatch) a family uploads only when every step passed: an over-cap
  family stays red with no artifact, so `wasm-caps.yml` can never raise a cap
  master already overran. Failed sealing or cancelled runs publish nothing.
  Retention is measurement evidence only: the family job still fails, required
  coverage still refuses, and replay still requires a successful family job.
- **Rule 17: a PR touches the caps only when CI fails it for exceeding one.** The
  reserve is 128 KiB so ordinary growth fits. Do not raise a cap ahead of CI, for
  a reserve warning, or because a merge from master moved the size; on a conflict
  in `wasm-caps.json` take master's file. A PR that CI says is over raises that cap
  itself, to rule 17 on CI's measured size, in a separate commit that adds a dated
  `wasm-caps-history.md` row and carries a CLEAR naming the growth. The bot is not
  a path for absorbing an overrun.
- **The reserve is restored on master by a bot.** `.github/workflows/wasm-caps.yml`
  runs after every master push run of `Rust SDK`, downloads that run's
  `wasm-family-*` and `replay-combined-package` artifacts and runs
  `update-wasm-caps.mjs`: every family seal is validated with the MEASURED tree's
  own `validateCiWasm` (its input list defines that run's fingerprint), the Node
  module must match its seal, size = max(web, Node), and
  a cap with under 32 KiB left becomes ceil((measured + 128 KiB) / KiB) KiB; with
  more left it stays, so ordinary growth proposes nothing. Caps are never lowered;
  unmeasured families keep theirs; an unknown family refuses. Raised caps are
  pushed (lease-guarded, recreated from master, keeping raises it already
  carried) to the bot-owned branch `bot/wasm-caps` and written to the job
  summary. **The workflow calls no PR API and has no `pull-requests`
  permission**: Actions PR creation/approval stays OFF in this repo because these
  images run on boxes holding user keys (coordinator, #3686). Sam's local
  `fleet-watch` opens "chore(wasm): restore rule-17 reserve" with his token when
  the branch's caps differ from master and no PR is open; nothing auto-merges.
  **A bot push to the open PR queues its pull_request runs as
  `action_required`**, and those empty suites shadow any dispatched run's
  checks in the PR rollup, so #3690 stayed BLOCKED with green dispatched `ci`
  and `Rust / required coverage` at 16b8c590. The job therefore skips the push
  when the bot head's tree equals current master plus the new caps (comparing
  the caps file alone left #3737 on a stale base, conflicting), and after a push
  approves that head's queued runs (its only use of `actions: write`). Do not go
  back to dispatching.
- **Ceilings that are decisions, not measurements** (a combined raise ahead of
  measurement, a new family) are hand edits to `wasm-caps.json` with a dated
  line in `wasm-caps-history.md`, which also holds every pre-cutover provenance
  comment and measurement note. `wasm-budget.test.mjs` pins the mechanism and the
  cutover floors; do not reintroduce per-PR measurement census tuples.
- `wasm-caps.json`, its history and the updater are excluded from the beta
  wasm fingerprint (`HARNESS_NOT_BUILT`), so a bot raise forces no beta cut.

Native message-stat IDs borrow the existing topic key and one cached feed prefix
when encoding a frame, rather than retaining another formatted copy per topic.
The feed prefix uses inline decimal bytes; registering a feed adds no heap allocation.
The captured OKXEU X-Perp allocation regression preserves every emitted identity;
UTF-8, empty keys, interleaved strings and reconnect controls cover the writer.
The fixed 16-pair public replay and its 10% memory bound remain unchanged.

Bybit order-history retention is decided at completion and preserves earlier
page-failure causes.

OKX ordinary-history replay serves both recent and archive sources on every
product. The pinned eight-day window contains an archive-only fill, a stale
overlapping filled identity and a recent unfilled cancellation. The test-only
TS adapter reuses the frozen mapper/pager for both sources, keeping recent rows
before deduplication and applying the caller limit after the union. Strict
request matching and existing diagnostic allowlists remain required.
The archive-reference control seeds a complete market through `nativeFixture`
into `FrameStore` and publishes through `applyReferenceFixture`, matching the
neighboring balance reference; it never restores the removed mutable store API.

MEXC's HTTP 425 read labels are diagnostics only; typed refusals, backoff,
signing and write outcomes retain their existing controls.

WOO's exact signature-error auth classification changes diagnostics only; socket
recovery, signing, retry and write behavior retain their lifecycle controls.
Exact source 85a85576995b, Rust SDK run 44220127210, artifact 14390881543
measures equal optimized web/Node/replay modules at 2,683,302 bytes. The
coordinator's Rule 5 floor is 2,694,144 bytes, retaining 10,842 bytes and every
historical floor.

HyroTrader correlated auth-refusal metadata changes a Bybit-family input.
Keep its native admission/uncertainty controls and fresh optimized family evidence;
server negative-join fixtures retain the protected-provider and zero-write guards.

OKX empty-envelope diagnostics retain code-0 cancellation continuation, nonzero
stop behavior and the original native outcomes. Its scoped ordered-write tests
pin complete per-order cancellation reporting and the explicit unknown-diagnostic
fallback; optimized family evidence remains separate from these native controls.

BingX Spot qualification adds independent Spot public/private cases to the `bingx` suite.
The nondefault `bingx-spot-replay` WASM feature exports a fixed-credential fixture constructor;
normal factories still refuse Spot. Shipped family size checks run before the fixture build.
The ordinary BingX family includes the existing book and symbol-cancel input
codecs. Offline production probes run through the shipped/fixture admission
entry point and require no dispatch of unadvertised commands; perpetual capability
flags and the Spot admission/smoke gates remain independent.

BingX history diagnostics inspect failed responses with closed streaming visitors.
Compact optional detail preserves engine error and socket allocation budgets;
fresh web/Node artifacts must fit the existing family cap.

TxFlow agent refresh #3314 at merge 9bb43250830d measures 2,147,684 bytes;
refusal fix e959e2a7dc2e measures optimized web/Node 2,147,758 bytes. Its
2,158,592-byte floor retains the required 10 KiB reserve at that source.
The review fix based on 2c37c0e6af2d measures optimized web/Node 2,148,376 bytes;
its 2,159,616-byte floor retains 11,240 bytes. The private tape supplies the
owner-bound disposable agent approval before writes. Replay identity equates only
absent and explicit default `signatureChainId:2511`; economic action fields and
nondefault chain values stay exact. Signing validation remains independent.
WEEX in the same composition measures 2,028,105 bytes and retains a 2,038,784-byte
floor by the same rule. Merge f19209120d28 measures one byte more in each
family (2,148,377 and 2,028,106 bytes), retaining those floors and 10 KiB reserves.
Pinned profiles and remaining family/global budgets are unchanged.

TxFlow construction-feature guards require dispatch signing, address/nonce setup
and its hosted-wallet codec, with independent missing-feature refusals. The HTTP
HMAC hosted-signing feature cannot substitute for that testnet wallet codec.

Bybit product parity fixtures service the engine's set/clear timers and retain
original waiting HTTP permits until release or cancellation. Their monotonic
virtual clock also validates native signature timestamps; waits never refresh deadlines.

Shared artifact membership is frozen in `sdk-rs/artifact-census.json`. Additions
and retirements update that independent census explicitly; value-only edits do not.
Budget imports validate raw duplicate/name membership before evaluating the map.
The closed source scanner ignores nested template text and expressions, rejecting
unsupported regex/division syntax instead of guessing their lexical boundaries;
construction feature checks reject raw duplicate keys and missing policy rows.

Bybit terminal order-history retention is documented in `sdk-rs/venues/bybit/README.md`.
Its `history.rs` change is a counted beta-WASM input and requires a fresh release/pin;
this routing correction does not change family caps or construction membership.

Session adapter integration consumes native frames through `FrameStore`, including
fresh snapshot baselines on reconnect. The retained Lighter TS replay oracle uses
the generated nullable liquidation price contract: unknown prices, including
zero-quantity placeholders, are null before fixture encoding. It retains the
order-ID randomness and signature verification assertions.

The retained Bybit and inverse TS replay oracles publish unknown/nonpositive
liquidation prices as native null, including flat and option positions. Their
SCXF fixtures must pass the same generated Position contract as the Rust engine;
a zero/invalid liquidation sentinel cannot complete TS private replay startup.

BingX Spot replay tracks production decoder receipts alongside pending account reads.
Bounded drains precede ticks, checkpoints and final capture; event-loop yields
alone cannot establish completion of gzip decoding or its queued text messages.

#3640 retained BingX Spot and OKX fixture callbacks publish SCXF through the
explicit reference producer. Aster installs its taped axios transport before
construction so its closed secondary read client inherits it as well.
GitHub runner assignment metadata may lag started measurement steps: CI44248450357
returned runner_id=0 beyond the former 60-second window. Physical-job discovery
now re-lists for at most five minutes; missing/duplicate identities, retries and
nonpositive runner IDs still refuse, and replay/signing deadlines stay unchanged.

**Re-running failed jobs never recovers "Seal approved CPU measurement inputs"
(TEAL-47).** A re-run is attempt 2, and `cpu-ci.mjs` measures only attempt 1, so
the step says so and names the recovery: push a fresh commit. One exception (TEAL-1206):
approving a waiting run, as `wasm-caps.yml` does for the bot PR, also starts attempt 2.
`measurableAttempt` accepts it only when attempt 1's job list reads back empty. A runner_id still
0 after the window fails the same way, with "GitHub runner metadata lagged". Run
46501060693 had 9 of 35 jobs at runner_id=0 for 6.5 minutes. A sample of 1,451
passing seals from runs since 2026-11-20 all finished within 59s, so no seal has
been seen recovering after a re-list. The 30-minute job has no room for one either.
The sealed runner_id stays the API's value. `RUNNER_NAME` is the runner reporting
on itself, and GitHub does not document how it maps to runner_id.

The native workspace test row installs pinned Node and locked Yarn dependencies:
store-frames' risk and ownership tests execute maintained TypeScript/FrameStore
oracles. Missing tsx/TypeScript must fail setup rather than drop those cross-language tests.

Orderly account settings preserve simultaneous Cross/Isolated leverage: a
selected margin mode updates only that mode's positions. Unknown/global settings
retain their existing behavior. Orderly opts into full-order TIF comparison, representing absence as explicit
null across order types while retaining every reported value. Other families
keep their established limit-only comparison scope. The projection never
manufactures a compared TIF. Known-failure and accepted-difference manifests
are unchanged by this correction.

Native-store frame memory reservations include product metadata, ticker observation
columns, message-stat numeric rows and their string tail before temporary interning
tables are allocated. Full books reserve their known level columns, and the string
tail includes final alignment. LOCAL copies each owned flush once to JavaScript; snapshots keep independent
baselines.
The public 16-pair memory gate and all compared fields remain unchanged.

Managed HTTP preparation observations change shipped host JS, so they move the
beta input fingerprint and require a new release/pin. They do not change Rust
sources or waive fresh combined-consumer/size evidence or any retained floor.

Native CI is fail-complete. Every `Rust / native <check>` row runs its matrix
`command` through `run-all-checks.mjs`: one command per line (no `&&` chains),
each line runs even after an earlier failure, every `cargo test` carries
`--no-fail-fast`, and the step ends with a per-crate list of failing tests in the
log and step summary while still failing the job. `test-http-plan-feature-modes.py`
likewise runs every engine mode in its shard before failing. CI splits the modes
round-robin over three `engine-feature-modes (i/3)` jobs (`--shard i/3`; one serial
job took 30-38 min and set the Rust critical path); every shard sorts the same list,
so together they run each mode exactly once. #3640 needed four runs to surface
~124 failures because the first failing target stopped the job;
`affected-ci-workflow.test.mjs` pins this shape.

The same runner caps every Rust test at 120 s (TEAL-544, `test-time-cap.mjs`):
an over-cap test fails its command, and one still running at 120 s is killed with
it. Every pre-merge CI `cargo test`, including the Redis job, goes through it in
libtest's default output format; `test-time-cap.test.mjs` guards that. The two
master-only image workflows are exempt: they rerun capped tests after merge, and
NX's `unrolled-server-changes` reader pins the exchange workflow's exact bytes.
The mechanism and the `*_RUNS`/`#[ignore]` remedy are in CONTRIBUTING.md.

The native test row allows 45 minutes for its cold workspace build and separate
crypto-provider feature checks. Its source-only cache avoids runner disk exhaustion;
all three test commands remain required at the existing build concurrency.

Bitunix managed sockets retain private ping bytes, the independent ten-second
login-answer bound with Observe, first-pong idle gating, balance pacing and
read/reconciliation controls. Native host configuration validates the declared
4096 capacity; direct book/candle commands bound canonical future topics before
intent/settings mutation, independent of epoch state. Aliases share native topics;
refusal preserves accepted intent and the live feed. Frame-fed engines register
no managed Bitunix feeds. An unopened private dial is not a login-answer timeout.
Historical #2301 measurements and retained branch ceilings are archived in
`wasm-caps-history.md`; use the generated cap mechanism above, without restoring
per-PR measurement census tests or superseded batch/reviewer-count holds.

Binance saturated-history paging preserves the existing request pacing and caller
deadlines. The measured #3671 Binance floor and its historical CI provenance are
retained in `wasm-caps-history.md` as historical evidence. AGT-23 supersedes that
PR-local floor: the active cap follows master, and only the master artifact bot
restores its reserve. Fresh artifacts must fit the byte ceiling; reserve warnings
remain advisory. Native/combined consumers remain independent gates.


## Staged import release eligibility

The workflow reads only the SDK-local wrapper-owned staging ref. The read stays
inline so older staged source needs no new guard command.
Exact source equality exempts automatic supersession only; certification, hold,
input deduplication and tag custody are unchanged. The contract and M58 composition
regression live in `docs/plans/callers/beta-wasm-auto-release.md` and the existing
release workflow/guard test files. No cross-repository read credential is needed.

Hyperliquid Spot native-amend consumers provide timestamped depth evidence before
expecting a modify or sizing refusal. A separate missing-quote control requires
NotSent with no modify; untimed ticker mid/mark cannot satisfy the amend preflight.
