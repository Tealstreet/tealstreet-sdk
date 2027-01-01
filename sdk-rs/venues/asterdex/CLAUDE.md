# AsterDEX agent notes

Cancelling an unfilled single-lot AsterDEX bracket entry also cancels its linked TP/SL
legs (TEAL-181), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/asterdex/README.md` "Entry-cancel TP/SL cascade".

`Options::skip_builder_fee` (the registry's resolved builder-fee decision)
omits V3 `builder`/`feeRate` before any fee-rate validation. Aster has no builder
approval read to skip.

A history read refused with -1000 "No agent found" fails as `AuthInvalid` with venue code -1000
(`trading::read_refusal`), like the write path's table, so a background ingestion read cannot
surface an unregistered API agent as an untyped error (TEALSTREET-NEXT-F8E).

**The first balance is a full `/account` read's (TEAL-1133).** `ACCOUNT_UPDATE` and the legacy balance event carry
only what changed. Until `loaded.balance`, they publish no total; the read they made stale is asked again in 1 s.

**A currency row carries its whole PnL, never a sum of changes (TEAL-1270).** The server's Auto SL prices from these
rows. After each push every listed row's PnL is the sum over its own stored positions, or the last `/account` read's
while a position row is skipped. A push replaces only the wallets it names. `/account` refreshes the listed rows but
lists none. On a USDT-only account the USDT row equals the account's balance. The TypeScript reference still adds up
changes from 0.

API V3 declares `closing_orders_only_close` (TEAL-1409), proven live in both position modes: a reduce-only order without a
position is refused (-2022) or, once triggered, expires, and a larger one fills only the position. V1 was not checked and
stays `false`; it is also what a connection that names no version gets.
