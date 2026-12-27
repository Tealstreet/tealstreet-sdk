# ApeX Omni agent notes

ApeX Omni has no order modify and enforces no limit-price band (live, TEAL-29), so amends keep
cancel-then-replace with no band check. A code 3 replacement refusal is proven only by its exact
margin or reduce-only key. See `sdk-rs/venues/apexomni/README.md` "Limit amends".

ApeX answers `PENDING`; the next status decides the order. A cancel is announced in a socket's first
5 seconds only for an order created since it opened, so older ones it replays stay quiet. See
`sdk-rs/README.md` "Orders decided after the placement answer" (TEAL-1184).
