# Lighter agent notes

Lighter placements complete only on venue proof (an `accountOrders` row or a
failed `tx`), never on the `sendTx` ACK alone; plain limit amends are one native
modify, completed only by its executed `tx`. A failed or unproven transaction
resyncs the nonce. See `sdk-rs/venues/lighter/README.md` (AGT-45, AGT-77).
The one `21104` fresh-nonce retry belongs to each transaction, not each command
(TEALSTREET-NEXT-FC5). A grouped or batched `21104` stays Unknown, as does a protective
edit's cancel or replacement answered 405, 408 or 429. Only a lone `21104` with no retry left (modifies have
none), not rate-limited, with nothing earlier in the command acknowledged and not otherwise
unproven ends `Rejected` with cause `STALE_NONCE` and "try again"; a non-protective
rate-limited answer or one after an earlier acknowledged write keeps the plain wording and
outcome. The README has the full rule.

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
