# Symbols

`safe-cex-symbols` is the one symbol module (TEAL-569): `converter` holds venue ↔
canonical (`to_binance`, `from_binance`; canonical is the Binance spelling) and
`resolver` holds base/quote extraction, the TradingView venue table and the
success-first `resolve_market`. Venues are named by their `ExchangeName` wire string;
`safe-cex-types/tests/exchange_metadata.rs` checks every entry of `VENUES` is one.

It has no dependencies and sits below the engine, so native hosts reach it through
`safe_cex_engine::symbols` (which adds `resolve_account_market` over a session's
`Market`/`Ticker` rows) and tealstreet-next's llt services path-depend on it directly.
Its manifest therefore inherits nothing from `../Cargo.toml`: the llt images copy only
this directory.

`tests/fixtures/symbol-resolution.json` runs here (`tests/symbol_resolution.rs`) and
against the TS parity copy `packages/safe-cex/src/utils/symbolResolver.ts`; change all
three together.
