# Lighter agent notes

Lighter placements complete only on venue proof (an `accountOrders` row or a
failed `tx`), never on the `sendTx` ACK alone. An executed `tx` can carry an error in
`event_info.ae`: only `21738` on a stop and `21700` on an edit refuse at once, any other needs a later
order read, because part of the order may have filled; plain limit amends are one native
modify, completed only by its executed `tx`. A failed or unproven transaction
resyncs the nonce. See `sdk-rs/venues/lighter/README.md` (AGT-45, AGT-77).
The one `21104` fresh-nonce retry belongs to each transaction, not each command; only a
definitive lone `21104` refusal with nothing earlier acknowledged ends `Rejected` with cause
`STALE_NONCE` (TEALSTREET-NEXT-FC5). Every other case: see the README and `Request::Submit`.

Plain cancels (by id and by symbol) live in `src/trading/cancel.rs`: one transaction and one
outcome per order. One order's failure never stops the others; a rate limit or a refusal of the
account or key does. An ACK never proves a cancel; see README "Cancelling several orders" (TEAL-1303).

**API key type.** A 64-hex secret is an ECDSA (secp256k1) key: Lighter setup
(`LocalSigner::from_setup_with_lighter_principal`) declares it
`Secp256k1Digest` instead of `SchnorrDigest`, and `load_credential` reads the
scheme back with `cx.can_sign`. ECDSA signs the EIP-191 digest of the same
Poseidon2 tx hash (or of the raw auth message) and sends 64-byte `r || s`;
remote signers and hosted wallets stay Schnorr-only. Vectors:
`tests/ecdsa_signing.rs` against lighter-go (TEAL-515).

**Protective-edit MARK (F7M).** Freshness comes only from a native MARK receipt
(`protection.marks`). A frame or shared quote that later moves the stored mark
does not make that receipt stale. The trigger must be safe against both prices.
Every stats row records the last, mark and index it carries as observed, even when
a value is unchanged.

`Options::skip_builder_fee` (the registry's resolved builder-fee decision)
drops the integrator `L2TxAttributes` and skips the fee gate's tier and approval reads.
The signed `lbx1.` token path it replaced was removed. See `README.md` "Builder-fee exemptions".

A candle read Lighter's edge (CloudFront/WAF) answers with a non-JSON 405 or 429 page is
`RateLimited`, like the account and trading paths; the API itself answers a wrong method with 404
(TEALSTREET-NEXT-E81/EX2).

The exemption test covers limit and taker (IOC) orders on both mainnet profiles;
all four omit `L2TxAttributes` and skip tier/approval reads (TEAL-571).

Each order of a group, entry included, is decided from its own row's status by its own order type, so an
IOC entry that ends unfilled is refused (`leg_decision`): a refused leg settles the group but
reports `order.rejected` under the client order index the placement returned, and `in-progress`
proves nothing (TEAL-1184).

A frame-fed engine has no stream, so a group is proven by the ordinary placement `Proof`
(`accountOrders` by client index), never by ingested frames: those depend on the data source's
release and drop a leg that ended first (TEAL-1278). A group refused at execution never gets rows:
only its transaction says so, and only with a code or text in `event_info`; a bare `status` 0 stays
Unknown, for every placement and modify. An engine with a stream never makes that read.
