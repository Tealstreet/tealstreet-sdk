# Bitunix agent notes

When Bitunix refuses an attached TP/SL edit ("order does not support this operation"), the entry is cancelled,
its fill read from `get_order_detail`, and only the unfilled part placed again (TEAL-1166). The cancel's answer
cannot stand in for that read: it carries no fill, and cancelling a FILLED order also answers success (live
2026-12-24). A detail read sent right after the cancel's answer already showed the final CANCELED row.

Bitunix keeps one position TP/SL order per position, both legs under one id, and
a placement without a leg replaces it. The REST pending list has no `type`, so
`full_position_ids` remembers ids learned from `POSITION_TPSL` pushes, position
placements and the list's own shape (below); a push that adds a leg lists both legs under derived ids (AGT-71).

Closing a position ends its TP/SL orders as `SYSTEM_CANCELED`, and cancelling one right after answers `20007`
(order not found; live 2026-12-24). Both count as cancelled (TEAL-1147), but only when the command places
nothing afterwards: an entry that is gone may have filled, so a rebuild without its leg stays refused.

A position TP/SL the engine knows is listed at amount 0 and reduce-only, whatever size the REST list gives; web
knows a whole stop by that (TEAL-939). The REST list also proves one by shape: only a position TP/SL
sizes a leg it does not hold (a positive `tpQty` with a null `tpPrice`, or the SL alike; live 2026-12-21,
TEAL-960). Bitunix nulls that size on every sized TP/SL, even one sent with it or left by clearing a leg.
A row with both legs priced at one size is either kind (an edit can give a sized TP/SL a second leg), so it is
listed whole until something proves it sized; see [`README.md`](README.md#two-leg-tpsl-after-a-reload-teal-972).

Never cancel a TP/SL order to drop one leg: edit it to name only the leg that stays, and prove it from the
pending list; see [`README.md`](README.md#cancelling-one-leg-of-a-tpsl-teal-1104).
