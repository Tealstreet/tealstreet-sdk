# Writes beside an unconfirmed order

An order or edit whose answer was lost fences its symbol until a fresh order read. New orders that
could open a position, and edits, are refused `notSent` with `ORDER_FENCED` meanwhile. Cancel-all
and a stop's move go out anyway, and a close or a stop does after a fresh position read. Earlier plans that say otherwise describe the state before it.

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

### A cancel by id asks instead

Cancelling listed orders by id cannot say anything about an order in no list. Such a caller cancels first,
then asks `fetchUnconfirmedOrders`, which cancels nothing:

- `{ kind: 'coins', coins: [{ symbol, side? }] }`: every coin with a placement or edit that is still without
  an answer, or whose answer was lost and that no fresh order read has settled. `side` is there only where
  all of the coin's unconfirmed orders are known to have it; an entry with its own stop or take profit names none.
- `{ kind: 'account' }`: there is one, on a coin nobody knows.
- `{ kind: 'cannotTell' }`: proves nothing. An engine, worker or server from before this answers so (a server
  refuses the method by name), and so does every venue that does not track lost answers
  (`fence_uncertain_placements` is false).

A page that sends its own manual orders asks two engines, since its worker or server sends the account's chases and
TWAPs: `account` from either wins. Where one cannot tell (it refuses, or gives no answer within 5 s) and the other knows of a
coin, the answer is `account`: something is not confirmed, and nobody knows how much more. It is `cannotTell` only when
neither knows of any. Otherwise it is the coins of both, a side only where they agree. After a reload it waits for
the page engine, which first takes over what earlier ones left unanswered. The server answers within the account's read
permits, refusing past them, which reads as `cannotTell`.

**It lists what the engine's own cancel-all is unsure of, from the same record.** Besides writes without an
answer, that is a coin with an accepted order that has no row yet, and a coin whose cancel-all ended `Unknown`.
The first goes once the exchange shows the order, says it ended, or answers a newer complete order list; the
second once such a list arrives. Both come without a side. A cancel-all that ends `Unknown` stays `Unknown`
whatever this answer says: an empty list never overrules it.

**The answer covers one page and its worker or server, not other open tabs.** Each tab's engine knows only the orders it
sent. Never show an empty answer as "nothing unconfirmed anywhere".

It is a new method and adds no field to a frame or to the capability record, so a released client never sees it.
`mayHoldUnconfirmedOrder` in `packages/safe-cex/src/unconfirmedOrders.ts` compares an answer with a cancel's coins and side.

## A stop that only closes may move

The engine lets an edit through when all of this holds:

- the order is an open, unfilled stop or take profit of its own, not a leg of an entry;
- the exchange itself says it is reduce-only, on a market that is not spot. OKX, BloFin and Bitget's
  unified account ignore that flag in hedge mode, so there the row must name the position side it closes;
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
| BloFin | a TP/SL order that names the side it closes, or in one-way mode carries BloFin's own `reduceOnly` |
| Bitget | classic position and partial TP/SL plans, which only close; on a unified account a stop whose row names the side it closes, or says reduce-only in one-way mode |
| Kraken Spot | none: a spot stop carries no reduce-only flag |

A refused move says the old stop is still active. It adds that a new one can be placed only where the
fence lets a reduce-only order through (`enforcesReduceOnly`, `closingOrdersOnlyClose` or `closingStopsOnlyClose`).

## A new order that only closes may go

A new reduce-only order passes the fence where the venue keeps it from opening. `enforcesReduceOnly` says so
of every order shape. `closingOrdersOnlyClose` says so of a plain market, limit, stop-loss or take-profit
order only: KuCoin Futures, Backpack, OKX swaps and futures once the account level is read as futures or
multi-currency margin, Binance Portfolio Margin, and AsterDEX on API V3. A trailing stop, a `conditional` order
and an entry with legs stay held there. Each `true` cites the exchange's documentation or a live check in every
position mode beside it. Binance USD-M and COIN-M and AsterDEX V1 were not checked, so they keep the hold.

`closingStopsOnlyClose` says it of a plain stop-loss or take-profit only: Phemex, whose stops all carry
`closeOnTrigger`, and ApeX. Their market and limit closes follow the next section. So does the stop itself, for its
size only: the read comes first and cuts it, because some exchanges refuse a stop larger than its position (Phemex in
hedge mode, live check 2027-01-02) and the trader would have none. Where the read fails or cannot tell, the stop goes
out as the trader asked.

`closingSizedStopsOnlyClose` says it only of one that names its size: Bitunix, which ties it to the position's ID
and refuses it without that position or above its size. One of amount 0, for the whole position, still
needs a read that shows the position open, so a refused move does not offer a second stop.

A stop or take profit that stays held says so by name, "Your stop wasn’t placed, because an earlier BTCUSDT
order is still being confirmed. Check your open orders, then try again." On Spot it adds that the earlier order
may use the same coins. The outcome stays `notSent` with `ORDER_FENCED`; read those, never the words.

## A close or a stop goes out after a fresh position read

Where the exchange itself keeps a reduce-only order from opening, such an order was never held. Everywhere else
the engine asks one question before it lets one by: what is open now (`sdk-rs/engine/src/close_read.rs`).

- `placeOrders` sends. On `ORDER_FENCED`, for orders that all only reduce, it reads positions, hands the answer to its
  own engine (`positionsRead`) and sends once more. Closes that wait together share the read.
- The read counts for 2 s from when it was asked for, and only when no order on that coin went out, was answered or
  turned unknown after that. A coin in `skipped` is unknown, never flat.
- The engine cuts each order to what the read left open on the side it closes. The market and limit orders of one
  command share that size; a stop keeps the whole of it. Nothing open: nothing is sent, and the answer says so.
- **A stop or a limit close is never cut while an unconfirmed entry may still fill:** it would stay too small once the
  position grows. It is refused like an opening. One for no more than is open, or for the whole position, goes out.
  A stop order that is not reduce-only is such an entry.
  Flat says nothing while an unconfirmed entry may still fill: the order is refused like an opening then, a stop too.
  Where `closingStopsOnlyClose` is true a stop goes out as asked in both cases, once the host has tried the read;
  `closingSizedStopsOnlyClose` allows the same for a stop that names its size.
- A tried read lets such a stop out for 2.5 s from when it was asked for, or 5 s where nothing usable came back. A host
  reports a failed or late read too (`positionsRead` with nothing in it), or the stop would stay refused.
- The engine numbers reads and writes, so a page clock that stands still cannot make an old read look new.
- **On a server** the account reads and sends again by itself. A held order goes out even if its client has left; its right to trade
  is checked again. If it does not go out, the account's clients hear why (`close.after_leave`), or the next one that joins does, as
  long as the server still runs the account: an account that ends first takes the notice with it.
  After two failed reads a position's first stop goes out with the size the trader gave it, never cut to what was last listed.
  One per coin and side: another stop held beside it is refused with its reason.
- **"Close anyway" approves one command:** `command(..., { anyway: true })` names it to the engine (`closesAnyway`) right before it goes
  in, and the engine uses that up on it. Any other close beside it is judged as usual. Of several open offers for one coin and side,
  one goes out: a second press of the same close gives its answer, any other close is refused. A later offer waits until the position list shows a change or a read was asked for after it.
- What a close says about its size (`close.reduced`, `close.position_may_grow`) is told when it goes out, never for one refused first.
- **Held means refused, not queued.** The caller gets `ORDER_FENCED` and nothing is sent later by itself.
- A close is compared with what was listed at its press, whether or not a read was there then. Pressed while no position
  was listed, a market or limit close is refused ("Your position wasn’t loaded yet") where one coin and side can hold a
  cross and an isolated position at once (`Venue::holds_both_margin_modes`: OKX, BloFin, Crypto.com). Elsewhere it goes
  out, and a stop goes out everywhere. The orders of one command go out or stay together.
- The engine remembers the margin mode of the position a held close was meant for. When the read names another one
  (`marginType`), that position took the first one's place, and the close is refused again. So are two closes on one
  side that were held while different positions were listed, until the next one is pressed.
- **A close waits when the unconfirmed order may be a close too**, that is, any market, limit or conditional order on the same
  side, or one nobody knows the side of. The read cannot say whether that one still fills. It goes out once an order
  read ends the hold. A stop that is unconfirmed closes nothing yet, so it holds no close back.
- An unconfirmed opening may still fill after the close went out and add to the position.
- Orders that can open stay held, and so does everything on Spot, which has no position read, and on inverse markets,
  whose orders are sized from the position's value: the read's answer carries only coins.
