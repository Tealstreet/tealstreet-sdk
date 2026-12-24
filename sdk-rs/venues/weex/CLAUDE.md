# WEEX agent notes

WEEX has no regular-order modify either. A limit amend checks the tick-rounded price against the
published `buyLimitPriceRatio`/`sellLimitPriceRatio` before its cancel. WEEX names no reference
price, so the check uses any live mark, last or index price, as on Bitget. With no ratio or no
live price, nothing is checked (TEAL-244). See `sdk-rs/venues/weex/README.md` "Limit amends".
