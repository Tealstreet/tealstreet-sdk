# Bitget agent notes

Bitget login-only timestamp-expiry recovery samples a bounded public clock and
re-signs on the current socket at dispatch. See `sdk-rs/venues/bitget/README.md`.

A refused Bitget Classic `modify-order` falls back to cancel-then-place only on 40922 (not a
`live` limit) over a fill the store already holds; every other refusal leaves the order untouched. Every limit amend first checks
the published `buy/sellLimitPriceRatio` band (TEAL-31). See `sdk-rs/venues/bitget/README.md`.

A caller client order ID on one standalone stop-loss or take-profit goes out as its `clientOid`, on
Classic `place-tpsl-order` and UTA `place-strategy-order` alike (TEAL-550). Live 2026-12-13 on UTA:
`unfilled-strategy-orders` and the `strategy-order` topic echo it. The team account is UTA-only, so
Classic rests on Bitget's docs. Trailing stops and brackets still refuse a caller ID. See
`tests/caller_stop_id.rs` and packages/safe-cex/CLIENT_ORDER_IDS.md.

A UTA whole-position TP/SL moves in place through `modify-strategy-order` with no `qty`, like a sized
one (TEAL-1158, live 2026-12-24): the order ID, `clientOid` and trigger source are kept, it still follows
the position, and a refusal (`25590`) leaves it resting. Giving it a size is still cancel and re-place, so
that replacement gets a generated ID, per the client order ID contract.
