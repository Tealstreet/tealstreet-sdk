# BloFin agent notes

`Options.broker_id` (TEAL-634, `extra.blofinBrokerId` through the registry) is the account's
affiliate BrokerID. It replaces `BROKER` in the payload `brokerId` only, under the same
`broker_attribution` gate, and only when it is 1-32 ASCII alphanumerics (`payload_broker`).
`minted()` keeps `BROKER` as every account's client order ID prefix, and the merge guard
reads that prefix, so never derive the prefix from `broker_id`. Pinned by
`tests/trading.rs` and `registry/tests/blofin_broker_override.rs`.

A caller client order ID on one standalone stop-loss or take-profit goes out as its `order-tpsl`
`clientOrderId` (TEAL-550, live 2026-12-13: `orders-tpsl-pending` and the `orders-algo` channel echo
it). A full leg that would merge with the held opposite full leg is refused `NotSent` when either carries a
caller ID (not a `BROKER` mint): the merged TP/SL order has one ID, which would tag the other leg or drop
the caller's. So the TS wrapper mints a stop's ID as `ts` + 30 alphanumerics, never broker-prefixed, and
offers none for a whole-position stop, which must stay free to merge. Brackets still refuse a caller ID. See
`tests/caller_stop_id.rs` and packages/safe-cex/CLIENT_ORDER_IDS.md.

The tickers channel writes `last` as last, mark and index, and records all three as observed on every
row (`observe_ticker_fields`). Without that, a flat but live price aged past `FRESH_TICKER_MS` and
the protective-edit guard refused the edit for want of a fresh price (the #4220 pattern).
