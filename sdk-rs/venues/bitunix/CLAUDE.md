# Bitunix agent notes

Bitunix keeps one position TP/SL order per position, both legs under one id, and
a placement without a leg replaces it. The REST pending list has no `type`, so
`full_position_ids` remembers ids learned from `POSITION_TPSL` pushes and position
placements; a push that adds a leg lists both legs under derived ids (AGT-71).

A position TP/SL the engine knows is listed at amount 0 and reduce-only, whatever size the REST list gives; web
knows a whole stop by that (TEAL-939). One first seen on REST keeps the size it is given until a typed
push, CREATE or UPDATE, names it.
