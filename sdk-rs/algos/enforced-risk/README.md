# Enforced risk and Auto SL (`safe-cex-enforced-risk`)

The one implementation of enforced risk mode and the Auto SL maintainer's policy
(TEAL-657, `docs/plans/REALTIME_EVENTS_v1.md` §14–15 in the monorepo). It is pure
(no clock, threads or I/O: callers pass `now`), builds for wasm32, and reaches
the engine only through `safe-cex-algos`' account port (`port.rs` builds the
policy book from an `AlgoStore`). The CLI runs it through the combined wasm
engine (TEAL-751, below). The hosted server links it for the DELEGATED
resident's Auto SL maintainer (TEAL-835, off by default; `hosts/server/DESIGN.md`
"Resident Auto SL"). Switching the web's maintainer to it and deleting the web's
TypeScript happen in later TEAL-657 rows.

| Module                                                                                  | TypeScript it ports                                                                                         |
| --------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `core/`                                                                                 | `packages/script-api-core/src/order/enforcedRisk.ts` (gate, budgets, Auto SL pricing, entry-stop amends)    |
| `reservations.rs`                                                                       | `enforcedRiskReservations.ts`                                                                               |
| `settings.rs`, `currency.rs`, `walk.rs`, `messages.rs`, `attached_legs.rs`, `venues.rs` | the matching `enforcedRisk*.ts` / `riskCurrency.ts` leaves                                                  |
| `cli_gate.rs`, `port.rs`                                                                | `packages/cli-core/src/order/enforcedRisk/` (`admitGated`, `gateCliAlgoStart`, their book and ledger reads) |
| `js/`                                                                                   | the JSON boundary TS hosts call through the wasm engine (below)                                             |
| `host/`                                                                                 | the web host's `apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion}.ts`       |

`stop_trigger::auto_stop_trigger` is the one choice of an Auto SL stop's trigger source (TEAL-755):
mark wherever the venue's exchange metadata lists it, else none, keeping the venue's default
(after safe-cex `resolveEnforcedRiskStopTrigger`). Hosts send it as `sl_trigger_type`.
KuCoin Futures is excepted (`MARK_UNMAINTAINABLE`): its mark goes stale without an open book, which a
mark stop's amend refuses. The TypeScript resolver has no such exception and still picks mark there. Auto SL prices still reference last (`ticker_last`), not the trigger source.

`decide_stop_edit` and `decide_opening_amend` judge captured stop terms and resting-entry amends.
Both preserve the TypeScript decisions, including snap prices, capped sizes, cancellation advice
and warning metadata. The `decideStopEdit` and `decideOpeningAmend` parity families exercise
seeded general books and small books with stop-limits, tied prices and partial coverage;
`tests/amends.rs` keeps their functional contracts independent of the temporary oracle.

Same-size closer edits also ask the exact venue listing about independent resting
reservations at one known set of terms. Beside an immediate stop, indivisible at-once
fills are interleaved with stops at the reference, preserving each world's relative
fill order, bracket scopes and flat-drop behavior. Split at-once fills, tied partial
fills, unread brackets, shared reservation identities and multi-term reservations stay
outside this proof. The `decideStopCloser` parity family and long/short functional
regressions cover admissions and the stranding refusals that must remain.

The maintenance pass keeps a standing stop up to 5 bps closer to the market
than the target. Clamped targets and pre-entry tightening use tick equality.

## Parity: the TypeScript is the oracle

Until the TypeScript is deleted, every output must match it exactly: floats bit
for bit, strings byte for byte, and members present or absent exactly as TS
leaves them (JSON drops `undefined`; `null` is kept). The workspace crate `safe-cex-num` holds
the JS number semantics (`Math.max` NaN propagation, `toFixed`/`toPrecision` ties, `String(x)`)
the `@tealstreet/math` step rounding and the safe-cex `sizing.ts` conversions this crate calls;
its `Market` implements `safe_cex_num::sizing::SizingMarket` for the latter.

`tests/parity.rs` spawns `node --import tsx parity/oracle.ts` from the repo
root. The oracle draws each family's cases from a fixed seed, runs the real
TypeScript on them and prints one JSON line per case. The test runs every case
through `js::call` (what the wasm export runs) and fails on any divergence, or
on a family that one side runs and the other does not. No case or expected value
is stored anywhere: add a family to `parity/*Families.ts` and give it a runner
arm in `src/js/*.rs`, and never copy an expected value by hand. The tests hold
only the oracle spawn and the comparison (`tests/parity/diff.rs`).

The CLI gate's TypeScript is gone from cli-core (TEAL-751), so `parity/cli/` keeps
it as it shipped, as the oracle of `cliFamilies.ts` only. Change it only together
with `cli_gate.rs`, for a deliberate change of the CLI's rule. It is deleted with
the TEAL-657 TypeScript cutover, together with the rest of the TS oracle.

```
cargo test -p safe-cex-enforced-risk --test parity -- --nocapture
ENFORCED_RISK_PARITY_ONLY=autoStopPrice,autoStopOpening   # some families only
ENFORCED_RISK_PARITY_SCALE=4                              # more cases per family
ENFORCED_RISK_PARITY_SEED=1                               # another draw (default 657)
```

When a divergence comes from an input no host can produce, fix the generator
and say why in a comment there. Never loosen the comparison.

**The web host's oracle lives in the monorepo.** Its TypeScript (`apps/web/src/order/`) is not on this
mirror, so `tests/parity_web.rs` runs `parity/web/oracle.ts` from an NX checkout named by
`ENFORCED_RISK_NX_ROOT` and holds `host/` to the real web modules the same way: the opening decision,
ownership, `coreBookOf`, `autoStopOptionsOf`, `pastMaxLossAlone`, the owned record and the maintainer's
holds over seeded clock sequences, comparing message keys and params as well as text.

CI runs it on every SDK PR in `.github/workflows/nx-integration.yml`, against NX master with the PR
overlaid, through `harness/run-all-checks.mjs` like every CI cargo test. Elsewhere its checks are `#[ignore]`d,
and run without `ENFORCED_RISK_NX_ROOT` they fail rather than pass. There is one test per family, and the
maintainer family runs as four shards (`ENFORCED_RISK_PARITY_SHARD=k/n` in the oracle) so each stays under the
120 s per-test cap. `web_families_match` holds the oracle's family list to `FAMILIES` in both directions. The
oracle's stderr and the full divergent cases go to files under `target/tmp/enforced-risk-web-parity/`, never to
the log, because CI runs in a public mirror's job and the oracle is private NX code. The shared core resolves
from the checkout that holds this crate, so that checkout needs its own `yarn install` as well as the NX one:

```
yarn install   # at this checkout's root, then:
ENFORCED_RISK_NX_ROOT=<nx checkout with node_modules> \
  cargo test -p safe-cex-enforced-risk --test parity_web -- --include-ignored [web_maintainer]
```

`ENFORCED_RISK_PARITY_SCALE` and `_SEED` work as for the mirror tier. Each case starts with an empty diagnostic
ring: `autoStopTelemetry` only records, but the ring re-redacts all of its entries on every write.

A change to the web TS in NX is caught by the next SDK PR's run. NX's own path-filtered job for that direction
needs this crate imported there first, so it lands after the import (TEAL-657).

`host/*_tests.rs` are functional tests ported from the web suites, each naming the TS test it comes from.

Host messages are `host::messages::RuntimeMessage`: the web's `trade.enforced-risk-runtime-*` key, its
params, and the English default, so a host translates them as the web does today.

## The JSON boundary (`js/`, TEAL-751)

TS hosts run the crate through the combined wasm engine (`sdk-rs/hosts/wasm`,
feature `enforced-risk`): `enforcedRiskCall(op, input)` is `js::call`, and the
`AutoStopMaintainer` class wraps `js::maintainer::Maintainer`. Every parity family is
an op by its own name; the host ops (`cliAdmitOrder`, `cliAlgoStart`,
`cliGovernedAccount`, `reservationOp`, `legPositions`, `isWorkingOpeningRow`,
`withEnforcedRiskDefaults`, `tagAutoStopClientOrderId`) and the maintainer's methods
are documented in `sdk-rs/hosts/wasm/js/engine.d.mts`. Non-finite numbers travel as
`{"$f": …}` both ways. The adapters live here so they are tested natively
(`js/tests.rs`); `hosts/wasm/js/enforced-risk.test.mjs` feeds every oracle case to the
built wasm with the same comparison.

The maintainer replays the web host's call order: an account round runs
`begin_account_round`, plans every side before any applies, then answers one write
at a time; a tighten is `tightenAutoStopBeforeOpening`'s state machine, its waits
returned to the host as `{wait}` steps. Timers, leases and the venue calls stay the
host's.

### Auto SL add sizing

For an add to an open position, Auto SL caps size using a stop at least
`minStopDistancePct` away from the current reference price. The field is
optional in enforced risk settings and in governed account overrides. Missing
or invalid overrides inherit the global setting, and the effective default is
0.5%. Values must be greater than zero and less than 75, Auto SL's band
(`MAX_MIN_STOP_DISTANCE_PERCENT`, TEAL-844). When the floor falls
between ticks, the stop rounds away from market. The max-loss and liquidation
checks still apply, and closes and reduce-only orders bypass add sizing.

Where no whole lot fits under the floor, and the smallest size fits without it, the
opening carries `minStopDistancePct` (TEAL-844): on `noFit`, or on the gate's
trade-room `refused` at the floor's own price, where the floor puts the open trade
past its max loss. That `refused` is still decided on the real book, the trader's
stops put back, and the host words it `auto_no_fit_distance` only where the gate
refuses there. A floor `noFit` is final and worded the same; without the field,
`auto_no_fit` and the gate's own wording stay. Either way the host first checks that
one lot fits on the real book with its stop one tick past every entry the search walks
past (`auto_stop_entry_prices`: working entries, extra entries and the order's legs),
so a resting entry deeper than the order cannot hide the floor (TEAL-858).

The seeded Auto SL parity cases explicitly use the legacy tick bound. Both
harnesses (`tests/parity/legacy.rs` and the wasm test) put a positive distance
small enough to leave that bound in force on the case they hand to `call`.
`call` itself is the production op and always applies the real floor.
The `autoStopOpeningFloor` and `autoStopPriceFloor` families keep the floor live
(TEAL-828): default, configured and invalid floors, with the reference set so the
floor lands exactly on a tick or between ticks. They compare the floor price, every
result field, and `minStopDistancePct`, which is present only when the floor
lowered the admitted whole-lot count. At the default seed and scale the suite
fails if a draw stops reaching any of these: a floor-caused cap; an at-floor size
that keeps its lots; a cap on a tick or between ticks; the short-side reference
2.2 at tick 0.001, whose floor is 2.211; a floor past a learned venue band; a
floor past the liquidation buffer; or a no-fit or a refusal that names the floor
(TEAL-844).

Floors beyond the venue band or liquidation follow the TypeScript. The band
clamps to the floor. An add that fits its max loss at the floor, but whose
floor lies past the liquidation buffer, answers `liquidation` and is not sized
down. An add too large for its max loss at the floor is a `noFit` first and is
capped as usual.

### Auto SL resize amounts

`host::maintainer::placement_amount_of` converts a sized stop's native target back to the amount
its amend sends. On KuCoin Futures that amount is the replacement's total contracts, so the
order's filled contracts (`filled / contract_size`, as the venue's replacement subtracts them) are
added back. A stop with fills and no known multiplier refuses the resize (TEAL-866). The web's
`placementAmountOf` can still convert there from `filledInPlacementUnits`, which the crate's
`Order` does not carry. Every other venue scales by the row's own native ratio.

KuCoin auto stops are Whole today, so the maintainer never computes this amount for KuCoin. If
they become Sized, the venue's protective preflight still refuses to replace a partly filled stop
before cancelling it; this keeps the amount right for the stops it does replace.
