# BloFin agent notes

BloFin's native TP/SL endpoint accepts clientOrderId. The SDK's existing regular-order-only caller-ID
guard is unchanged; protective/child namespace support needs a separate adapter follow-up. See
packages/safe-cex/CLIENT_ORDER_IDS.md for the survey and official API link.

The tickers channel writes `last` as last, mark and index, and records all three as observed on every
row (`observe_ticker_fields`). Without that, a flat but live price aged past `FRESH_TICKER_MS` and
the protective-edit guard refused the edit for want of a fresh price (the #4220 pattern).
