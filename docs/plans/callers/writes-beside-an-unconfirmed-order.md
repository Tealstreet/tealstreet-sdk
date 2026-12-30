# Writes beside an unconfirmed order

An order or edit whose answer was lost fences its symbol until a fresh order read. New orders that
could open a position, and edits, are refused `notSent` with `ORDER_FENCED` meanwhile. Two writes go
out anyway (TEAL-1409). Earlier plans that say otherwise describe the state before it.

## Cancel-all always goes out

`fence_uncertain_cancel_all` is gone. A cancel-all cannot reach an order that has not arrived yet, so
the engine adds a warning (`order.partially_filled`, which every host shows) that the unconfirmed order
may still be open. The fence stays. Phemex alone still cancels an order that lands afterwards.

## A stop that only closes may move

The engine lets an edit through when all of this holds:

- the order is an open, unfilled stop or take profit of its own, not a leg of an entry;
- the exchange itself says it is reduce-only, on a market that is not spot. OKX ignores that flag in
  hedge mode, so there the row must name the position side it closes;
- its size does not grow;
- it is known to be another order than every unconfirmed one. When a write is admitted, the engine
  lists the stops already open then, without the one that write edits (`Mark::apart` in
  `sdk-rs/engine/src/order_locks.rs`). A stop that is not listed may be the unconfirmed order. A
  write that places a whole-position stop lists none, because it may change the one already there;
- the venue declares the edit in place (`Venue::moves_stop_in_place`). An edit that cancels first
  could lose the stop with its answer.

A move that loses its own answer fences the symbol again and is off the list. A page engine hands the
list on with its hold ([`RUST_FRAME_FED_READ_COVER.md`](../RUST_FRAME_FED_READ_COVER.md)).

| Venue | Moves while fenced |
| --- | --- |
| Bybit | all but a Partial position stop, which may fall back to cancel-then-place |
| OKX, Kraken Futures, Crypto.com | stops and take profits |
| Bitunix | a TP/SL order that names the position it closes |
| Phemex | the trigger, not the size |
| Paradex | `STOP_LOSS_MARKET`, `TAKE_PROFIT_MARKET` |
| Lighter | while the stop waits on the mark price |
| Hyperliquid | a whole-position stop, whose new one is listed before the old one goes |
| Binance, AsterDEX, ApeX, BingX | none: they cancel first |
| BloFin, Bitget | none: their rows call every stop reduce-only without the exchange's word |
| Kraken Spot | none: a spot stop carries no reduce-only flag |

A refused move says the old stop is still active. It adds that a new one can be placed only where the
fence lets a reduce-only order through (`enforcesReduceOnly`).
