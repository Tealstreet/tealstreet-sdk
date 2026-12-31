# WebSocket mutation authority

`Cx::send` and `send_signed` are for control traffic: subscriptions, session
authentication and heartbeats. A venue must classify orders and setting changes
as writes, just as it declares `Operation::Mutation` for HTTP. The engine does not
infer operation semantics from JSON or endpoint names.

Construct those intents with `Cx::websocket_write` using an engine-issued
mutation `Context`, then queue them with `send_websocket_write`. The opaque
`WebSocketWrite` cannot be constructed directly or passed to control sends.
Only command-owned mutations can construct one; Read, Background and Session
contexts cannot. Foreign, expired and revoked contexts fail before an intent is
returned, and submission validates again. Only live Private or Business socket
identities are accepted.

The managed request lifecycle holds the intent until signing completes, then
emits an opaque `WebSocketWriteBinding` in the existing outbound envelope. The
binding retains a process-unique issuer stamp for its creating engine. Readiness
and final claim reject a foreign binding before admission, even when a replacement
engine repeats every request, socket and permit counter. HTTP wire tokens are unchanged.
The native transport reserves its single-use permit through the same
`Venue::http_release` registration, `http_release_veto`, pacing and write journal
as HTTP mutations. Admission callbacks run before the physical handoff, outside
the socket-state mutex. `WebSocketHandoff` revalidates the socket and uses its
single-use `WebSocketCommit` only around `start_send`. A refused handoff aborts
as `NotSent`; pacing, nonce release floors and write fences advance only with
an accepted handoff. `on_signing_release` runs afterward outside the socket lock.
Both drain and final claim check the socket; final claim requires its completed
handshake. The shared lifecycle's HTTP packet carries the frame text; it never
reaches an HTTP executor. Only admitted reservations reach the physical send.
Signing recipes see `WsSend` and cannot replace its socket identity. A credentialed
context requires a signing recipe; an unsigned context cannot attach one.

The returned `RequestId` identifies the managed attempt. A future adopting venue
must correlate its socket acknowledgement to that ID and deliver the decoded
reply through `Event::HttpResponse` (or loss through `HttpFailed`). Its existing
HTTP write-fact, reconciliation and completion hooks then record the result.
The same original deadline bounds preparation, signing and the response; loss
after release remains an uncertain write. There is no implicit socket retry.
If pacing is not ready at the final claim, the intent fails before send.

Hosts must register their final claim handoff with `enable_websocket_write_host`.
The native host implements it through `Transport::connect_socket` and its
connection-owned `WebSocketWriter`. The writer checks an open socket and writer
readiness before invoking the claim callback, then hands off the frame without
an async queue or yield. Connecting, busy, closed and unsupported writers fail
as `NotSent` without committing. Socket retirement or replacement during
admission also remains `NotSent`; uncertain physical send or flush failures are
`Unknown`. Legacy string queues carry control traffic only. Custom native
transports default to no mutation writer and must opt into this contract.
WASM and custom hosts without that registration refuse submission before any
signing or preparation; the existing browser
bridge has no WebSocket mutation handoff.

Managed feed sockets and HTTP Mutation groups are refused: their current
contracts authorize subscription interests and HTTP batch handoffs respectively,
and supply no socket mutation handoff. Explicit HTTP egress is also refused because
an existing socket cannot inherit an HTTP route. No venue currently adopts this API;
venue transport behavior is unchanged.

# Serial plan continuation after a write refused before release

A serial Plan normally continues only from a delivered call; a released write
whose transport failed stays fenced (`serial_uncertain`), and a failed read may
only be followed by a read (`failed_read_cannot_continue_as_mutation`). One
narrow addition (AGT-34): a write whose attempt was never released and whose
journal result is `Failed` with `NotSent` (a `http_release_veto`, signing or
pacing refusal) may be followed by one immediate Mutation through
`continue_serial_plan`. Nothing reached the venue, so this is a decision, not a
retry. Bybit uses it to put a cancelled partial stop back when its replacement is
vetoed at release. The journal compacts that attempt as a NotSent refusal.

# Unknown guidance for settings

A setting command (`SetLeverage`, `SetMarginType`, `SetPositionMode`, `SetStpMode`) that
ends Unknown ends with `SETTING_GUIDANCE` ("Check the setting before trying again.") instead
of the order guidance. The engine records these commands in `IoCore::setting_commands` at
dispatch, not in the request registry, because a venue may issue its request after the
dispatch window. `finish_sealed_command` rewrites the error, its write-plan element errors and
its reports, and `command_error` rewrites a venue's interim warning; telemetry keeps the engine
wording. Finishing the command or rejecting it at
entry clears the record, and any later dispatch reusing the id resets it. A stale completion
(`Seal::Stale`) is not the command's end and leaves it in place.
`carries_guidance` counts the setting action alongside order actions and rejects duplicate
setting actions or a mixture of setting and order actions.

# Integration tests behind `test-support`

Integration tests that use `safe_cex_engine::test_support` start with
`#![cfg(feature = "test-support")]`. They include the Unknown-outcome telemetry
suites `journal_unknown_telemetry`, `journal_unknown_multileg` and
`unknown_outcome_telemetry`. A bare `cargo test -p safe-cex-engine` compiles
them to zero tests, so run them with:

```bash
cargo test -p safe-cex-engine --features test-support
```

Workspace CI enables the feature through the venue crates' dev-dependencies,
so CI runs them.

# Two cancels of one order

An order lock refuses a second cancel of an order as "already in flight". A venue whose
`share_cancel` answers `true` lets it wait instead, when both name exactly the same orders. It
then ends with the first one's answer (`OrderLocks::follow`): this part's own in a split cancel,
and the proof of an order found gone once that is read. Only Hyperliquid does so, for a trader's
cancel of what a grid already cancels. Cancel-all is not covered.

# Minimum order size

Every `PlaceOrders`, `AmendOrder` and `AmendOrderWithSymbol` command crosses
`order_minimum` at command entry, before order locks, signing or any venue code.
That covers place, amend, TP/SL, reduce-only and conditional orders, and the
chaser and TWAP children, which are ordinary engine commands. The size is
rounded to the market's amount step as venues round it (nearest step). The
check fails when the result is below the larger of the step and the venue's
minimum. An amend, or a placement whose every row fails, is then refused as
`invalidInput`/`NotSent`, naming the minimum:
"Order size 0.0003 BTC is below Bybit's minimum of 0.001 BTC." A contract
minimum also gives its currency value ("minimum of 4 contracts (4000 BTC)").
Orders that pass are sent unchanged.

The rule is to refuse only what the venue would reject, and never valid rows
with it. A batch that holds a sendable row therefore goes to the venue.

Three kinds of row are the exception and refuse the whole batch, valid rows included
(TEAL-1165, TEAL-1400): an opening row below the minimum, unless the batch also holds a plain
close that stands on its own, which then goes out while no opening row does; a size that rounds to 0, which a venue may read as the whole
position, and any negative or non-finite size, whatever the order's kind, `reduceOnly` or
`close`. The message names that row and says that none of the orders were sent. An explicit 0
is still the whole position on a stop, take profit or trailing stop, and on a `close` order
where `Venue::closes_whole_without_size` says so (MEXC). It is refused elsewhere.

For any other row, the venue reports a below-minimum refusal itself, and the parity pins for those
rows stand (OKX and BloFin later rows, split tails the venue makes).

`Venue::order_minimum` states the minimum in the venue's order-amount units. The
default is the market's step and `limits.amount.min`. Some venues mix units, so
they override it:

- OKX and BloFin count orders and the step in contracts, but keep the legacy
  `limits.amount.min` of `minSz * ctVal` in base. The minimum is divided by the
  contract value.
- MEXC counts `vol` in contracts, but scales both the step and the minimum to
  base. Both are divided by the contract size.
- KuCoin futures count lots, and the unit is named as contracts.
- Polymarket's `precision.amount` counts decimal places (2), not a step, so
  its step is `10^-precision.amount`.
- A minimum derived from a notional is no quantity minimum, so these venues are
  held to the step only. BingX spot's `minQty` is `minNotional / price` at
  catalogue time. A Coinbase INTX perp without `min_quantity` falls back to its
  dollar `min_notional_value`. Coinbase CFM futures count contracts.

A symbol-routed amend (`AmendOrderWithSymbol`) of an order the Store has not seen
uses the named market. Its kind is unknown there, so it is held to one step.
- Binance futures (USD-M, PM, COIN-M) merge `LOT_SIZE` and `MARKET_LOT_SIZE`
  minQty into `limits.amount.min`. `MARKET_LOT_SIZE` binds market orders only,
  so other kinds are held to the stored `LOT_SIZE` minQty. Where that is
  unknown, as on a frame-fed engine, they are held to the step.
- Lighter market orders keep only the step check. Legacy TS exempts them
  (`lighter.exchange.ts:2540-2549`) because Lighter accepts them below its
  minimums.

Unknown markets, unusable steps and a zero size are left to the venue. A zero
size means "the whole position" to a protective stop. A `close` order is also
left to the venue: it closes the whole position (Binance `closePosition`), so
its amount is not the size it sends. This holds for its placement and its amends.

Orders that can only reduce a position (`reduceOnly`, stop-loss,
take-profit and trailing stops) are held to one amount step, not to the minimum.
They are still refused when the size rounds to zero. The engine cannot tell a full
close of a position smaller than the minimum from a partial reduce, and some
venues accept the full close. Venues that refuse every sub-minimum lot keep their
own checks; Bybit derivatives and MEXC do.

Bybit inverse used to round a size under 0.5 USD-contract and raise it to one
contract (`bybitinverse.exchange.ts:1628-1650`). That order is now refused, and
the raise is reached only by closing rows and mixed batches.

The engine Market has no minimum notional, so notional minimums (Hyperliquid's
$10, Bybit's `minNotionalValue`) are still left to the venue.

Algos size orders before the engine sees them, and `Venue::order_minimum` can
read venue state (Binance's per-symbol LOT_SIZE). So hosts evaluate it through
`Engine::order_minimum` when they project the engine store for the algos, and
`AlgoStore::order_minimums` carries each market's limit and market minimum. The
native server's `AccountHandle::read_with_minimum` lends the engine's rule for
that read; the wasm host projects through `AnyEngine::order_minimum`. TWAP's
start gate and slice floor read the minimum for the plan's slice kind, in order
units. OKX's trailing-stop size edits use OKX's own rule. A chaser
whose placement the engine refused before sending stops with the engine's text,
not "The venue refused the order". PARITY-EXCEPTION: TS `ChaserOrderManager.ts`
words every `invalidInput` refusal that way.
