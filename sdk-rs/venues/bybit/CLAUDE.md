# Bybit agent notes

Bybit's sparse ticker freshness contract lives in
[`sdk-rs/README.md`](../../README.md#bybit-ticker-reference-freshness).

Option tickers stream only for held and working options, open option books or candles,
and the options named by `SetTickerSymbols`; linear, inverse and spot tickers never read
that set (TEAL-429, `src/option_stream.rs`). Contract:
[`docs/plans/callers/option-tickers.md`](../../../docs/plans/callers/option-tickers.md#streaming-by-interest-teal-429).

Bybit REST mutation release budgets and their per-order batch floor
are documented in [`sdk-rs/venues/bybit/README.md`](README.md#bybit-rest-write-pacing).
The engine owns the clocks and fences; only a validated native `10006` rejection
is known, never resendable. Contradictory and unproven responses remain Unknown.

A Bybit amend ack answers the command but never moves a row or removes a leg: it asks
for an order census (a snapshot on HyroTrader), and only that census and private frames
move rows (TEAL-226). A frame-fed page asks its data source for that census (TEAL-1054). "Order not modified" on a
leg clear is done only once a by-id read of the parent shows no leg, else Unknown (TEAL-1061). See [`sdk-rs/venues/bybit/README.md`](README.md#amend-acknowledgements-teal-226).

Bybit's closed later-page read diagnostics and owning-result completeness bridge
are documented in `sdk-rs/venues/bybit/README.md` under Later-page history failure
diagnostics. They add no pagination, retry or write authority.

Balance between wallet events (Bybit never pushes wallet/position on mark moves): 5 s
wallet+position reads while open, mark-anchored live PnL, `total` against the PnL each
wallet saw, `free` moved only by marks. See [`sdk-rs/venues/bybit/README.md`](README.md#balance-between-wallet-events).

Bybit public reconnects prune delivered dated contracts using native expiry before
replaying subscriptions; unknown topics produce one grouped warning. See
[`README.md`](README.md#unknown-public-topics).

Options list and expire mid-session: an option-only background walk merges rows in
place and expired options stay inactive (TEAL-425). See
[`README.md`](README.md#option-listing-teal-425).

Linear and inverse entries send attached legs as `tpslMode: Partial` on every lot, so each
stop covers only its own order, unless the caller sets `attachedStopScope: 'position'`
(TEAL-644), which sends them Full on the first lot and remainder only; HyroTrader ignores
`tpslMode` and stays Full. See [`README.md`](README.md#attached-stops-are-order-scoped-teal-478).

Bybit positional TP/SL uses Set Trading Stop, which has no orderLinkId field. Entry-attached SL/TP has
no independently selectable child ID; the create-order orderLinkId belongs to the entry. Other adapters'
protective-ID support is surveyed in packages/safe-cex/CLIENT_ORDER_IDS.md; this adapter is unchanged.

A partial position-mode switch holds the new mode only on symbols that moved, and its command
error names the kept ones. See [`README.md`](README.md#partial-position-mode-switch).
