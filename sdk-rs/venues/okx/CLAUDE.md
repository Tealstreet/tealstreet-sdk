# OKX agent notes

OKX amend and algo edit acks answer the command and move no row; each burst gets a census at
250 ms and a confirming one at 2 s (TEAL-226). See
[`sdk-rs/venues/okx/README.md`](README.md#amend-acknowledgements-teal-226).

OKX EEA config-before-catalogue startup and bounded signature refusals are
documented in [`sdk-rs/venues/okx/README.md`](README.md#eea-private-startup).
OKX's native write-diagnostic section also documents empty-envelope cancellation
reasons and passive per-order reporting; neither grants retry or continuation authority.

OKX keeps one entire-position TP/SL algo per position. A lone full leg beside a
held one-leg full algo joins it through amend-algos (OKX makes it an `oco`), and
cancelling one leg of a two-leg algo deletes only that leg. Like an edit's, those
acks move no row and ask for the census (TEAL-231). See
`sdk-rs/venues/okx/README.md` "Entire-position TP/SL" (AGT-68, AGT-98).

OKX ordinary historical orders retain native gross close PnL and signed aggregate
fee/credit totals with their currencies. Unknown money remains absent; this does
not promote the orders axis grade. The projection and limits are documented in
[`sdk-rs/venues/okx/README.md`](README.md#order-history-financial-projection).

OKX's native algoClOrdId and attachAlgoClOrdId permit up to 32 alphanumerics. The SDK's existing
regular-order-only caller-ID guard is unchanged; protective/child caller IDs need a separate adapter
follow-up. See packages/safe-cex/CLIENT_ORDER_IDS.md for the survey and official API link.
