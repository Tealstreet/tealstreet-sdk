# Enforced risk and Auto SL (`safe-cex-enforced-risk`)

The one implementation of enforced risk mode and the Auto SL maintainer's policy
(TEAL-657, `docs/plans/REALTIME_EVENTS_v1.md` §14–15 in the monorepo). It is pure
(no clock, threads or I/O: callers pass `now`), builds for wasm32, and reaches
the engine only through `safe-cex-algos`' account port (`port.rs` builds the
policy book from an `AlgoStore`). Nothing calls it yet. Wiring it into the venue
wasm, switching the resident maintainer to it and deleting the TypeScript happen
in later TEAL-657 rows.

| Module                                                                                  | TypeScript it ports                                                                                      |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `core/`                                                                                 | `packages/script-api-core/src/order/enforcedRisk.ts` (gate, budgets, Auto SL pricing, entry-stop amends) |
| `reservations.rs`                                                                       | `enforcedRiskReservations.ts`                                                                            |
| `settings.rs`, `currency.rs`, `walk.rs`, `messages.rs`, `attached_legs.rs`, `venues.rs` | the matching `enforcedRisk*.ts` / `riskCurrency.ts` leaves                                               |
| `cli_gate.rs`, `port.rs`                                                                | `packages/cli-core/src/order/enforcedRisk/` (`gateCliAlgoStart` and its book)                            |
| `host/`                                                                                 | the web host's `apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion}.ts`    |

`decideStopEdit` and `decideOpeningAmend` are not ported yet. The
`TradeModel` fields only they read carry a per-site `dead_code` allow.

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
through the crate and fails on any divergence, or on a family that one side
runs and the other does not. No case or expected value is stored anywhere:
add a family to `parity/*Families.ts` and give it a runner arm in
`tests/parity/*.rs`, and never copy an expected value by hand.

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

## Minimum Auto SL distance (TEAL-737)

`ModeSettings.minStopDistancePct` and the resolved `EnforcedPolicy` default to
**0.5% of the current reference price**, including settings written before the
field existed. A governed account can override it alongside max loss. Valid
values are finite and strictly between 0 and 100; invalid stored values use the
global setting or default. Exempt accounts retain their remembered override.

The closest Auto SL tick is the farther of the tick strictly past every entry
and the minimum-distance boundary rounded away from the reference price. The
budget sizes openings at that boundary, including the position, working entries,
fees and buffer. A smaller whole-lot add is sent when it fits; when even the
smallest add would require crossing the boundary, `minimumStopDistance` names
that refusal. It is distinct from a position already past max loss, so it does
not mark an otherwise valid position as excluded. Liquidation cannot override
the minimum. Existing stop-edit policy still governs the trader's manual stops.

`parity/minimumStopDistanceCases.json` holds inputs shared by the Rust functional
checks and the `autoStopMinimumDistance` TS oracle family: long/short adds with a
far stop, capped adds, and zero-lot refusals over fine, fractional and coarse ticks,
including values just either side of a tick. No oracle outputs are checked in.
The family uses every fixture deterministically even when its draw count is scaled.

The TS oracle must acquire the same settings field/default/override, closest-tick
bound, refusal reason and runtime message params in NX before parity can pass.
This SDK change deliberately leaves the TS policy untouched; the companion also
needs settings controls and translations for the runtime messages. Run the new
family with `ENFORCED_RISK_PARITY_ONLY=autoStopMinimumDistance`.
