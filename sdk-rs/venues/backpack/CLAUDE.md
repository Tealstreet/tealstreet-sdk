# Backpack agent notes

Cancelling an unfilled Backpack limit bracket entry also cancels its linked TP/SL legs
(TEAL-180), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/backpack/README.md` "Entry-cancel TP/SL cascade".
