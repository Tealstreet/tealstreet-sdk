# Bitrue agent notes

Bitrue futures has no order modify and publishes no limit-price band, so amends keep
cancel-then-place with no band check. A documented refusal of the replacement is a proven
decline; any other answer stays Unknown, unresent (TEAL-240). See `sdk-rs/venues/bitrue/README.md` "Limit amends".

The ticker channel writes `close` as both last and mark, and records both as observed when the frame
carries it (`update_ticker_at_observed`), so an unchanged close keeps the protective-edit references
fresh rather than aging past `FRESH_TICKER_MS` into a "price reference is stale" refusal.

Caller client-order IDs are honored verbatim on one unsplit ordinary or protective order, including an entry
with attached protection. Embedded children inherit the caller's ASCII namespace (up to eight characters)
with fresh random suffixes; no ID, limit, or charset rule changes. See `packages/safe-cex/CLIENT_ORDER_IDS.md`.

A leg-specific final character differs from the caller and sibling even if minted randomness repeats;
native length and charset limits are unchanged. This guarantees bracket-local distinctness for ASCII caller IDs,
not global uniqueness against arbitrary unrelated user-selected venue IDs. Short minted output is padded
within those limits before the full namespace and leg marker are applied.

Auto stop loss (TEAL-547) relies on the fixed-length `ts` mint and on placing a stop never cancelling
another; see `README.md` "Auto stop loss replacement".

Book sizes are Bitrue's plain contracts (TEAL-1400); readers must use `amountBase` / `amountQuote`
and must not multiply; some still do ("Not there yet" in `packages/safe-cex/CLAUDE.md`). Ticker and candle
volumes are still multiplied by `multiplier` here.

KNOWN-ISSUE (TEAL-1113): order units are inconsistent here. The futures docs' own figures show `volume`
counts contracts (a position of 30 E-BTC-USDT at 26017.69 has `positionBalance` 78.05, i.e. 30 x 0.0001),
and placement sends `amount` as `volume` unscaled, yet the step, limits and position `contracts` are
treated as coin. `contract_size` must stay the multiplier until those are fixed together: publishing 1
would shrink every dollar-sized order by it. Order units never measured live (no team key), so Bitrue is
left out of the round-down rule for opening orders and of the shared lot splitting (TEAL-1400).
