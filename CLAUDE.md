# Claude Guidance

Read [`AGENTS.md`](AGENTS.md) first. It is the canonical root guidance for all
coding agents in this mirror.

Package- and app-specific `CLAUDE.md` files still apply. Before editing package
or app code, read the nearest `CLAUDE.md` and treat it as the more specific
context.

The host ownership observation/teardown contract lives in
[`sdk-rs/README.md`](sdk-rs/README.md#host-ownership-observation-and-teardown).

Native hosted diagnostic owner attribution is documented in
`sdk-rs/hosts/server/DESIGN.md` under the Sentry event allowlist.

Bybit's sparse ticker freshness contract lives in
[`sdk-rs/README.md`](sdk-rs/README.md#bybit-ticker-reference-freshness).
Ticker seen-times survive `Store::set_tickers` for unchanged prices; see
[`sdk-rs/README.md`](sdk-rs/README.md#ticker-reference-seen-times-across-table-replacement).

Bitget login-only timestamp-expiry recovery samples a bounded public clock and
re-signs on the current socket at dispatch. See `sdk-rs/venues/bitget/README.md`.

Tests that build throwaway git repos must isolate the environment first (`sdk-rs/scripts/git_fixture_isolation.py`, `sdk-rs/harness/git-fixture-isolation.mjs`, `scripts/git-fixture-isolation.cjs`): an inherited `GIT_DIR` sent fixture commits into a real checkout and replaced PR #3858's branch.

Synthetic-fixture scan provenance is documented beside exact historical records
in [`.gitleaksignore`](.gitleaksignore); current fixture construction stays in its package tests.

Bybit REST mutation release budgets and their per-order batch floor
are documented in [`sdk-rs/venues/bybit/README.md`](sdk-rs/venues/bybit/README.md#bybit-rest-write-pacing).
The engine owns the clocks and fences; only a validated native `10006` rejection
is known, never resendable. Contradictory and unproven responses remain Unknown.

A Bybit amend ack answers the command but never moves a row or removes a leg: it asks
for an order census (a snapshot on HyroTrader), and only that census and private frames
move rows (TEAL-226). See [`sdk-rs/venues/bybit/README.md`](sdk-rs/venues/bybit/README.md#amend-acknowledgements-teal-226).

Hyperliquid candle reads retain their original deadline while a requested public
catalogue row is pending and its discovery is reading or retrying; stalled
discovery refuses at once as unavailable. Known markets stay immediate; settled
missing or explicitly excluded rows refuse. See `sdk-rs/venues/hyperliquid/README.md`.

DELEGATED is venue-generic under the same hosted eligibility as COSIGNED. Use
one runtime `DELEGATED` kill switch/per-user pin; `DELEGATED_BYBIT` is only its
compatibility alias. Mobile is DELEGATED-only; DELEGATED clients have no WASM
engine or local signing, and every write is a typed v1 action over the existing
hosted WebSocket. Current contract: `docs/plans/callers/delegated-action-frames.md`;
older mode/transport discussions are explicitly superseded where they disagree.

OKX amend and algo edit acks answer the command and move no row; each burst gets a census at
250 ms and a confirming one at 2 s (TEAL-226). See
[`sdk-rs/venues/okx/README.md`](sdk-rs/venues/okx/README.md#amend-acknowledgements-teal-226).

Crypto.com amend acks also answer the command and move no row, with the same 250 ms
and 2 s censuses (TEAL-226). See
[`sdk-rs/venues/cryptocom/README.md`](sdk-rs/venues/cryptocom/README.md#amend-acknowledgements-teal-226).

OKX EEA config-before-catalogue startup and bounded signature refusals are
documented in [`sdk-rs/venues/okx/README.md`](sdk-rs/venues/okx/README.md#eea-private-startup).
OKX's native write-diagnostic section also documents empty-envelope cancellation
reasons and passive per-order reporting; neither grants retry or continuation authority.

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

Binance USD-M/COIN-M limit amends are one native modify, so a refused move leaves the
order resting; PM, Spot, Options and every stop keep cancel-replace. A PM or Spot limit
whose replacement would break PERCENT_PRICE is refused before its cancel. Answer mapping,
the band check and the modify-count limit: `sdk-rs/venues/binance/README.md` "Limit amends" (TEAL-30).

Hyperliquid amends a passive plain limit with one `batchModify` (TEAL-33). HL cancels
first, so "Error placing new order during modify" is the lost-order outcome; only its
captured validation refusals leave the order unchanged. A GTC price that may execute keeps
cancel-then-replace; a post-only one, or an ALO row of unknown intent after a reload, is
refused `notSent`, never switched to GTC. See `sdk-rs/venues/hyperliquid/README.md` "Native limit amends".

BingX swap LIMIT price moves use `cancelReplace`, which has no mode that keeps the original
when the new order is refused. Quantity bounds and `tradeMinUSDT` are refused `notSent` first;
a reply that cancelled without a replacement says so, and other backend refusals say the order
may have been cancelled and end Unknown, so the orders are re-read (TEAL-32). See `sdk-rs/venues/bingx/README.md`.

A refused Bitget Classic `modify-order` falls back to cancel-then-place only on 40922 (not a
`live` limit) over a fill the store already holds; every other refusal leaves the order untouched. Every limit amend first checks
the published `buy/sellLimitPriceRatio` band (TEAL-31). See `sdk-rs/venues/bitget/README.md`.

Phemex moves a plain limit's price with one native `/g-orders/replace`, which keeps the order id;
the command reports that id, so a DELEGATED receipt settles applied, not Unknown (TEAL-212). Its
private frame reports the replaced version as `ReplaceToCanceled`/Canceled before the same id
`ReAdded`: that row never ends the order (`OrderRow::replaced_out`). Taken as terminal, it hid live orders.

MEXC has no regular-limit modify. A limit amend that would cancel first reads the live band
(`maxBidPrice`/`minAskPrice` from the contract ticker) and refuses `NotSent` past it or when it
cannot be read; computing it from cached quotes failed live (TEAL-29).
See `sdk-rs/venues/mexc/README.md` "Limit amends".

KuCoin Classic Futures has no order modify. A limit amend, including a bracketed entry,
reads the contract's live `buyLimit`/`sellLimit` before its cancel and refuses `NotSent` past
it or when it cannot be read. The edge moves with mark, so a refusal after the cancel still says
the order was cancelled (TEAL-242). See `sdk-rs/venues/kucoin/README.md` "Futures limit amends".

WEEX has no regular-order modify either. A limit amend checks the tick-rounded price against the
published `buyLimitPriceRatio`/`sellLimitPriceRatio` before its cancel. WEEX names no reference
price, so the check uses any live mark, last or index price, as on Bitget. With no ratio or no
live price, nothing is checked (TEAL-244). See `sdk-rs/venues/weex/README.md` "Limit amends".

ApeX Omni has no order modify and enforces no limit-price band (live, TEAL-29), so amends keep
cancel-then-replace with no band check. A code 3 replacement refusal is proven only by its exact
margin or reduce-only key. See `sdk-rs/venues/apexomni/README.md` "Limit amends".

Bitrue futures has no order modify and publishes no limit-price band, so amends keep
cancel-then-place with no band check. A documented refusal of the replacement is a proven
decline; any other answer stays Unknown, unresent (TEAL-240). See `sdk-rs/venues/bitrue/README.md` "Limit amends".

Lighter placements complete only on venue proof (an `accountOrders` row or a
failed `tx`), never on the `sendTx` ACK alone; plain limit amends are one native
modify, completed only by its executed `tx`. A failed or unproven transaction
resyncs the nonce. See `sdk-rs/venues/lighter/README.md` (AGT-45, AGT-77).

A split bracket's own entry and legs, never another order's rows, carry an optional
`role` (`entry`/`takeProfit`/`stopLoss`/`other`) on OKX, Binance, BingX futures, AsterDEX,
GRVT, Backpack limit entries, Hyperliquid and WOO, whose one positional algo holding both
legs is `other`. Display data only, never outcome evidence (AGT-214; `delegated-order-frames.md`).
DELEGATED receipts carry it too (`DELEGATED_LEG_ROLES` on since the router accepted it, AGT-252).
Hosted `callMethod:done` errors already forward the engine error with roles, so readers of
those frames must stay lenient: an unknown `role` drops only itself, never the leg or list.

Bitunix keeps one position TP/SL order per position, both legs under one id, and
a placement without a leg replaces it. The REST pending list has no `type`, so
`full_position_ids` remembers ids learned from `POSITION_TPSL` pushes and position
placements; a push that adds a leg lists both legs under derived ids (AGT-71).

OKX keeps one entire-position TP/SL algo per position. A lone full leg beside a
held one-leg full algo joins it through amend-algos (OKX makes it an `oco`), and
cancelling one leg of a two-leg algo deletes only that leg. See
`sdk-rs/venues/okx/README.md` "Entire-position TP/SL" (AGT-68, AGT-98).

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

Hyperliquid pre-send `/info` admission diagnostics retain timeout/NotSent with the
closed `info_admission` cause. The relay/post-handoff boundary is documented in
`sdk-rs/README.md` under Browser request-failure diagnostics.

Cancelling an unfilled Backpack limit bracket entry also cancels its linked TP/SL legs
(TEAL-180), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/backpack/README.md` "Entry-cancel TP/SL cascade".

Bybit's closed later-page read diagnostics and owning-result completeness bridge
are documented in `sdk-rs/venues/bybit/README.md` under Later-page history failure
diagnostics. They add no pagination, retry or write authority.

Cancelling an unfilled single-lot BingX bracket entry also cancels its linked TP/SL legs
(TEAL-179), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/bingx/README.md` "Entry-cancel TP/SL cascade".

Cancelling an unfilled single-lot WOO bracket entry also cancels its linked positional
TP/SL (TEAL-182), unless a position on that side is open; a partly filled entry keeps it.
Link and failure rules: `sdk-rs/venues/woo/README.md` "Entry-cancel TP/SL cascade".

BingX sent cancel/amend invalid-input diagnostics carry only closed request shape;
its bounds and replacement-provenance semantics live in `sdk-rs/venues/bingx/README.md`.

OKX ordinary historical orders retain native gross close PnL and signed aggregate
fee/credit totals with their currencies. Unknown money remains absent; this does
not promote the orders axis grade. The projection and limits are documented in
[`sdk-rs/venues/okx/README.md`](sdk-rs/venues/okx/README.md#order-history-financial-projection).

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
