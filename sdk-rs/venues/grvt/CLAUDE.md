# GRVT agent notes

GRVT has no order modify and enforces no limit-price band (live, TEAL-241). Its bulk
cancel-replace places the new order even when the target is already gone, so amends keep
cancel → proof → place, refusing `notSent` first a replacement under `min_notional` and a
post-only move onto the live best quote. See `sdk-rs/venues/grvt/README.md` "Limit amends".

An amend that aborts after GRVT acknowledged its cancel leaves the row Canceling, and that
lifecycle's frames pass a census tombstone until a terminal frame, which keeps the known
native id when it omits one (TEAL-278). See `README.md` "Acknowledged amend cancels".

Cancelling an unfilled GRVT bracket entry also cancels its linked TP/SL legs
(TEAL-183), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/grvt/README.md` "Entry-cancel TP/SL cascade".

`Options::builder_fee_exempt` (set only by the registry's `builderFeeExempt`, TEAL-571)
signs the plain `Order` type with no `b`/`bf`, never reads `get_authorized_builders` and
skips the authorization gate. Hosted statements carry `builderFeeExempt: true` only when
exempt, so a device rederives the same plain digest; a fee-carrying statement keeps its
original text. A device older than this field refuses an exempt statement (fail closed).
