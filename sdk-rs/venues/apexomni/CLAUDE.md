# ApeX Omni agent notes

ApeX Omni has no order modify and enforces no limit-price band (live, TEAL-29), so amends keep
cancel-then-replace with no band check. A code 3 replacement refusal is proven only by its exact
margin or reduce-only key. See `sdk-rs/venues/apexomni/README.md` "Limit amends".
A reduce-only stop that stands by itself is the exception: its new order goes first (README "Moving a stop").

Editing an order keeps the stop for the part that already filled: never cancel a partly filled entry
for an edit before its separate legs are proven, and never let an `/v3/open-orders` read remove an
`isPositionTpsl` row. Never cancel a separate leg before what replaces it is read back. See README "Editing a partly filled order".

An attached stop works only once the whole order has filled, so `CoverFilledPart` gives the filled part of a waiting
order its own stop and a cancel waits for it. The decisions are the engine's `cover`, never this crate's: `trading/filled_part.rs`
only reads and writes for it. Every separate stop, an edit's too, gets its client ID from `tied_id`; an untied one is
placed twice. See README "A stop for the filled part".

ApeX allows 300 private POSTs a minute and 200 open orders a user. One command holds at most 127
orders, since each reserves one resend, so scaled orders need no spacing (TEAL-1219).

ApeX answers `PENDING`; the next status decides the order. A cancel is announced in a socket's first
5 seconds only for an order created since it opened, so older ones it replays stay quiet. See
`sdk-rs/README.md` "Orders decided after the placement answer" (TEAL-1184).

ApeX declares `closing_stops_only_close` (TEAL-1409): it cancels a reduce-only stop that fires with nothing left to
close. Market and limit closes are not declared. Beside an unconfirmed order the engine first reads the position and cuts
the stop to it.
