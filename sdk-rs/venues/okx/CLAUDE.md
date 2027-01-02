# OKX agent notes

The Business socket carries `orders-algo`. Its close and reopen invalidate the orders list.
Hosted and LOCAL store frames report `businessInitialized` and `businessDisconnectCount`
separately so order consumers can detect an outage while the Private socket stays up (TEAL-935).
The counter includes closed open transports even when the host has no venue close code.
Startup and order-bearing socket gaps hold the SDK freshness marker until each affected socket
acknowledges its order topics and a subsequent census covers regular and algo orders.
An acknowledgement timeout or a channel connection-limit termination prompts a managed reconnect.
An unreadable algo page marks coverage incomplete and schedules a paced retry. A working order the
private stream reports but cannot read (undecodable, or mapping to no order) does the same: the stream
decodes row by row, holds coverage and asks for a census, as it does for a working row with no `instId`. Each unreadable working order is told once
through `orders.unreadable`; a readable row or a committed census without it sends `orders.readable`.
Iceberg, TWAP and chase algo rows (`unmodelled_algo`) are out of scope: skipped, never
unreadable, and no census lists them; any other unknown type still holds coverage.
An unreadable working order holds only the symbol it names (TEAL-992): a census with no other gap makes
the list current for the rest. A row with no id or `instId`, an unreadable page or a stream gap
holds the account.
A symbol-wide cancel on a stale list first reads that symbol's pending orders and algos from OKX,
then cancels what the read lists (known rows by store id, so legs and brackets follow; others by
native id). A refused, unreadable or timed-out read cancels nothing and fails `NotSent`, saying the
orders may still be open (TEAL-935 review B). An uncovered census retains acknowledged order IDs for cancellation.
OKX Spot holds only cash orders, and OKX lists margin orders under the same `instId`. So every one of these paths
skips a row whose `tdMode` is not cash: census, stream (undecodable rows too) and the symbol-wide cancel's read.

OKX amend and algo edit acks answer the command and move no row; each burst gets a census at
250 ms and a confirming one at 2 s (TEAL-226). See
[`sdk-rs/venues/okx/README.md`](README.md#amend-acknowledgements-teal-226).

OKX EEA config-before-catalogue startup and bounded signature refusals are
documented in [`sdk-rs/venues/okx/README.md`](README.md#eea-private-startup).
OKX's native write-diagnostic section also documents empty-envelope cancellation
reasons and passive per-order reporting; neither grants retry or continuation authority.

OKX keeps one entire-position TP/SL algo per position. A lone full leg beside a
held one-leg full algo joins it through amend-algos (OKX makes it an `oco`), and
cancelling one leg of a two-leg algo deletes only that leg. Like an edit's, those
acks move no row and ask for the census (TEAL-231). See
`sdk-rs/venues/okx/README.md` "Entire-position TP/SL" (AGT-68, AGT-98).

A closing order takes `tdMode` from the open position it closes, never a fixed `cross`: OKX refuses
the wrong mode with 51023, which left isolated positions with no stop (TEAL-1313). Entries and their own
legs stay cross. After repeated 51023 refusals only a TP/SL may try the other mode; never let a trailing
stop or a close do so, and keep `reduceOnly` on every trailing stop, or it can open a position. See README
"Margin mode of a closing order".

OKX ordinary historical orders retain native gross close PnL and signed aggregate
fee/credit totals with their currencies. Unknown money remains absent; this does
not promote the orders axis grade. The projection and limits are documented in
[`sdk-rs/venues/okx/README.md`](README.md#order-history-financial-projection).

A caller client order ID on one standalone stop-loss or take-profit goes out as its `algoClOrdId`
(TEAL-550, live 2026-12-13: REST pending rows and the `orders-algo` channel echo it). A full leg that
would merge with the other full leg into one algo is refused `NotSent` when either leg carries a caller
ID (one starting with neither `broker_tag()` nor `BROKER`), because the merged algo keeps a single ID.
So the TS wrapper mints a stop's ID as `ts` + 30 alphanumerics, never broker-prefixed, and offers
none for a whole-position stop, which must stay free to merge. Bracket entries still refuse a caller ID: their legs' `algoClOrdId`s are the bracket link.
See `tests/caller_stop_id.rs` and packages/safe-cex/CLIENT_ORDER_IDS.md.

A native 60018 "instId doesn't exist" retires that public topic, warns once per `instId` (an
`index-tickers` underlying is its own id) and refreshes the catalogue (`retire_missing_public_topic`).
A refusal of a topic we no longer stream whose instrument or underlying a catalogue removed
(`departed_instruments`) is a silent echo; a streamed topic always retires (TEALSTREET-NEXT-E76).
An instrument OKX still lists keeps its other channels: some channels legitimately lack an instId.
The catalogue refreshes only after such a refusal; nothing polls for delistings.

A derivative ticker's `vol24h` counts contracts and `volCcy24h` coins; Spot's `volCcy24h` is quote currency (TEAL-1397,
live 2026-12-30). `ContractValue::quote_volume` turns contracts into quote currency for the seed and the stream: contract
value alone when inverse, at the last price when linear. It never uses `volCcy24h`, which drops fractions of a coin on
X-Perps (12.79 contracts of one share read as 5). `volume` still shows OKX's own figure.

Book sizes are OKX's `sz` untouched: contracts on derivatives, linear and inverse, and coins on Spot
(TEAL-1400). They used to be multiplied by `lotSz`, which is the order step and not a contract's value.

An edit refused because its target already ended (51503 on amend-order, 51291 "The bot doesn't
exist or has already stopped" on amend-algos) is `Rejected` with `ErrorCause::OrderGone` when the
edit changed nothing (`gone_code`). It drops "your stop is unchanged" and schedules the amend census,
whose read takes the ended row out of the book (TEALSTREET-NEXT-ENQ, F9N). A join or leg deletion's
51291 is not an edit and keeps its own handling.

`positions_complete` (TEAL-1252): only a full, clean read (risk and every instrument type's `account/positions`) turns it
on. Web takes a missing row on a complete list as a flat side and may treat its trade as closed, so nothing else may.
OKX's `positions` channel sends two kinds of push: `event_update` holds only what changed (a close is `pos` 0), and
`snapshot`, first and then about every 5 s while anything is open, lists everything, in pages (docs, and recorded live
2026-12-27). Clean pushes change rows in place and leave the mark alone. An unreadable push, a lost or renewed private
stream, or a snapshot without a held position ends it, and a read follows within 500 ms (`reread_positions`, TEAL-1258).
A list that misses only named markets (`positions_complete_except`) counts as proven here: a push of such a position keeps
it while the position is open, and its end asks for a new read.
Reads are ordered against position pushes by `positions_heard`, never `revision`, which every order event moves too; a
clean push during a read keeps a list that was already proven. Clearing the mark on every push left it off for up to the
30 s config poll, so a flat account's first entry counted twice in the web app. Spot is left out of the stream-gap rule:
its empty table is proven once and never read again. Pinned by `tests/positions_complete.rs`.

OKX declares `closing_orders_only_close` (TEAL-1409) only at account level 2 or 3, where its docs promise `reduceOnly` in
net mode; in hedge mode a closing order is reduce-only by itself. An unread level, 1 and 4 (portfolio margin) read false, so
a host that reads capabilities once at construction sees false.
