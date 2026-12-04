# Binance agent notes

Binance USD-M/COIN-M limit amends are one native modify, so a refused move leaves the
order resting; PM, Spot, Options and every stop keep cancel-replace. A PM or Spot limit
whose replacement would break PERCENT_PRICE is refused before its cancel. A post-only (GTX)
modify reads the live book first and is refused NotSent if the new price would execute,
because Binance would cancel the order rather than move it. Answer mapping,
the band check and the modify-count limit: `sdk-rs/venues/binance/README.md` "Limit amends" (TEAL-30).
