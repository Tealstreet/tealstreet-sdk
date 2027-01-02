# Bitunix futures

## A later fill waits for its trade (TEAL-1453)

The order stream states only an order's filled total and its average, and Bitunix cuts that average off at the
market's price step (all 12 orders with fills at several prices that were compared with their fills, 2026-12-31).
So the average is within a step of an order's first fill, which is announced at once, but says nothing reliable
about a later one: the error grows with the order's size over the fill's. `src/settle.rs` holds later fills back
and looks up their trades with [`get_history_trades`](https://www.bitunix.com/api-docs/futures/trade/get_history_trades.html).

- One look-up answers for every fill that waits: by `orderId` for one order, else from the oldest order's
  creation on. It goes out half a second after a fill, never two at once and never within 2 s of the last one.
  Its pages are a quarter of a second apart (Bitunix allows 10 requests a second).
- An order's trades are announced once they add up to exactly the last total the stream stated, each once with
  its own ID and price. Until then none is: an earlier trade may be missing from the list, and a later one must
  not take its place. The IDs announced are remembered per order.
- 30 s after a fill, at the next answer, its order's listed trades are announced anyway, and only what they lack goes
  without a price ("not known"); after 15 minutes if Bitunix can't be asked. No average or order price ever stands
  in for it, and a trade listed after that is not announced again.
- The order's own row shows the new total at once. Only the fill event waits.

What the live API does (2026-12-31, 2,572 trades of one account, read and with one small order):

- A trade is listed within 0.2 s of its order's answer. Quantities are in coins, as in the stream.
- `ctime` is cut to whole seconds, so a trade can read older than its order. Trade IDs are random. **The list has
  no fixed order within a second:** the same three trades came back in another order with and without `orderId`.
  So trades of one second are taken in the order an order works through the book: a buy's prices only rise, a
  sell's only fall, and what then rests fills at its limit (all 23 resting orders in parts had one price).
- An order that takes several prices at once is one stream event with the whole total, so it is a first fill.
  Later fills are mostly those of a resting order.

## Position TP/SL acknowledgements (TEAL-808)

The full-position place and modify endpoints can accept a write with code zero
and explicit null order and client IDs. The serial command retains that
acceptance while it reads pending TP/SL once on Primary with a five-second
timeout. A unique match must prove the full-position identity, closing side
and exact submitted triggers. The [pending TP/SL list](https://www.bitunix.com/api-docs/futures/tp_sl/get_pending_tp_sl_order.html)
does not document a type or side. A typeless row therefore needs a fresh
private `POSITION_TPSL` update for the same ID with matching side and triggers.
When a position holds only a stop on the mark price, that push leaves out
`slStopType` (captured live 2026-12-24, long and short, hedge and one-way,
TEAL-1144). A stop on the last price, a take profit and a two-leg order all state
theirs. So a lone stop's missing field reads as the mark price and nothing else:
the push must still match the price, and the list row must state the mark price
itself. A push that names another type, or leaves it out for a stop sent on the
last price, is a mismatch.
A row already matching before the write or overlapping writes on the same
position cannot prove a change. An amend also
requires the same trusted native ID as the original stop. A successful read
updates the baseline before the command completes. Missing, ambiguous
or unreadable evidence leaves the command Unknown. The read never resends the
write.

## Every TP/SL closes (TEAL-1145)

The TP/SL list is asked for by position and never says reduce-only, so every row on it, whole or
sized, is listed reduce-only. Sized rows used to be listed without it. The max-loss rule then read a
long's own stop as a resting short entry with no readable stop, and told the trader to cancel it.

## Two-leg TP/SL after a reload (TEAL-972)

The pending TP/SL list gives no type, and no other documented read does. A position TP/SL with
both legs and a sized one that an edit gave a second leg list the same fields (both captured live
2026-12-23). Listing the first as sized made Auto SL replace the trader's stop and lose the take
profit, so an untyped row with both legs at one size is listed whole (amount 0, reduce-only) unless
something proves it sized:

- a push typed `TPSL` (a push typed `POSITION_TPSL`, or our own whole placement, proves it whole);
- unequal leg sizes, or a leg that executes as a limit;
- another order on that position proven whole, since a position holds only one position TP/SL;
- the position's fills. The list keeps the size the position had when the TP/SL was placed; adds,
  partial closes and edits leave it. When the row's size is not the position's size now, one
  `/trade/get_history_trades?positionId=` read rebuilds every size it has had. A row at none of
  them is sized, but only once a second read, made after a newer list, says the same: the position
  and its fills can both be one add behind the list.

The fills prove nothing when they do not add up to the position now or the read fails (both backed
off and retried), or when the position has over 100 of them. That `positionId`
filters is confirmed on one account; unfiltered fills would rarely add up to the position.
`NativeOrder.untyped_size` marks a row not yet proven either way, and it never enters
`full_position_ids`. An edited sized TP/SL whose size the position once had stays unproven until a
typed push.

A position can list several unproven rows. At most one is its own TP/SL, so only the largest is
listed whole; of equal sizes, the older, which the list gives last (both live captures were newest
first). That is a guess: a partial TP/SL larger or older than the position's own is listed whole
in its place until a typed push. No write relies on it.

`/tpsl/position/modify_order` names no order: live on 2026-12-23, an edit meant for a partial TP/SL
moved the trader's whole stop. So every unproven row is edited through `/tpsl/modify_order`, with
its own ID and listed size. In the same capture that changed exactly the order named, and its push
gave the type. A whole one placed at half the position's later size was edited that way and then
triggered: it closed the entire position (one observation).

A new whole stop or take profit placed alone would copy the other leg from an unproven order, so it
is refused NotSent. Placing both legs together copies nothing and is sent. Moving one of the
order's legs brings the typed push that settles it.

## TP/SL cancel confirmation (TEAL-919)

`/tpsl/cancel_order` answers code zero with `{"orderId":"…","clientId":null}`
(captured live). The [cancel docs](https://www.bitunix.com/api-docs/futures/tp_sl/cancel_tp_sl_order.html)
say a successful reply does not mean the cancel succeeded. A receipt for the
exact target ID, with `clientId` null or absent and no other field, is held
open in the engine (`Cx::http_pending_cancel`). The command then reads
[TP/SL history](https://www.bitunix.com/api-docs/futures/tp_sl/get_history_tp_sl_order.html)
for the symbol (`limit=100`) on Primary, with a five-second timeout. The
cancel is Applied only when exactly one row has that ID and symbol and status
`CANCELED`, or `SYSTEM_CANCELED` (Bitunix ended it itself, for example with its
position) when the command places nothing afterwards. History can list the order
late: live on 2026-12-23 one first read in about forty did not have it yet. So any
other answer is read again, at most three times and 500 ms apart. After that,
absence, any other status, duplicates or an unreadable reply leave it Unknown, as
a lost read does at once. Any other receipt stays Unknown without a read. The reads
never resend the cancel. Ordinary order history never lists TP/SL IDs, so it cannot
serve as this proof.

A `20007` (order not found) answer to a cancel that places nothing afterwards means the
order ended (TEAL-1147), but not how: it covers a fill too. It must be the whole reply,
under a 2xx status, to a cancel of one native order, or that order's only failure row.
A plain cancel then ends as the order's own row says (TEAL-1262, `src/gone_order.rs`):
`get_order_detail`, or TP/SL history for a TP/SL order, where only a cancelled status proves
anything. See "A cancel that finds its order already gone" in `sdk-rs/README.md`.
Listed rows keep their status until the order read that follows. Before a placement, and as the whole reply for
several orders, `20007` stays refused.

An entry that just filled can show its attached legs as cancelled until the next read:
Bitunix has moved them onto the position, but the cancel only knows the entry is gone. A leg
named in such a cancel ends Unknown, since it may now rest on the position. It counts as cancelled only
when the entry's row says cancelled with a `tradeQty` of zero.

Bitunix also answers _success_ to cancelling an order that had filled (live, 2026-12-24). That reply
is not covered here: a plain cancel still reports it as cancelled.

## Cancelling one leg of a TP/SL (TEAL-1104)

One order holds both legs, and `/tpsl/cancel_order` ends both. Cancelling one leg used
to cancel the order and then place the other leg again, so a late history read lost the stop. Now
one leg is removed by an edit that names only the leg that stays, and the stop never leaves the
venue. Live on 2026-12-23, both directions and both kinds:

- a whole TP/SL uses `/tpsl/position/modify_order` with its position. It answers null IDs. An
  edit by order ID also works, but then the order lists like a sized one after a reload;
- a sized TP/SL uses `/tpsl/modify_order` with its order ID, and the size, type and limit price
  of the leg that stays. Without a size Bitunix refuses it (30006).

The removal is Applied only when the pending list shows that exact order with the kept leg priced
and the other leg's price null, or when the order's own cancellation was proven meanwhile. It is
read with the same limits as above, and an order missing from the list proves nothing. An Unknown
removal says which leg the request kept. The edit restates the kept price, so it is refused
NotSent while another change to the order, or a new whole TP/SL on the position, is still in flight.

The only unproven order on a position (above) goes to the position endpoint too. If it was a sized
one after all, that changes nothing and the removal ends Unknown with both legs in place. With two
unproven orders on a position, each is named by its ID and listed size, so only it changes.

A `20007` answer to that edit stays refused: the whole order is gone, the kept leg with it.

## Cancelling a dropped row (TEAL-289)

A row that a snapshot dropped while it was open (`Store::lost_order`, after a reconnect
or a page engine's later source snapshot) is cancelled from that kept copy in
`CancelOrders` (AGT-394, TEAL-289). It is sent through `/trade/cancel_orders` with the
copy's own symbol. Only a placed plain limit or market copy is routed this way, because
its row id is its native id; a placement still creating has only a placeholder id. A TP/SL
copy asked for on its own (a position TP/SL, or an attached leg without its entry) is still
refused NotSent. Bitunix keeps both legs under one native order, and naming the leg that stays needs
metadata that the copy doesn't have (AGT-71).

Bitunix carries an entry's attached legs under the entry's native order, so the one
native cancel covers the whole tree. Besides the entry's listed rows and kept copy, the
cancel carries each kept attached leg as covered: never sent, never counted as an answer
row, ended or kept with its entry. A kept leg qualifies only by its derived identity:
`{entry}__tp`/`{entry}__sl`, of that leg's kind, reduce-only, on the entry's symbol. A leg
asked for together with its entry rides the entry's cancel, so the leg is never sent a
second time. Asked for alone, a kept leg is still refused, as above.

An accepted cancel ends every covered row and copy, including rows a private CREATE
restored before the reply; a Closed row and its fill stay. A `20007` (order
not found) ends every covered copy. When nothing is placed afterwards the cancel
ends as the order's own row says, as it does for a listed row. It must be that target's only failure row in a
well-formed reply, or the whole reply to a cancel of one native order; rows it covers are
left to the next order read, as listed rows are. A malformed reply, or one that also accepts
or fails the same target, proves nothing about it, nor does one with a failure row that
carries no order id. A success echo such a reply can't vouch for reports the target and the
legs it covers Unknown, never Applied or Rejected. An Unknown answer keeps
them all and is never resent. Rowless copies are never marked Canceling, so there is nothing to
restore afterwards. An id with no row and no routable copy is refused NotSent and never
guessed onto a symbol. While the store's orders are unloaded the message says "Open
orders are still loading"; otherwise it says "isn’t among your open orders". Bitunix
does not answer `CancelOrdersWithSymbols`, so the engine refuses it before it reaches
the venue.

## No causal open-orders read (TEAL-1006)

`refreshes_orders` stays false. [`get_pending_orders`](https://www.bitunix.com/api-docs/futures/trade/get_pending_orders.html)
and [`get_pending_tp_sl_order`](https://www.bitunix.com/api-docs/futures/tp_sl/get_pending_tp_sl_order.html)
return at most 100 rows and page only by `skip`. The TP/SL list has no cursor, total or stated
order, so nothing shows that it held still between two pages, and one symbol can hold more than
100 orders. Such an account would never get a cover, and an uncertain-order hold would then last
until a reload. Both lists default to 10 rows, and the account polls send no `limit`; only `CoverFilledPart` asks for 100.

## A stop for the filled part (TEAL-1292)

An entry's attached stop is listed only once the entry has ended (live 2026-12-24), so the filled part of a resting one
has none. `CoverFilledPart { id }` reads positions, orders and TP/SL, then places one sized TP/SL with the attached
stop's price, trigger source and execution price, for what no stop at least as near covers yet. It is confirmed from the
pending list, asked ten times at most, 500 ms apart. When it is due and who sends it is the same as in the Hyperliquid
README, "While the entry still rests".

- **Not tested live:** 20 small orders on 2026-12-31 filled whole or not at all, never in part.
- The rules for a stop that was refused, lost or cancelled, and for one too many, are the shared ones (Hyperliquid README, same
  section). A stop of ours that is gone is looked up in the TP/SL history, at most once a minute per entry.
- After one that fired, a price older than 5 s is read again from `/market/tickers` (TEAL-1630). Unusable answers are
  asked for three times, then the price counts as unknown; a call that fails outright ends the command, which is asked again.
- Once the entry has ended, whole or cancelled in part, and its own stop is listed for the filled size, ours is cancelled.
- These reads ask both lists for 100 rows, the most Bitunix gives. A full page proves nothing about what it leaves out: an
  entry missing from it has not ended, and a lost stop missing from it may still be open.
- **Known limit:** Bitunix takes no client ID on a TP/SL order, so ours are known by order ID and only while this client
  runs. After a reload, or when the answer naming one was lost, a listed one still counts as cover, but one the trader
  cancelled can be placed again, and one whose entry ended meanwhile stays beside Bitunix's own. Both only reduce the position.
