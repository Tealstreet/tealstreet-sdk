# WEEX agent notes

WEEX has no regular-order modify either. A limit amend checks the tick-rounded price against the
published `buyLimitPriceRatio`/`sellLimitPriceRatio` before its cancel. WEEX names no reference
price, so the check uses any live mark, last or index price, as on Bitget. With no ratio or no
live price, nothing is checked (TEAL-244). See `sdk-rs/venues/weex/README.md` "Limit amends".

Order amounts, minimums and positions are coin. `exchangeInfo.contractVal` is only the lot, so the
market publishes `contract_size` 1; publishing `contractVal` made every dollar-sized order wrong by
that factor (TEAL-1113).

`reduceOnly` is documented on `POST /capi/v3/order`, for MARKET orders too (source in
`docs/reduce-only-market.md`), and the adapter sends it there. An opening conditional refuses it.
