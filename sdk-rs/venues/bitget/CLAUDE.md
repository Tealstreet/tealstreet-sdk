# Bitget agent notes

Bitget login-only timestamp-expiry recovery samples a bounded public clock and
re-signs on the current socket at dispatch. See `sdk-rs/venues/bitget/README.md`.

A refused Bitget Classic `modify-order` falls back to cancel-then-place only on 40922 (not a
`live` limit) over a fill the store already holds; every other refusal leaves the order untouched. Every limit amend first checks
the published `buy/sellLimitPriceRatio` band (TEAL-31). See `sdk-rs/venues/bitget/README.md`.

Bitget's native TPSL plan endpoint accepts clientOid. The SDK's existing regular-order-only caller-ID
guard is unchanged; protective/child namespace support needs a separate adapter follow-up. See
packages/safe-cex/CLIENT_ORDER_IDS.md for the survey and official API link.
