# TxFlow public decoding

The ticker cache stores only decoded results for byte-identical, previously
validated frames. Every message still applies the row to the Store and startup
overlays. Never skip application: another feed can have changed the same ticker
between two identical messages.

Cache entries are limited to the catalogue size or 128, whichever is smaller;
each cached frame is at most 512 bytes. Successful catalogue replacement resets
the cache. Unknown instruments and malformed frames never populate it.

Numeric parsing, null/empty-string policies and observation handling retain
their existing rules. Public-frame controls are in
`tests/public_numeric_overlay.rs`. Control fast paths must match complete frames
so a ticker or rate-limit payload cannot be mistaken for a pong.

## Margin-mode sizing

Quantity-bearing writes require current metadata with explicit `useNotionalMargin: false`.
Missing/null retains an unknown mode without removing public market data. Limit/market
placements and price-only or size amendments refuse unmeasured modes before signing.
Serial placement batches and queued amendments recheck the mode at dispatch. Native-ID
cancellation remains available because it does not infer quantity units.

## Rowless named cancellation

`CancelOrdersWithSymbols` requires a stored row unless `own_orders` is set by
an algo naming its own lost order (TEAL-25). A missing row without that flag
refuses the whole batch NotSent before signing or sending. Listed rows supply
their stored asset; only an algo's rowless reference supplies its named asset.
The venue's unknown-order response is Rejected only before any batch effect.
Cancels split at 200 IDs per write; if an earlier write succeeded, a later
rejection clears the command outcome to None, so the whole batch is not Rejected.
A cancel by symbol names every row but those its own cancels already ended (`Trading::cancelled`), since
a late row may still list them.

## Public topic receipts

Book and candle subscriptions use native asset IDs. Resolve inbound full/base/case
coin aliases through the current catalogue before recording the subscribed ID's
receipt. Keep the feed, interval and current socket epoch bound by the shared engine.
