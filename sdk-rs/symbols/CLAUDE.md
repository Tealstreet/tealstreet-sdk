# Symbols

`safe-cex-symbols` is the one symbol module (TEAL-569): `converter` holds venue ↔
canonical (`to_binance`, `from_binance`; canonical is the Binance spelling) and
`resolver` holds base/quote extraction, the TradingView venue table and the
success-first `resolve_market`. Venues are named by their `ExchangeName` wire string;
`safe-cex-types/tests/exchange_metadata.rs` checks every entry of `VENUES` is one.

It has no dependencies. The native server host reaches it through
`safe_cex_exchange_server::symbols`, which adds `resolve_account_market` over a session's
`Market`/`Ticker` rows; the engine does not depend on it, so no venue wasm links it (the
per-venue wasm budgets are tight). tealstreet-next's llt services path-depend on it directly.
Its manifest therefore inherits nothing from `../Cargo.toml`: the llt images copy only
this directory.

`resolve_market` returns a `ResolveRefusal` naming what it refused (TEAL-676): an
unknown venue name is refused before any input is read, because the conversions read an
unknown name generically and every input then matched the first market. A dated contract
is a candidate only for the exact and TradingView steps, which need its own symbol or id;
the canonical and base+quote steps drop the expiry, and once let a bare base whose
default-quote listings were all dated pick a future over a perp on another quote. The
same holds the other way: an input naming an expiry (`BTCUSDT-26JUN26`, `BTCUSDZ26`,
`BTCUSD_260327`) that no listed contract has is refused, not read as the perp. A market is
dated by the venue's `expiring` flag when it gives one, and by its symbol only when unflagged
(`-DDMMMYY`, a month code, or a `_YYMMDD`/`-YYMMDD` delivery date, which Binance COIN-M, OKX
and Kraken leave unflagged and bahamut never sets), since a perp can be spelled like a month
code (`M87`).

`tests/fixtures/symbol-resolution.json` runs here (`tests/symbol_resolution.rs`) and
against the TS parity copy `packages/safe-cex/src/utils/symbolResolver.ts`; change all
three together.

`named_market` (`named.rs`, TEAL-656, TEAL-566) is the rule for an order nobody is watching. It is
success first too: an `EXCHANGE:` prefix is only a hint, and another USD quote stands in where the
written one is not listed. Unlike `resolve_market` it never picks among equals (`Ambiguous`), never
lands an explicit `.P` on spot, and never crosses a contract multiple (`Multiplier`); both refusals name
the markets. Until TEAL-566 it refused every other exchange's prefix and quote; do not restore that.
The nearest reading wins, in `Reach` order. The box's automation route reads it through
`named_account_market`. A builder `PREFIX:` on Hyperliquid names a DEX only if it is in
`HYPERLIQUID_BUILDERS`, the one list; the cases shared with the router are the server's
`automation-symbols.json`.
