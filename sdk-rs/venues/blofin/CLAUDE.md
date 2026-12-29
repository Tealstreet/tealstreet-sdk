# BloFin agent notes

`Options.broker_id` (TEAL-634, `extra.blofinBrokerId` through the registry) is the account's
affiliate BrokerID. It replaces `BROKER` in the payload `brokerId` only, under the same
`broker_attribution` gate, and only when it is 1-32 ASCII alphanumerics (`payload_broker`).
`minted()` keeps `BROKER` as every account's client order ID prefix, and the merge guard
reads that prefix, so never derive the prefix from `broker_id`. Pinned by
`tests/trading.rs` and `registry/tests/blofin_broker_override.rs`.

A caller client order ID on one standalone stop-loss or take-profit goes out as its `order-tpsl`
`clientOrderId` (TEAL-550, live 2026-12-13: `orders-tpsl-pending` and the `orders-algo` channel echo
it). A full leg that would merge with the held opposite full leg is refused `NotSent` when either carries a
caller ID (not a `BROKER` mint): the merged TP/SL order has one ID, which would tag the other leg or drop
the caller's. So the TS wrapper mints a stop's ID as `ts` + 30 alphanumerics, never broker-prefixed, and
offers none for a whole-position stop, which must stay free to merge. Brackets still refuse a caller ID. See
`tests/caller_stop_id.rs` and packages/safe-cex/CLIENT_ORDER_IDS.md.

The tickers channel writes `last` as last, mark and index, and records all three as observed on every
row (`observe_ticker_fields`). Without that, a flat but live price aged past `FRESH_TICKER_MS` and
the protective-edit guard refused the edit for want of a fresh price (the #4220 pattern).

Only `books` writes the order book; `books5` only moves the open candle (TEAL-1384, live 2026-12-29). BloFin can stop
sending `books5` for minutes while `books` goes on, and a level it left would stay until `books` touched that price.
Never trim the book by the last trade: in 21 of 33 REST reads the real best bid was above it or the best ask below it,
and `books` does not send a trimmed level again until it changes. After a gap, or
once the book is crossed, it is published empty until the new snapshot, asked for at most every 5 s.

An accepted amend-tpsl is read back from `orders-tpsl-pending`; a tpsl order missing there after
the re-reads is read once from `orders-tpsl-history` (Sentry F97). Triggered (`effective`) with the
edit is proven; `canceled`/`order_failed` reads "no longer open"; still missing keeps "is not listed".
BloFin's docs show amend-tpsl returning the same `tpslId`, so the read keeps the planned id.

A limit move that races a fill is acked code 0, then failed on the orders channel (`amendResult` -1);
order-detail reads `filled` at the old price (live 2026-12-16, Sentry ETG). That read ends the edit as
"filled before BloFin applied the edit" only when the edited price/size alone differs and every
protection field reads as stored, and never for a leg edit (it reads its entry). See README.

BloFin sizes whole-position protection `-1`. Every row, TP/SL and trigger alike, lists it at amount 0, the
amount it is placed with (TEAL-939); web knows a whole stop by that. `remaining_native` still carries the `-1`.

`positions_complete` (TEAL-1252): only a full, clean `account/positions` read turns it on. Web takes a missing row on
a complete list as a flat side and may treat its trade as closed, so nothing else may. A stream push keeps it on, or
ends it: a row it cannot place, or a held position left out, which waits for a read. Live 2026-12-27, all 30 pushes
held the whole list (three positions, two coins, one reconnect) and repeated it about every 2 s while anything was
open, closed rows simply gone; BloFin documents that only for the first push. With the account's `multiPosition`
switch on, one message may hold one of several positions, so there a push always ends it. A lost or renewed private
stream ends it, and a read asked for before that fills the table but proves nothing. Ending it on every push made a
flat account's first entry count twice in the web app and put its stop at half the distance. A list that misses only
named markets (`positions_complete_except`, TEAL-1258) counts as proven here: a push that repeats those positions
keeps the names, one that drops or adds such a position ends the proof and asks for a read. Only a read ever sets the
names. Pinned by `tests/positions_complete.rs`.

BloFin refuses some orders by cancelling them within seconds of `live`. An unfilled cancel the user
did not ask for is `order.rejected`, under the ID the placement returned (`tpslId` for TP/SL, not the
per-leg store ID). See `sdk-rs/README.md` "Orders decided after the placement answer" (TEAL-1184).

**The first balance is a REST read's (TEAL-1133).** A `positions` push carries the margin in use and PnL, an
`account` push the equity; neither alone is a balance. Until `loaded.balance`, both leave it alone and do not
bump `balance_revision`, so the read still out is not discarded.
