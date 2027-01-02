# Claude Guidance

Read [`AGENTS.md`](AGENTS.md) first. It is the canonical root guidance for all
coding agents in this mirror.

Venue-specific notes go in that venue's own `sdk-rs/venues/<venue>/CLAUDE.md`
(create it if missing), never in this file. Read it, with the venue's `README.md`
where one exists, before changing that venue. This file keeps only rules that span venues: per-venue
pointers appended here made every venue PR conflict with the next.

Package- and app-specific `CLAUDE.md` files still apply. Before editing package
or app code, read the nearest `CLAUDE.md` and treat it as the more specific
context.

The native exchange image workflow pushes a per-attempt staging tag, retries
keyless signing up to five times with backoff, then verifies the exact workflow
identity before publishing `sdk-<sha>`. Its final check verifies that tag and
requires the signed digest to match the build. Offline workflow tests live in
`.github/tests/native-image-signing.test.cjs` and run in SDK checks.

The host ownership observation/teardown contract lives in
[`sdk-rs/README.md`](sdk-rs/README.md#host-ownership-observation-and-teardown).

Native hosted diagnostic owner attribution is documented in
`sdk-rs/hosts/server/DESIGN.md` under the Sentry event allowlist.
Shared native diagnostic-copy formatting is documented in `sdk-rs/README.md`
under Diagnostic copies.

Ticker seen-times survive `Store::set_tickers` for unchanged prices; see
[`sdk-rs/README.md`](sdk-rs/README.md#ticker-reference-seen-times-across-table-replacement).

The typed protective-amend warning contract (`PROTECTIVE_AMEND_REFUSED`) and its
NotSent/no-effects boundary are documented at the start of `sdk-rs/README.md`.

Tests that build throwaway git repos must isolate the environment first (`sdk-rs/scripts/git_fixture_isolation.py`, `sdk-rs/harness/git-fixture-isolation.mjs`, `scripts/git-fixture-isolation.cjs`): an inherited `GIT_DIR` sent fixture commits into a real checkout and replaced PR #3858's branch.

Synthetic-fixture scan provenance is documented beside exact historical records
in [`.gitleaksignore`](.gitleaksignore); current fixture construction stays in its package tests.

DELEGATED is venue-generic under the same hosted eligibility as COSIGNED. Use
one runtime `DELEGATED` kill switch/per-user pin; `DELEGATED_BYBIT` is only its
compatibility alias. Mobile is DELEGATED-only; DELEGATED clients have no WASM
engine or local signing, and every write is a typed v1 action over the existing
hosted WebSocket. Current contract: `docs/plans/callers/delegated-action-frames.md`;
older mode/transport discussions are explicitly superseded where they disagree.

Order book sizes are the venue's own order unit, unscaled: plain contracts wherever `Market.contractSize`
is not 1, coins elsewhere and on Spot (TEAL-1400). The TypeScript frame reader adds `amountBase` (coins) and
`amountQuote` (quote currency) to every level; an adapter or a screen that multiplies too shows sizes scaled twice. Rule: [`sdk-rs/README.md`](sdk-rs/README.md#order-book-sizes-teal-1400).

Closed join-proof v1 payloads and canonical public identity facts are documented
in `docs/plans/callers/public-key-admission.md`. The pure crypto helpers do not
enable Session admission or venue readiness. The separate SDK/WASM device dispatch
retains the original signing host and owner; it does not activate any server venue.

A venue's post-only refusal or post-only auto-cancel keeps the words it always read and ends
with `POST_ONLY_REFUSED` (`VenueError::post_only_refused`, TEAL-209), on the command error and the
`order.rejected` notice alike; consumers test `ends_with`, like `REDUCE_ONLY_REFUSED`, and a message
naming a replacement stays an error. An amend whose post-only refusal cancelled the resting order
(Kraken edit `postWouldExecute`, Binance GTX native modify) is a loss and carries no suffix, nor do
SDK-side NotSent post-only pre-checks.

A reduce-only or `close` order carrying a non-zero stop-loss or take-profit is refused
`NotSent` by the engine, for every venue, before any lock, fence or venue sees it
(`PlaceOrderOpts::reduce_only_with_attached_legs`, AGT-120). The TS reference mirrors it in
every `placeOrder`/`placeOrders` with `reduceOnlyWithAttachedLegs`.

A stop-loss or take-profit whose `price` differs from its `triggerPrice` is a stop-limit; the engine
refuses it `NotSent` unless the venue declares `Venue::places_stop_limits` (TEAL-1178, `sdk-rs/README.md`).
A `limit` or `market` order with a `triggerPrice` becomes `conditional` where `Venue::trigger_entries`
says so and is refused `NotSent` elsewhere, by the same rule (TEAL-1194).

A `reduceOnly` or `close` buy on a Spot market (`Market.is_spot`) is refused `NotSent` by the engine,
for every venue and order kind (`PlaceOrderOpts::position_only_buy`, TEAL-1255): Spot holds no short,
so it would spend cash. The whole command is refused. A Spot sell with either flag is sent as a plain
cash sell, so an adapter must accept it and leave the flag off the wire.

An order marked `close` only ever reduces a position (TEAL-1370). On every market that is not Spot the
engine sets `reduceOnly` on it before any lock, fence or venue sees it, so an adapter reads `reduce_only`
alone: one-way mode sends the flag, hedge mode names the held side.

An order that can open or grow a position is never sent larger than entered (TEAL-1400): the engine rounds its size
down to the venue's step, for a placement and an amend's new size, and the lots of a split order add up to exactly the
order. Orders that only reduce keep their size; on Spot only a stop, take profit or trailing stop that sells is one. An adapter states its step in the order's own unit in
`Venue::order_minimum` and splits with `num::split_lots`; Bitrue is the one exception. Rule:
[`sdk-rs/README.md`](sdk-rs/README.md#opening-orders-are-never-larger-than-entered-teal-1400).
A size that rounds to 0 refuses the whole command `NotSent`, whatever its flags, except a `close` stop where
`Venue::close_stops_ignore_size` holds. Only a typed 0 on a stop, take
profit or trailing stop (on MEXC also on a plain `close` order) means the whole position; never send a 0 that came from rounding.
An order may carry `size` in coins or dollars instead of `amount`, never both, and an edit of it is the command
`amendOrderSize`. Rule: [`sdk-rs/README.md`](sdk-rs/README.md#orders-sized-in-coins-or-dollars-teal-1400).

The capability `refusesRestingEntryLegs` (TEAL-1181, extension word bit 1) says the venue cannot tie
a stop-loss or take-profit to a limit that may rest. The engine refuses such an order whole, `NotSent`,
before any venue sees it. Binance Spot and Kraken Spot report it too (TEAL-1285); without
`enforcesReduceOnly` an IOC or FOK limit is refused as well, so a form that mirrors the refusal reads
both flags. Unknown or older records read `false`.
A host that adds its own stop to entries must read it and place that stop after the fill.

The capability `attachedStopStartsWhenWhole` (TEAL-1267, TEAL-1292, extension word bit 2; Hyperliquid perps, BloFin, Bitunix, ApeX) says an
entry's attached stop works only once the entry has filled whole and is cancelled with a partly filled one.
There a cancel first gives the filled part its own stop (not on Bitunix, which lists one itself once the entry has ended; one implementation, `sdk-rs/engine/src/cover.rs`). When it cannot, that order is kept and the error
contains `CANCEL_HELD` (`isCancelHeld` in safe-cex); the other orders still go. Only a trader's own
"cancel anyway" sends `withoutStop`; scripts, algos and hosted code report the kept order instead.
The command `coverFilledPart {id}` places the same stop while the entry rests, and takes it back once the entry's
own works; other venues refuse it `Unsupported`. While Auto SL is on, only the holder of the
account's Auto SL lease sends it: the hosted resident, or the page, which checks its lease right before each send. While
Auto SL is off, no device is elected: each tab waits a random 0.5 to 8.5 s before it sends. The engine reads the venue's
open stops right before the stop goes out and places nothing if a new one is there. If that list can't be read, nothing
is sent on a guess and the trader is told. A host asks the engine `filledPartsDue` (`sdk-rs/engine/src/cover_due.rs`) which
entries are due and when to ask again, and sends one at a time.
Unknown or older records read `false`.

The capability `resizesOversizedStops` (TEAL-1543, extension word bit 6; KuCoin futures) says the venue cancels a stop
larger than the position instead of closing with it. There `filledPartsDue` names our own stops that became too large, and
`coverFilledPart` replaces each with one of the position's size, by the same rules for who sends it. A host that gates
those two commands reads both flags. Unknown or older records read `false`.

The capability `linkedSellExits` (TEAL-1285, extension word bit 3) says one `conditional` sell with a
stop-loss and a take-profit, and no price or trigger of its own, is placed as one linked pair (OCO). The
engine refuses that shape `NotSent` for a buy and on every other venue, and never sends it as two orders,
because on Spot both could fill. `reduceOnly` is accepted on it. Unknown or older records read `false`.
`linksRestingExits` (bit 4) says that pair may name a resting stop-loss or take-profit in `replacesOrderId`,
which becomes one side. OKX Spot must cancel it first, and puts it back if the pair is refused. Hosts must check it first: an engine without it would leave the resting order.

The capability `enforcesReduceOnly` (`Capabilities::enforces_reduce_only`, flag bit 31, TEAL-486) says
the venue itself refuses or clips a reduce-only order that would open or grow a position. It is
`true` only where the SDK sends reduce-only as a real flag on every shape AND the venue's own docs say
so; each `true` cites both beside it. Unknown, older or unverified records read `false`
(`enforcesReduceOnly()` in safe-cex). The narrower `closingOrdersOnlyClose` (TEAL-1409, extension word
bit 5) says it only of a plain market, limit, stop-loss or take-profit order, in every position mode the
account can use; trailing stops, `conditional` orders and attached legs still need `enforcesReduceOnly`.
`closingOrdersOnlyClose()` in safe-cex reads true for either flag. The uncertain-placement fence admits a
reduce-only order only on `Capabilities::reduce_only_enforced`, these two flags on a known non-spot market,
so the fence and what hosts read cannot disagree (TEAL-488). Venues have no separate fence hook; widen the
fence only by proving a capability.

A split bracket's own entry and legs, never another order's rows, carry an optional
`role` (`entry`/`takeProfit`/`stopLoss`/`other`) on OKX, Binance, BingX futures, AsterDEX,
GRVT, Backpack limit entries, Hyperliquid and WOO, whose one positional algo holding both
legs is `other`. Display data only, never outcome evidence (AGT-214; `delegated-order-frames.md`).
DELEGATED receipts carry it too (`DELEGATED_LEG_ROLES` on since the router accepted it, AGT-252).
Hosted `callMethod:done` errors already forward the engine error with roles, so readers of
those frames must stay lenient: an unknown `role` drops only itself, never the leg or list.

`PlaceOrderOpts.attachedStopScope` (`'position' | 'order'`, TEAL-644) asks for an entry's attached
stop to cover the whole position or only that order. Bybit linear/inverse acts on it. On a standalone
Hyperliquid or KuCoin futures stop, `order` keeps the size as sent instead of covering the whole position
(`sdk-rs/engine/src/whole_stop.rs`). Every other venue ignores it, and absent keeps each venue's default. DELEGATED
placements accept it.

`Market.reduceOnlyMarket` (TEAL-477) is required in Rust and optional in TypeScript, so
callers' existing Market literals stay valid; absent reads false. Read it per market with
`reduceOnlyMarket(market)`, not from a host venue table. Venue/API evidence and
conservative defaults are documented in `docs/reduce-only-market.md`.

A native host may give a command a send authority (`Engine::set_command_authority`, TEAL-872),
bound to the command entry it creates and kept by any execution it joins. Each call returns a
guard that makes the host's revocation refuse (`Busy`), never wait: the engine holds one from
signing activation to the signature's completion and across each claim, and refuses the send
`notSent` when none is given. A revocation guarantees nothing is claimed and no signing starts
after it returns; signing already running ends first only while its guards are held, so a host
signing apart from the engine keeps the attempt's `SigningLease` (`take_signing_authority`)
with that work until it completes or is dropped. A request claimed before it may still reach
the wire, since the transport runs after the claim. `return_to_browser` answers `Busy` while a
lease is held. A pruned or stale entry keeps its command's authority for that command's next
entry; a fresh command with its id is refused at receipt and at entry until the binding is
cleared, which a direct engine consumer does itself once the command is over.
Only a venue declaring `Venue::fences_command_writes` (every command write managed) takes one;
any other refuses it, so the host answers `notSent`. A declaring venue cannot mint command
repair entitlements or admit native independent writes. Set it only after auditing the venue for
owner-less `Cx::request` or legacy-signed writes, command repair entitlements and native
independent writes.

`builderFeeExempt` is the one engine switch that drops every venue's builder/integrator fee
and its approval reads (TEAL-571); contract in `sdk-rs/README.md` "Builder-fee exemption".

## RULE — sizes are coins or dollars, never contracts

Every size a person or a script sees or types must be in the coin or in dollars. Contracts must stay inside the
exchange's own adapter, and no screen, form, script or CLI may multiply by `contractSize`. Several still do. The full
rule, what an integration must prove before it is finished, and what does not follow it yet:
[`packages/safe-cex/CLAUDE.md`](packages/safe-cex/CLAUDE.md#rule--sizes-are-coins-or-dollars-never-contracts).

## Shared artifact census

Shared WASM budget and construction-policy memberships are checked against
`sdk-rs/artifact-census.json`. Registry builds reject duplicate, missing or unknown
policy venues; synthetic codegen fixtures use the test-only renderer seam.

## Rust SDK CPU checks: removed by Sam 2026-11-17

The CPU gate matrix, shared certification, their planner, Bitget paired ratio gate
and nightly gate monitor were removed by Sam 2026-11-17. Replay measurements and retained evidence remain;
required coverage and combined consumers are unchanged. The measurement below
is historical, not a current job inventory.

Measured 2026-11-16 using `gh api` for `rust.yml` runs/jobs, commit check-runs,
PR merge times and branch protection. Validate response shapes, use
`--paginate --slurp` on paged endpoints, and count the latest check per name.
Keep cancelled and incomplete runs separate from failures; `updated_at` alone
does not establish completion. These are observations, not fixed job counts:

| Evidence                                                                                                                                                                                                   | Observed result                                                                                                                                    |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| [PR #3572 run 43924049794](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43924049794), head `6b7aaca074c4`                                                                                     | 148 latest-per-name checks; 32 failed: 31 `Rust / CPU gate (<suite>)` checks and `Rust / shared CPU certification`.                                |
| [Master push 43942850047](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43942850047), head `9fa98a6e3417`                                                                                      | All 31 venue CPU gates and shared CPU certification failed; `Rust / required coverage` succeeded.                                                  |
| Latest 12 master pushes, [43833710373](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43833710373) through [43957235270](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43957235270) | All 11 completed runs failed (created 08:44–19:46 UTC); the newest was still in progress.                                                          |
| Latest 30 Rust SDK runs, [43847198220](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43847198220) through [43957235270](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43957235270) | 19 failed with CPU-gate failures, 8 cancelled, 1 succeeded, 2 incomplete. Cancelled runs are not counted as failures.                              |
| [PR #3579 run 43871164658](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/43871164658), head `fbb59e4455d4`                                                                                     | All 31 venue CPU gates completed at 13:59:29–13:59:35 UTC, after the [13:55:34 UTC merge](https://github.com/Tealstreet/tealstreet-sdk/pull/3579). |

At measurement time, the source condition in [rust.yml](.github/workflows/rust.yml) was
`always() && needs.selection.outputs.replayRequired == 'true'`.
[ci-selection.mjs](sdk-rs/harness/ci-selection.mjs) selects `full: !isPr`, so
those jobs ran on selected PRs **and master**, not PRs alone. Their cardinality
tracked `cpu-final.strategy.matrix.suite`; the measured matrix had 31 entries.

Branch protection requires `ci` and `Rust / required coverage`, not these CPU
checks. The required-coverage job does not depend on the CPU jobs, and
`beta-wasm-release` depends on required coverage rather than CPU certification.
Historically, CPU failures could coexist with a merge/release and conclude after
a PR merged. The dated observations above explain those aggregate red runs.
The retained replay measurements still record CPU and memory results; they do
not publish the removed CPU checks. Required coverage and release dependencies
are unchanged.

Decision: removed by Sam 2026-11-17, on master and pull requests. The shared
measurement helpers remain for replay collection and offline evidence inspection;
CI no longer plans, certifies or publishes CPU gate statuses.

Update `sdk-rs/harness/CLAUDE.md` with the next real fingerprint mover; its CPU gate policy is superseded by this decision.

## Native server image PR checks

`docker-native-server-pr.yml` builds both production Dockerfiles from the repo root on PRs.
It imports the master image caches with a read-only automatic token; it never publishes images or caches.
The existing master-only workflows remain the sole image publishers and signers.

The wrapper-owned SDK staging signal and narrow automatic supersession exception
are documented in `docs/plans/callers/beta-wasm-auto-release.md`.

## User-facing notification wording

Messages shown in the UI use calm, plain language: what happened, then at most
one short action. Unconfirmed changes still ask users to check before retrying;
missing protection remains explicit. Keep structured outcomes, retries and
severity unchanged, including recognition of retained older messages.
Venue display decorators preserve retained and current check-open-orders guidance
without adding a second action.
Summary formatting retains diagnostic context and checks each warning separately
from the terminal error when omitting repeated guidance.
**Order-risk notices must keep the phrase "may still be open"** (or another phrase
in NX `apps/web/src/components/toasts/unmanagedOrderRisk.ts`): NX keeps those
toasts on screen by matching text, so a calmer rewrite without it lets an
order-risk warning auto-dismiss. Native detail goes before a trailing "Check …"
action (`safe_cex_engine::error::with_detail`), never after it.
**The LOCAL lost-chase notice (`algoControlWatch.ts` `unendedChase`) must start
"Chase on X ended without a result: "**: NX `isPageEngineLostChaseNotice`
(`apps/web/src/order/hostedAlgoInterruption.ts`) matches that prefix to drop it on
Hosted accounts, whose own notice replaces it.

Bracket identity namespace continuity is shared by `sdk-rs/engine/src/client_order_id.rs` and
`packages/safe-cex/src/exchanges/clientOrderId.ts`; per-venue caller-ID support and limits live in
`packages/safe-cex/CLIENT_ORDER_IDS.md`.
