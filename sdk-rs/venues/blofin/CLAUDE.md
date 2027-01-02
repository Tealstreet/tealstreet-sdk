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

BloFin sends no quote volume (TEAL-1397, live 2026-12-30): `vol24h` counts contracts and `volCurrency24h` coins, in REST
and on the stream alike. `Tick::quote_volume` is coins at the last price, right because only linear markets are listed.

The open candle's close is held between the best bid and ask on every candle and quote message (TEAL-1401,
`src/candles.rs`, live 2026-12-30). BloFin's own close lags the market, so holding it on quotes alone made the price jump
back once a second. Always clamp from BloFin's own candle, never the shown one, and widen its high and low only by the
close shown now. The quote is the newest by BloFin's `ts` of `books5` and `books` (`books5` arrives about 60 ms later),
and counts for 1 s: neither stream paused longer than 690 ms. A finished bar comes as its own message with `confirm`
`"1"`, before the next bar's first one and up to 9 s late (18 of 18), and is shown as sent. Weekly bars start on Monday,
so test whether a time is inside the bar, never round it down. Pinned by `tests/candle_close.rs`.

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

**USDT and USDC are two separate accounts (TEAL-1380, `src/account/balance.rs`).** `asset/balances` is read for
`futures` and for `usdc_contract`, and both `account` and `usdc-account` are followed. The code before read only the
first, so an account holding USDC showed 0. Rules that are easy to break:

- **A frame or read replaces only its own account's part.** Margin in use and PnL are split by the position's margin
  coin (`Margin`, from `instId`). The account total is the sum, USDC at $1. Each part is also a `currency_balances`
  row, as on Phemex, because an order can only spend its own account.
- **A unified account has one account, counted once.** `account/config` `accountLevel` 1, 2 or 3 is unified: the USDC
  account is not read, its stream is ignored and no currency rows are listed. The level is read before every USDC
  read, and an unreadable or unknown one is never guessed: once known, the last level and balance stay.
- **An unread USDC account is not zero.** The first balance waits for it. Once read, it keeps its last value through
  failed reads and is asked again at the next poll. Never read, it stops holding back the rest after three misses, or
  at once on a refusal (152404, 150010, a key code or HTTP 401/403). A miss of the account level counts the same. The
  `futures` read then stands alone, which is right for a normal account (its USDT) and a unified one (everything);
  USDC is never added, and its row is NaN, "no reading", so hosts hold back USDC markets alone. While the level is
  unknown, the futures part carries the margin of non-USDC positions only. A later read corrects all of it.
- It is polled every 30 s, not 10 s: BloFin limits requests by IP address, which hosted accounts share, and the stream
  keeps it current.

From BloFin's docs; the USDC read has not been checked on a live account. A unified account's futures rows are still
added at face value, so a coin such as BTC held there is not priced. Pinned by `tests/usdc_account.rs`.

**The first balance is a REST read's (TEAL-1133).** A `positions` push carries the margin in use and PnL, an
`account` or `usdc-account` push the equity; neither alone is a balance. Until an account's own read lands, its
pushes leave it alone and do not make that read stale.

**A partly filled entry has no stop, and cancelling it drops the one it was placed with (TEAL-1292).** A cancel
places a separate reduce-only stop for the filled part and is sent only once `orders-tpsl-pending` shows it. The
decisions and texts are the engine's `cover` module, shared with Hyperliquid: change them there, never here
(`trading/cover.rs` has only BloFin's reads and writes). Test suites that cancel a limit answer its `orders-pending?instId=`
read through `support::take`. README "Cancelling a partly filled entry". `CoverFilledPart` places it while the entry
rests, and an attached leg's edit places it before the entry is cancelled and placed again; one the trader cancelled is never put
back, and one that fired but left the part open is placed once more, only while the price is ahead of it.

A stop may move while another order is unconfirmed only on BloFin's own word that it closes (TEAL-1409, `moves_stop_in_place`):
the side its row names, or `reduceOnly` in net mode. BloFin ignores that flag in hedge mode. VENUE_STATE version 2 carries
the flag; version 1 still reads, with every flag false, so those stops stay held.

**More than one command can be under way (TEAL-1372).** What closes or cancels passes a write without an answer
(`engine/src/beside.rs`), so find a job in `Trading::jobs` by its command or Plan, never by position. The legs of one
whole-position order wait for each other. README "A write without an answer".

BloFin declares `closing_orders_only_close` (TEAL-1409) only in hedge mode, where it is proven live; one-way mode is not, so
it stays `false` there. It changes with the account's mode: read it from `capabilities()`, never keep a copy.
