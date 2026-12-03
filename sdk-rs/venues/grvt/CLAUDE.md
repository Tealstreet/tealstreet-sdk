# GRVT agent notes

GRVT has no order modify and enforces no limit-price band (live, TEAL-241). Its bulk
cancel-replace places the new order even when the target is already gone, so amends keep
cancel → proof → place, refusing `notSent` first a replacement under `min_notional` and a
post-only move onto the live best quote. See `sdk-rs/venues/grvt/README.md` "Limit amends".

An amend that aborts after GRVT acknowledged its cancel leaves the row Canceling, and that
lifecycle's frames pass a census tombstone until a terminal frame, which keeps the known
native id when it omits one (TEAL-278). See `README.md` "Acknowledged amend cancels".
