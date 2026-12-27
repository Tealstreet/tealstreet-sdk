# Hosted EXEC

`safe-cex-exec` ports the CLI-text worker route, not JavaScript evaluation.
Its `ExecFactory` is registered per account and creates scope-owned executions
for the starting socket. The shared algo runtime supplies `Host`, feeds exact
engine completions through `complete`, and calls `dispose` when that scope
closes. It owns all timers and scheduling.

`Host::snapshot` is a current engine-frame projection with the existing TS
`markets`, `tickers`, `orders` and `positions` fields. `Host::call` maps method
and arguments through the server's existing engine-backed `callMethod`
translation. It must return an admission failure or later deliver exactly one
completion; it never retries a write. Tokens belong to this Exec instance.
`Host::emit` receives the existing event's argument, before the server wraps it
in its existing worker event array/envelope.

This crate supports echo, last/mark/index prices, symbol/filtered/ID
cancellation, leverage, buy/sell, close, stop, break-even, trailing stop and
move, bump, scale, swarm and typed chaser/TWAP delegation. It preserves semicolon ordering, concurrent `@`
slices, optional reqId, last-sequential-result replies and structured native
errors. It creates no scheduler, process, venue transport or signer.

All 58 registered CLI command names have a native route or an explicit hosted
refusal. Server registration uses the shared account runtime and typed algo
books. Browser-side script preprocessing remains client-owned; there is no
JavaScript interpreter. Source oracles include cli-core command tests,
`CommandHandler.test.ts` and `worker-host/router*.test.ts`.

The native `ExecFactory` implements the shared runtime's `AlgoFactory`; add it
to the server registry (the native server already does this). Integration tests use the real shared LocalSet
scope and typed engine commands. Network and venue execution are not exercised.
Payload bounds and bare-chain failure behavior are specified in the caller
fragment, including the intentional cross-symbol ID-suffix cancellation rule.

Buy/sell sizes accept USD prefix/suffix or balance/position percentages and
convert into native contracts. Price, lot rounding, protective stop, reduce-only
clamp and instrument preflight follow cli-core's order policy. `reduce` with an
attached `stop` is refused before sizing with the engine's
`REDUCE_ONLY_LEGS_REFUSAL` copy (AGT-135), as the engine would refuse it (AGT-120). Comma symbols
issue one engine command at a time, preparing each successor from the current
store; failures stop that symbol fan-out without retry. An explicit semicolon
chain continues after failures as in TS, except a failed sleep/wait stops its
remaining steps so a false condition cannot release a trade.
On a Spot market a sized `stop buy` is sent as an ordinary buy, never reduce-only,
and a buy that could only close a position (`stop buy` with no size, `trail`) is
refused before any call, as cli-core does (TEAL-1255).
Successful capture data contains only the native returned IDs, including [].

Sizes round to the market's `amountStep`, which the native snapshot takes from
`Venue::order_minimum`: MEXC publishes `precision.amount` in coins but counts
contracts (TEAL-1210). Openings round to the nearest step. A percentage of a
position being closed and every `scale` rung round down, and all of a position
stays exact. Dollar-sized closes round down on MEXC and to the nearest step
elsewhere, as in TS. A sized stop that rounds to 0 is refused, because 0 means
the whole position. `tests/data/contract-sizes.json` holds the contracts each
command sends; cli-core's `contractSizes.parity.test.ts` reads the same table.
Its `closingCases` are what the TS sends once #4669 and #4580 merge; move them
to `cases` then.

The account budget now counts every dispatched call, not just @ slices.

Inject `ExecFactory::with_algos(account_name, chasers, twap)` with the same
ChaserBook and cloned TwapFactory registered for direct ops. The account name
is trusted server configuration. CLI TWAP starts a real shared schedule, fixing
the TS hosted router's discarded taskAction; CLI list/stop inspect that schedule.

Sleep and wait run on the shared account scope. Conditions poll only current
engine frames (100 ms), support sustain/timeout, and dispose with their scope.
There is no venue-read loop. UTC clock waits use the next HHMM occurrence;
variables still require the client-side PreprocessStore.

Store displays include orders, positions/focused card, margin, spot, markets,
status/connection diagnostics, instrument check and maximum-size projection.
Missing coin/loaded telemetry stays unknown. Help names/aliases/descriptions/
examples come from the TS registered catalog via scripts/generate-cli-catalog.py;
its --check mode detects drift. Browser account/session/preprocess state remains
outside this crate. Display commands do not fetch venue data.

Position size and valuation arithmetic use the independent `safe-cex-position-math`
policy crate. EXEC does not access the engine's numeric internals or depend on
the ECMAScript compatibility crate; the AccountPort boundary remains unchanged.

Chart requests bounded candles through the engine, renders the current position
and order overlays, and uses explicit UTC time-axis labels. It creates no candle
transport or independent subscription. Empty or malformed results refuse.

Account and prompt mutations explicitly refuse in hosted mode; payloads cannot
create account state or supply credentials. Account reads use the trusted
account, and the plain account list retains the TS worker's empty adapter
result. Prompt preview reads the current snapshot and keeps unknown socket
telemetry unknown; terminal clear is unavailable. Exchange schemas and prompt
presets are generated with the help catalog, with a scoped drift check. Legacy
sequential callers without reqId receive the TS worker's refusal-log fallback.

**A symbol cancel refused unsent still cancels what the store shows (TEAL-935).** OKX refuses
a symbol-wide cancel NotSent while its order list is stale, since an empty list there proves
nothing. Before any close, a nuke then cancels by id the open orders the store shows for that
target. The refusal stays a named failure, so the nuke never reports the symbol cleared.

**Nuke and close-all on options (TEAL-426, Sam 2026-12-09).** An option is a
symbol in `AlgoStore::option_symbols` (engine derivative products naming a call
or put), never a guess from its text. Its orders are cancelled first: a nuke
cancels everything, and close-all cancels every option symbol with a live
order, an open position or a host placement, positionless ones included, and no
other symbol. Then each option gets ONE reduce-only ImmediateOrCancel limit at
the band edge: a long sells at `limits.price.min`, or one price tick without
it. No venue publishes an upper band, so a short is not sent; nor is anything
on a venue whose option record lacks IOC, or after a failed cancel of its
symbol, of all symbols or of the account. Option closes are never retried and
never sent at market; every option still open after settling is a named
`option: true` failure saying why. Perp and spot closes, retries and messages
are unchanged.

**The option code is behind the `options` feature** (here and on
safe-cex-chaser and safe-cex-algo-twap, which need safe-cex-algos'
`product-semantics`). Only the option families (Binance, Bybit) and the server
enable it, so every other venue's wasm links none of it and stays within its
size cap. Its tests (`tests/nuke_options.rs` and the option cases elsewhere)
run under the workspace test, where the server unifies the feature on; run a
single crate with `--features options`.
