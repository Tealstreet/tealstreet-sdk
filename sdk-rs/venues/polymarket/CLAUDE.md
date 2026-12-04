# Polymarket agent notes

Polymarket's CLOB has no order modify. Before the cancel, a limit amend refuses `NotSent` a replacement
whose unfilled shares fall below `orderMinSize`, or which needs more than the cancel frees and more than a live
`/balance-allowance` read leaves free after other open orders (TEAL-243). See `sdk-rs/venues/polymarket/README.md` "Limit amends".
