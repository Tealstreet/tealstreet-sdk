# ApeX Omni agent notes

ApeX Omni has no order modify and enforces no limit-price band (live, TEAL-29), so amends keep
cancel-then-replace with no band check. A code 3 replacement refusal is proven only by its exact
margin or reduce-only key. See `sdk-rs/venues/apexomni/README.md` "Limit amends".

Private socket replies nest `op` under `request`; the login refusal is "Auth not allowed" and
"login authority err" answers a request made before login (live, TEAL-802). Both read as
`authRefusal` without `kind`. See `README.md` "Login refusals".
