# Writes beside an unconfirmed order

An order or edit whose answer was lost fences its symbol until a fresh order read. New orders that
could open a position, and edits, are refused `notSent` with `ORDER_FENCED` meanwhile. Two writes go
out anyway (TEAL-1409). Earlier plans that say otherwise describe the state before it.

## Cancel-all always goes out

`fence_uncertain_cancel_all` is gone. A cancel-all cannot reach an order that has not arrived yet, so
one sent beside an unconfirmed order never ends as done: it fails with outcome `unknown` and "An earlier
order hasn’t been confirmed and may still be open", even when the exchange answers success. The orders
it did cancel leave the book as usual. One that meets a command without an answer yet waits for it first
(`sdk-rs/README.md`, "A cancel beside other commands on the same orders"). This is the engine's own
answer, so web, scripts, the CLI and
Delegated all get it, as does a nuke's account-wide cancel. The fence stays. Phemex alone still cancels
an order that lands afterwards.

A caller that cancels coin by coin must also ask for coins whose order is listed nowhere. The server
and `cancelAllOrders` add every coin they placed on, and a page adds the coins it still holds. When a page
holds the whole account, that order's coin is unknown: the coins it does know are cancelled, and
`cancelAllOrders` still fails with the same words and outcome.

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
| Bitunix | an order of its TP/SL lists that names the position it closes |
| Phemex | the trigger, not the size, in one-way mode. Its hedge-mode rows do not say reduce-only, so those stops stay held |
| Paradex | `STOP_LOSS_MARKET`, `TAKE_PROFIT_MARKET` |
| Lighter | while the stop waits on the mark price |
| Hyperliquid | a whole-position stop, whose new one is listed before the old one goes. One check decides whether it can move in place |
| Binance, AsterDEX, ApeX, BingX | none: they cancel first |
| BloFin, Bitget | none: their rows call every stop reduce-only without the exchange's word |
| Kraken Spot | none: a spot stop carries no reduce-only flag |

A refused move says the old stop is still active. It adds that a new one can be placed only where the
fence lets a reduce-only order through (`enforcesReduceOnly`).
