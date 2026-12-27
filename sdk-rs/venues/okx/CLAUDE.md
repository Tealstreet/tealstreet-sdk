# OKX agent notes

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
stream, or a snapshot without a held position ends it, and a read follows within 500 ms. Reads are ordered against
position pushes by `positions_heard`, never `revision`, which every order event moves too. Clearing the mark on every
push left it off for up to the 30 s config poll, so a flat account's first entry counted twice in the web app. Pinned by
`tests/positions_complete.rs`.
