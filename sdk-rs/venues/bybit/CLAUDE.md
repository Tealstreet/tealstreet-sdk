# Bybit agent notes

Bybit's sparse ticker freshness contract lives in
[`sdk-rs/README.md`](../../README.md#bybit-ticker-reference-freshness).

Option tickers stream only for held and working options, open option books or candles,
and the options named by `SetTickerSymbols`; linear, inverse and spot tickers never read
that set, only `SetTickerInterest` (next section) (TEAL-429, `src/option_stream.rs`). Contract:
[`docs/plans/callers/option-tickers.md`](../../../docs/plans/callers/option-tickers.md#streaming-by-interest-teal-429).

**Linear, inverse and spot tickers stream by interest once a host names one** (TEAL-943,
`src/ticker_interest.rs`, `SetTickerInterest`). Until then every ticker streams. Rules that
are easy to break:

- The engine adds position and live-order symbols, open books, candles and trades itself;
  never make a host responsible for them. A host adds its own algos.
- Each feed with any ticker on it also streams its busiest market. A feed quiet for a
  minute is redialled, and one quiet market alone would be.
- A released ticker lingers 30 s. Rows that do not stream are read over REST every 30 s,
  and once when a host opens every market.
- A REST read never overwrites a row this socket has delivered: linear deltas omit
  unchanged fields, so a wrong value would stay. Nor does a list read overwrite a price read
  after the list was asked for. It goes in through `Store::show_ticker`,
  which never counts as a fresh reference; `update_ticker` would.
- Once an interest was ever named, a conditional, stop or trailing order, or a limit or
  market order with a trigger, with no reference
  under 5 s old reads the price before it is sent (`trading/ordinary/price.rs`), under
  "every market" too, whose subscribes are paced. A read older than 5 s prices nothing, and
  without a price the order is refused `notSent`. A stop closing the whole position needs none.
  Moving a trailing stop counts too, and a kept read answers only the references it held.
  A tick since the read was sent beats its answer.
- After a partial-stop edit has cancelled the old stop, only a streamed price may veto the
  replacement, never one read over REST, for display or for an algo: that would leave the
  position without a stop.
- An algo prices from the host's copy of the store, so it asks first: `ticker_stale` names
  rows nothing streams whose last price is over 5 s old, and `VenueAction::ReadTicker` reads
  one into the store and streams it for 30 s (`AlgoCx::fresh_price`). Any new algo code that
  prices or sizes from a ticker must await it and refuse on its error.
  Two exceptions: ending a chase still runs on the last known price when a read fails, and a
  TWAP start checks its slices against the minimum order value at the stored price, however
  old. That check sizes nothing, and every slice still reads before it is sent.
  A slice waiting for that read stays in the schedule: once taken out it is saved as in
  flight, which a restore must treat as possibly sent.
- A frame-fed page takes what is live from its worker: `VENUE_STATE` ends with the streamed
  symbols once a host narrowed the tickers, and `Store::set_source_streams` keeps every other
  row from counting as seen. A new venue that narrows tickers must export the same list.
- A symbol wanted again while its unsubscribe is still queued is resubscribed: without a
  new snapshot its unchanged prices could never count as fresh.
- Hyro keeps its own capped set and ignores the interest.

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

**A partly filled entry's attached stop already works (TEAL-1292, live on linear).** Bybit lists a stop for exactly
the filled part in the same millisecond, and keeps it when the rest is cancelled. So `attached_stop_starts_when_whole`
stays false here, and `CoverFilledPart` is refused: it would add a second stop. Pin: `partial_stops/part_filled_entry.rs`.

Ticker open interest is one side (TEAL-1595): take `singleOpenInterest`, which Bybit sends beside
`openInterest` ("the sum of both sides"), and halve only when it is missing. It is rounded to two
decimals, so a contract with almost none reads coarse. Options send only `openInterest`; kept as sent.
