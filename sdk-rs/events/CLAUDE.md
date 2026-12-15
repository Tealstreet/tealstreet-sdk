# tealstreet-events

The ONE definition of realtime events v1 (`docs/plans/REALTIME_EVENTS_v1.md` in
tealstreet-next): the account envelope (§6.1), both planes' catalogs (§5.2,
§6.3) and the widget's device contract (§19 D1). Sam, 2026-12-15: no dual
implementations, so nothing restates these types by hand.

- **Consumers get generated copies.** `tests/generated.rs` writes the
  TypeScript into `packages/safe-cex/src/generated/events/` (web, and mobile
  through its NX sync) and fails when the committed files drift:
  `UPDATE_EVENTS_TS=1 cargo test -p tealstreet-events --test generated`.
  news-gateway compiles a copy of `src/v1.rs` with every
  `#[cfg_attr(feature = "ts", ...)]` line removed; NX's drift test owns that
  copy (§20 item 5: a copy, not a path dependency, because a path dependency
  must be copied into all five llt Dockerfiles).
- **Keep `src/v1.rs` self-contained**: `serde` and `serde_json` only, and every
  TypeScript attribute on a single `#[cfg_attr(feature = "ts", ...)]` line of
  its own. A multi-line one would survive the gateway's strip. TypeScript that
  needs more than a derive goes in `src/ts.rs`, which the gateway never copies.
- **Additive within v1** (§6.6): add kinds and optional fields; consumers ignore
  unknown kinds (`AccountBody::Unknown`, hidden from TypeScript), and a new
  required field or a renamed spelling is a v2.
- **`validate` is the one check**: producers run it before sending, the hub at
  ingest. It admits the router's 512-character owner.
- **`sum_upnl` is the one summing rule** for rows and accounts: one currency,
  or the USD stablecoin class reported as `USD`; anything else is null.
- `OrderType` restates safe-cex's spellings so the gateway's copy needs nothing
  from this workspace; an exhaustive match in `tests/generated.rs` breaks on drift.
