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

`tests/fixtures/symbol-resolution.json` runs here (`tests/symbol_resolution.rs`) and
against the TS parity copy `packages/safe-cex/src/utils/symbolResolver.ts`; change all
three together.
