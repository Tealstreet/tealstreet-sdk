# AsterDEX agent notes

Cancelling an unfilled single-lot AsterDEX bracket entry also cancels its linked TP/SL
legs (TEAL-181), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/asterdex/README.md` "Entry-cancel TP/SL cascade".
