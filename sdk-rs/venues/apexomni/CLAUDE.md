# ApeX Omni agent notes

ApeX Omni has no order modify and enforces no limit-price band (live, TEAL-29), so amends keep
cancel-then-replace with no band check. A code 3 replacement refusal is proven only by its exact
margin or reduce-only key. See `sdk-rs/venues/apexomni/README.md` "Limit amends".
