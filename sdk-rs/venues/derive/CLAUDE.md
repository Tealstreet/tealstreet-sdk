# Derive agent notes

The wire mapping, endpoints, signing and PR sequence live in
`docs/plans/DERIVE_RUST_PORT.md`. The test-only TS reference in
`packages/safe-cex/src/__tests__/reference/derive/` implements the same mapping;
change the spec, the reference and this crate together.

Derive options are read-only (TEAL-432) and use the existing `enableOptionMarkets`
account setting. Instrument terms come from `option_details`; keep perps and options
keyed by `instrument_type`. Keep options out of perp signing and private order paths.

Book listeners are held by symbol. One registered before markets load subscribes when the
socket opens, after the ticker frame; the instrument id is resolved from the store then.

The owner wallet arrives as `applicationId`, which is NX's "main wallet address" field.
`key` is the session key's address, which startup checks against the verified signing
address. The registry's local signer setup must leave `key` in the options; only `secret`
(the session key) goes to the provider.

An empty position list proves flat only through `reconcile_positions` in `commit_snapshot`; every
other end of a snapshot goes through `snapshot_ended`, which withdraws the proof. Any sign that a
position changed sets `positions_moved` and asks for a snapshot. A lost or HTTP 5xx write reply
never reaches the venue, so `trade_owner_retired` sets it. The list rules are in the port doc's
"Snapshot".

Order bodies are signed at dispatch: the nonce and expiry exist only once the engine
releases the request, so tests and tapes compute them from the dispatch clock. The engine
allows a single Sign operation per step only under a result-header policy, so the order
step keeps the default policy and adds its login headers itself.

A reduce-only trigger's label starts with `CLOSING_MARK` (`tsro:`), the only sign on any Derive
row that it closes (TEAL-1145). It counts only on a row with a `trigger_type`. Read labels through
`read_label`, so callers see their own id. Never
infer closing from a trigger's side or size.

History walks numbered pages. A page number past `num_pages` returns the last page again,
so `src/history.rs` stops on `num_pages` and never on an empty page. In a scope where a
`Cx` escapes, `scripts/check-request-context.py` counts any macro that names a variable
called `request`. That is why `history_request` binds its read as `r`.

Every sign request opens with a `src/statement.rs` statement, and the venue's digests
come from that statement. A keyless server's device rebuilds them from the same text, so
change a digest only in `statement.rs`, never beside it. Result values are
`[sha256, address, signature...]`; `auth::signature` reads the address at index 1.

`REFERRAL_CODE` in `src/lib.rs` carries Tealstreet's case-sensitive registered code
from Derive's public referral registry. Order and replacement bodies send it
as `referral_code`, and omit the optional `extra_fee`.

A refusal that cannot succeed again (`refuses_account`: 14xxx, 16xxx and the JSON-RPC request errors)
ends startup, on the account's first market list too, because the account is read only after it.
Everything else is reported and read again.
