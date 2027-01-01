# Bitget agent notes

**Tickers stream by interest once a host names one** (TEAL-943, `src/ticker_interest.rs`,
`SetTickerInterest`). Until then every ticker streams. Contract:
[`docs/plans/callers/ticker-interest.md`](../../../docs/plans/callers/ticker-interest.md).
What differs from Bybit, measured live 2026-12-24:

- Bitget pushes a full row about 9 times a second for every subscribed symbol, quiet or busy:
  0.32 MB a minute each. So `All` never streams every market once a host named one. It streams
  the symbols named beside it and reads the bulk tickers every 2 s instead of 5 s.
- Every frame is a whole row, so a symbol needs no anchor, no fresh snapshot and no repair. A
  socket with no topic stays open on pings alone.
- About 30 messages a second closes a socket (`30006`). Bitget also documents 240 subscription
  requests an hour per connection. That counts messages, not channels, and is not enforced
  today: 301 one-channel subscribes in a minute were all accepted (live 2026-12-24).
- So topic changes go out at most every 3 s, as one difference per socket, and each connection
  has an allowance for ticker messages: 120 at once, refilled at 100 an hour. The last 20 are
  for positions and orders. What has to wait shows its bulk row and counts as old.
- Market `i` streams on socket `i % 3` until a host names an interest. After that a new ticker
  goes on socket `1 + i % 2`, so none shares socket 0 with books and candles; one already
  streaming stays put. A refused ticker topic goes out again with the next change.
- Bulk rows go in through `Store::show_ticker` and never count as fresh. An algo's
  `ReadTicker` and a trailing stop, measured from the last price, read the one-symbol
  endpoint first when nothing streams the symbol, and refuse `notSent` if it has no answer.
- The end of `VENUE_STATE` names the streamed symbols, so a page engine agrees on what is live
  (see the Bybit note).
  A Bitget page built before that list was added rejects the whole section, unlike Bybit's. That is
  safe only while a page and a worker that narrows come from the same build.
- A public engine that names no symbol at all has no reader (the page's candle source, the
  CLI's book recorder): it reads nothing either.

Bitget login-only timestamp-expiry recovery samples a bounded public clock and
re-signs on the current socket at dispatch. See `sdk-rs/venues/bitget/README.md`.

A refused Bitget Classic `modify-order` falls back to cancel-then-place only on 40922 (not a
`live` limit) over a fill the store already holds; every other refusal leaves the order untouched. Every limit amend first checks
the published `buy/sellLimitPriceRatio` band (TEAL-31). See `sdk-rs/venues/bitget/README.md`.

A caller client order ID on one standalone stop-loss or take-profit goes out as its `clientOid`, on
Classic `place-tpsl-order` and UTA `place-strategy-order` alike (TEAL-550). Live 2026-12-13 on UTA:
`unfilled-strategy-orders` and the `strategy-order` topic echo it. The team account is UTA-only, so
Classic rests on Bitget's docs. Trailing stops and brackets still refuse a caller ID. See
`tests/caller_stop_id.rs` and packages/safe-cex/CLIENT_ORDER_IDS.md.

A UTA whole-position TP/SL moves in place through `modify-strategy-order` with no `qty`, like a sized
one (TEAL-1158, live 2026-12-24): the order ID, `clientOid` and trigger source are kept, it still follows
the position, and a refusal (`25590`) leaves it resting. Giving it a size is still cancel and re-place, so
that replacement gets a generated ID, per the client order ID contract.

A classic order row may have no price of its own for a fill, only the order's average (`priceAvg`), rounded to the price
step. It prices an order's first fill only, and every later one is "not known" (TEAL-1453, rule in
packages/safe-cex/src/exchanges/CLAUDE.md). On inverse markets there is a second reason: contracts are worth dollars, so
an average there is not the total in dollars over the size, and no difference of two averages is a price.

A stop may move while another order is unconfirmed only when it can only close (TEAL-1409, `moves_stop_in_place`): a classic
position or partial TP/SL plan that is no leg of an entry, or a UTA stop whose own row says so (`Account::closing`, VENUE_STATE
version 3; older versions still read and keep those stops held).

**A classic entry's stop loss and take profit can be "not known", which is never "none".** The open-orders list names
the ones an entry has. A private message that leaves the fields out says nothing, so such an entry goes into
`Account::presets_unread`, even if it was known to have none: the message may be about one just added elsewhere. Two
messages are no such news: the first one of an entry we placed or moved ourselves without any, and one that tells of a
fill. Neither is excused if it shows a stop loss or take profit. `VENUE_STATE` version 4 tells a page. Its edit, or a
cancel of only one of the two, first reads it from the list, once and 2 s at most. If that proves nothing, the edit is
refused, and of a cancel only that leg stays. Whether Bitget ever leaves them out is not measured: the team account is
UTA-only. See `src/presets.rs`.

**A classic price or size edit is read back (`src/trading/edit_check.rs`).** Bitget documents an attached stop
loss or take profit as kept, and that is not proven. A dropped one is set again or goes on the position, and the trader is
told. A page engine sees no messages, so it tells a stop the trader removed by the rows its source sent
(`framed_stops_shown`). See README.md.
