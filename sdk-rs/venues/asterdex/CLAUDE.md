# AsterDEX agent notes

Cancelling an unfilled single-lot AsterDEX bracket entry also cancels its linked TP/SL
legs (TEAL-181), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/asterdex/README.md` "Entry-cancel TP/SL cascade".

`Options::builder_fee_exempt` (set only by the registry's `builderFeeExempt`, TEAL-571)
omits V3 `builder`/`feeRate` before any fee-rate validation. Aster has no builder
approval read to skip.
