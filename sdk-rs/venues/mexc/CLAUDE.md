# MEXC agent notes

MEXC has no regular-limit modify. A limit amend that would cancel first reads the live band
(`maxBidPrice`/`minAskPrice` from the contract ticker) and refuses `NotSent` past it or when it
cannot be read; computing it from cached quotes failed live (TEAL-29).
See `sdk-rs/venues/mexc/README.md` "Limit amends".

MEXC answers a placement before deciding it, and shows a crossing post-only order as open (state 2)
milliseconds before cancelling it with an `errorCode`. Each decision names its order; see
`sdk-rs/README.md` "Orders decided after the placement answer" (TEAL-1184).

Order pushes carry `positionType` as `"long"`/`"short"` while reads number it (live 2026-12-24). A
row that fails to decode is dropped without a notice, so accept both.

Book volumes, live and from `fetchOrderBook`, are plain contracts as MEXC sends them (TEAL-1400). Orders,
positions, fills and tickers are still multiplied by `contractSize`; the book must not be.

One MEXC stop order can hold a stop loss and a take profit. It shows as two rows of one order; map stop rows with
`map_rows`, never `map_order`, and turn a row ID into MEXC's own with `protection::alias`. See `README.md` "One stop
order with two prices" (TEAL-1549).
