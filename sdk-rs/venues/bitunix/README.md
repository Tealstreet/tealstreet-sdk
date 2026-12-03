# Bitunix futures

## Cancelling a dropped row (TEAL-289)

A row that a snapshot dropped while it was open (`Store::lost_order`, after a reconnect
or a page engine's later source snapshot) is cancelled from that kept copy in
`CancelOrders` (AGT-394, TEAL-289). It is sent through `/trade/cancel_orders` with the
copy's own symbol. Only a placed plain limit or market copy is routed this way, because
its row id is its native id; a placement still creating has only a placeholder id. A TP/SL copy (a position TP/SL or an attached leg) is still refused
NotSent. Bitunix keeps both legs under one native order and re-places the kept leg from
metadata that the copy doesn't have (AGT-71).

An accepted cancel ends the copy. So does a failure row with `20007` (order not found),
which answers the same as it does for a listed row. An Unknown answer keeps the copy and
is never resent. Rowless copies are never marked Canceling, so there is nothing to
restore afterwards. An id with no row and no routable copy is refused NotSent and never
guessed onto a symbol. While the store's orders are unloaded the message says "Open
orders are still loading"; otherwise it says "isn’t among your open orders". Bitunix
does not answer `CancelOrdersWithSymbols`, so the engine refuses it before it reaches
the venue.
