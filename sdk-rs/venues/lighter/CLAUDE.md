# Lighter agent notes

Lighter placements complete only on venue proof (an `accountOrders` row or a
failed `tx`), never on the `sendTx` ACK alone; plain limit amends are one native
modify, completed only by its executed `tx`. A failed or unproven transaction
resyncs the nonce. See `sdk-rs/venues/lighter/README.md` (AGT-45, AGT-77).
