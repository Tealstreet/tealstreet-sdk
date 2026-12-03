# Binance agent notes

Binance USD-M/COIN-M limit amends are one native modify, so a refused move leaves the
order resting; PM, Spot, Options and every stop keep cancel-replace. A PM or Spot limit
whose replacement would break PERCENT_PRICE is refused before its cancel. Answer mapping,
the band check and the modify-count limit: `sdk-rs/venues/binance/README.md` "Limit amends" (TEAL-30).

Cancelling an unfilled single-lot Binance USD-M, COIN-M or PM bracket entry also cancels
its linked algo TP/SL (TEAL-178); a partly filled entry keeps them. Link and failure
rules: `sdk-rs/venues/binance/README.md` "Entry-cancel TP/SL cascade".
