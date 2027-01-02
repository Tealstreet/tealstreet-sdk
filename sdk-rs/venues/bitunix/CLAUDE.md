# Bitunix agent notes

When Bitunix refuses an attached TP/SL edit ("order does not support this operation"), the entry is cancelled,
its fill read from `get_order_detail`, and only the unfilled part placed again (TEAL-1166). The cancel's answer
cannot stand in for that read: it carries no fill, and cancelling a FILLED order also answers success (live
2026-12-24). A detail read sent right after the cancel's answer already showed the final row: `CANCELED`, or
`PART_FILLED_CANCELED` once part of it had filled. The rest is rounded down to the size step.

An entry's attached TP/SL is listed for its filled part only once the entry is finished (live 2026-12-24): none
while it is `PART_FILLED`, then one TP and one SL sized to the fill, also after a cancel. They keep the old
prices after a refused edit; the rest placed again brings its own pair when it fills, and both pairs stay.
So a rest placed after a partial fill comes with an `order.partially_filled` warning naming the filled size and its
old prices, for an edit and for a leg cancel alike. A leg cancel is refused before anything is sent once the
listed entry has filled in part. A rest under `minTradeVolume` (above the size step on most markets) is not placed.
A rest Bitunix refuses, or never confirms, ends with a message saying that symbol's order was cancelled.

**A new order's first private message leaves out its stop loss price (live 2027-01-01, TEAL-1559).** It names the
stop's type (`slStopType`) without `slPrice`; an order without a stop has neither. An edit that does not name a leg
takes it off at Bitunix. So an entry only such a message listed has `legs_unread`: its legs are not known, which is
not the same as none. An edit, or a cancel of one leg, first reads the entry from `get_pending_orders?orderId=` (right
from the first read, about 150 ms) and is refused if that fails or still shows no price for a leg the message named.
Never use `get_order_detail` for this: it answers without the legs even when the order has them. Our own placements
are remembered by client ID (`AccountState::legs`), so they need no read. That memory serves only the order's first
report, and only the legs it names; then it is removed, or it would bring back a stop the trader has since removed or moved.
A repeated create message makes the entry `legs_unread` again as soon as it names a leg without its price (it may have
been moved or added outside this engine) or leaves out one we know.

**A change made outside this engine (a leg added, moved or removed) arrives as an UPDATE without any leg price (live
2027-01-01, changed through Bitunix's API).** While the order has any leg it names both `tpStopType` and `slStopType`,
whichever leg it is; once the last one is gone it names neither. So after an UPDATE, an entry that has
or is named as having legs is `legs_unread` until the next list, about 1.2 s. Our own edits and fills cause the same
message; after a mere fill (`LegHints::fill`) only an edit reads, and the filled part's stop waits for nothing. The
list has the change within about 150 ms of Bitunix's answer, so a list or read asked for within 400 ms of a change
(`LEGS_SETTLE_MS`, our own accepted edits included) proves nothing about the legs: an edit reads again, for 2 s in all. An accepted edit stores the leg prices it sent (`hold_sent_legs`), so the next edit repeats those.

While the entry rests, `CoverFilledPart` gives its filled part a sized stop (TEAL-1292, `trading/cover.rs`; the
decisions are the engine's `cover` module, change them there). Bitunix takes no client ID on a TP/SL order, so ours are
known by order ID in memory only, and their mark is put on the listed row as its `client_order_id`. A cancel needs
nothing: Bitunix's own stop appears once the entry has ended, whole or cut, and ours is then cancelled. README
"A stop for the filled part".

Only a cancel of the entry itself ends it: an entry that loses its last attached leg is placed again without legs,
as one that loses one of two is (TEAL-1183). An `order.without_stop` warning, which every host shows, says so once the order is accepted
without the stop loss it had. A command that takes legs off several entries finishes each one's cancel, read and
placement before it cancels the next, so a refused placement leaves the later entries as they were.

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

The REST pending TP/SL list names no side either; a push does, and it is the closing one. `closing_side` takes it
from the position its `positionId` names, else from the push, and never guesses (TEAL-1509). A row whose position is
not known yet keeps the list unproven and asks for the positions; one that a later, fully readable positions list
leaves out too is left out with a warning, so it cannot hold the account's orders back.

Never cancel a TP/SL order to drop one leg: edit it to name only the leg that stays, and prove it from the
pending list; see [`README.md`](README.md#cancelling-one-leg-of-a-tpsl-teal-1104).

Bitunix declares `closing_sized_stops_only_close` (TEAL-1409): a reduce-only stop or take profit with a size goes
out beside an unconfirmed order even when the position read failed or that order may still add, because `payloads`
always names its position's ID. Live on 2027-01-02, in one-way and hedge mode, closing the position removed the
stop, and a new one was refused without the position (30004) and above its size (30038). The engine therefore reads
positions first and cuts the stop to what is open; without a usable read it goes out as asked, and a 30038 reaches
the trader. One of amount 0 covers the whole position and goes out only once a read shows the position open: whether
it takes the place of a whole stop that is already there was not checked.