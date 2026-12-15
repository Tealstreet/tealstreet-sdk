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
| `host/planned_stops.rs`                                                                 | the web host's `enforcedRiskPlannedStops.ts` and `holdStopAsPlanned` (TEAL-465)                          |

`decideStopEdit` and `decideOpeningAmend` are not ported yet. The
`TradeModel` fields only they read carry a per-site `dead_code` allow.

## Parity: the TypeScript is the oracle

Until the TypeScript is deleted, every output must match it exactly: floats bit
for bit, strings byte for byte, and members present or absent exactly as TS
leaves them (JSON drops `undefined`; `null` is kept). `crate::num` holds the JS
number semantics (`Math.max` NaN propagation, `toFixed`/`toPrecision` ties,
`String(x)`).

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

**The web host is not covered by parity.** Its TypeScript is not on this
mirror, so `host/` is held by functional tests ported from the web suites
(`host/*_tests.rs`). Each of those tests names the TS test it comes from.
