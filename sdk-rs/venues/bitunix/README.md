# Bitunix futures

## Position TP/SL acknowledgements (TEAL-808)

The full-position place and modify endpoints can accept a write with code zero
and explicit null order and client IDs. The serial command retains that
acceptance while it reads pending TP/SL once on Primary with a five-second
timeout. A unique match must prove the full-position identity, closing side
and exact submitted triggers. The [pending TP/SL list](https://www.bitunix.com/api-docs/futures/tp_sl/get_pending_tp_sl_order.html)
does not document a type or side. A typeless row therefore needs a fresh
private `POSITION_TPSL` update for the same ID with matching side and triggers.
A row already matching before the write or overlapping writes on the same
position cannot prove a change. An amend also
requires the same trusted native ID as the original stop. A successful read
updates the baseline before the command completes. Missing, ambiguous
or unreadable evidence leaves the command Unknown. The read never resends the
write.

## TP/SL cancel confirmation (TEAL-919)

`/tpsl/cancel_order` answers code zero with `{"orderId":"…","clientId":null}`
(captured live). The [cancel docs](https://www.bitunix.com/api-docs/futures/tp_sl/cancel_tp_sl_order.html)
say a successful reply does not mean the cancel succeeded. A receipt for the
exact target ID, with `clientId` null or absent and no other field, is held
open in the engine (`Cx::http_pending_cancel`). The command then reads
[TP/SL history](https://www.bitunix.com/api-docs/futures/tp_sl/get_history_tp_sl_order.html)
once for the symbol (`limit=100`) on Primary, with a five-second timeout. The
cancel is Applied only when exactly one row has that ID and symbol and status
`CANCELED`. Absence, any other status, duplicates or an unreadable or lost
read leave it Unknown. A kept sibling leg is placed only after that proof. Any
other receipt stays Unknown without a read. The read never resends the cancel.
Ordinary order history never lists TP/SL IDs, so it cannot serve as this proof.

## Cancelling a dropped row (TEAL-289)

A row that a snapshot dropped while it was open (`Store::lost_order`, after a reconnect
or a page engine's later source snapshot) is cancelled from that kept copy in
`CancelOrders` (AGT-394, TEAL-289). It is sent through `/trade/cancel_orders` with the
copy's own symbol. Only a placed plain limit or market copy is routed this way, because
its row id is its native id; a placement still creating has only a placeholder id. A TP/SL
copy asked for on its own (a position TP/SL, or an attached leg without its entry) is still
refused NotSent. Bitunix keeps both legs under one native order and re-places the kept leg from
metadata that the copy doesn't have (AGT-71).

Bitunix carries an entry's attached legs under the entry's native order, so the one
native cancel covers the whole tree. Besides the entry's listed rows and kept copy, the
cancel carries each kept attached leg as covered: never sent, never counted as an answer
row, ended or kept with its entry. A kept leg qualifies only by its derived identity:
`{entry}__tp`/`{entry}__sl`, of that leg's kind, reduce-only, on the entry's symbol. A leg
asked for together with its entry rides the entry's cancel, so the leg is never sent a
second time. Asked for alone, a kept leg is still refused, as above.

An accepted cancel ends every covered row and copy, including rows a private CREATE
restored before the reply; a Closed row and its fill stay. A failure row with `20007`
(order not found) ends every covered copy only in a well-formed reply where it is that
target's only answer, and answers the same as it does for a listed row; rows it covers
are left to the census, as listed rows are. A malformed reply, or one that also accepts
or fails the same target, proves nothing about it, nor does one with a failure row that
carries no order id. A success echo such a reply can't vouch for reports the target and the
legs it covers Unknown, never Applied or Rejected. An Unknown answer keeps
them all and is never resent. Rowless copies are never marked Canceling, so there is nothing to
restore afterwards. An id with no row and no routable copy is refused NotSent and never
guessed onto a symbol. While the store's orders are unloaded the message says "Open
orders are still loading"; otherwise it says "isn’t among your open orders". Bitunix
does not answer `CancelOrdersWithSymbols`, so the engine refuses it before it reaches
the venue.

## Causal open-orders read (TEAL-1006)

`refreshes_orders` is true: a refresh ask sends
[`get_pending_orders`](https://openapidoc.bitunix.com/doc/trade/get_pending_orders.html) and
[`get_pending_tp_sl_order`](https://openapidoc.bitunix.com/doc/tp_sl/get_pending_tp_sl_order.html)
together, holds whichever answers first and commits both as one account cover, dated from the
earlier release. Ordinary polls still commit each list alone and prove nothing. Both endpoints
document a default of 10 rows and a maximum of 100, so the ask sends `limit=100`, and a list that
comes back with 100 rows may be cut and never covers. A failed list, a row that does not map, or an
order change while the pair was out also leaves it without one; the list that did arrive publishes
as before. Ordinary polls send no limit, so they see at most the documented 10 rows.
