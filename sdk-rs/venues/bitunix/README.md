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
`CANCELED`, or `SYSTEM_CANCELED` (Bitunix ended it itself, for example with its
position) when the command places nothing afterwards. Absence, any other status,
duplicates or an unreadable or lost read leave it Unknown. A kept sibling leg is
placed only after `CANCELED`; `SYSTEM_CANCELED` there leaves the command Unknown.
Any other receipt stays Unknown without a read. The read never resends the cancel.
Ordinary order history never lists TP/SL IDs, so it cannot serve as this proof.

A `20007` (order not found) answer to a cancel that places nothing afterwards also
counts as cancelled (TEAL-1147), without a history read. It must be the whole reply,
under a 2xx status, to a cancel of one native order, or that order's only failure row.
It does not say how the order ended, so listed rows keep their status until the order
read that follows. Before a kept leg or other placement, and as the whole reply for
several orders, `20007` stays refused.

An entry that just filled can show its attached legs as cancelled until the next read:
Bitunix has moved them onto the position, but the cancel only knows the entry is gone.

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
restored before the reply; a Closed row and its fill stay. A `20007` (order
not found) ends every covered copy. When nothing is placed afterwards it also counts as
cancelled, as it does for a listed row. It must be that target's only failure row in a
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
until a reload. Both lists default to 10 rows, and the account polls send no `limit`.
