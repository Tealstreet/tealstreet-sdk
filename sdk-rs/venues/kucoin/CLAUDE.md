# KuCoin agent notes

KuCoin Classic Futures has no order modify. A limit amend, including a bracketed entry,
reads the contract's live `buyLimit`/`sellLimit` before its cancel and refuses `NotSent` past
it or when it cannot be read. The edge moves with mark, so a refusal after the cancel still says
the order was cancelled (TEAL-242). See `sdk-rs/venues/kucoin/README.md` "Futures limit amends".

KuCoin accepts a reduce-only market order larger than the position, then cancels it unfilled with
no reason; so do a reduce-only limit and a crossing post-only order. An order's first private event
decides it, matched by client order ID (TEAL-1092, TEAL-1184). See the README's "Orders KuCoin
cancels instead of refusing".

A fired stop larger than what is left of the position is cancelled too, and the position stays open (TEAL-1543). A
stop for the whole position therefore goes out as `closeOrder` without a size (`mark_whole`, shared rule in
`engine/src/whole_stop.rs`). In one-way mode `src/trading/side_stop.rs` cancels our own one whose position is gone.
An edit of a stop that can only close places the new one first and cancels the old one afterwards (`Run::first` in
`src/trading/protective.rs`).
A market entry that opens a position sends its stop and take profit as `closeOrder` orders before itself, or after its
fill when it turns a position around (`src/trading/entry_stops.rs`); every other entry keeps `st-orders`. If its side is flat
in a later list, the entry is read before those two are cancelled: only one that ended unfilled takes them along. KuCoin hides the
legs of a resting `st-orders` entry, so an edit of one we did not place is refused (TEAL-1560).
See the README's "Stops and take profits for the whole position".

Our own sized stops that became larger than the position are made smaller (`src/trading/fit_stops.rs`, capability
`resizes_oversized_stops`): new one first, then the old one is cancelled. The client ID prefix `ts-` marks them, so a new way
to place a sized stop must carry it. See the README's "Stops that became larger than the position".

Futures 24h volume comes only from the snapshot channel: `volume` in coins, `turnover` in USDT (TEAL-1397, live
2026-12-30). `allTickers` has none, and its `size` is one trade, so both start at 0. Never seed them from
`contracts/active`: its `volumeOf24h` and `turnoverOf24h` are twice what the stream and the candles show.

KuCoin Futures declares `closing_orders_only_close` (TEAL-1409): its docs reject or cancel a reduce-only order that would
grow a position. It does not declare `enforces_reduce_only`, since a bracket's legs carry no flag of their own.
