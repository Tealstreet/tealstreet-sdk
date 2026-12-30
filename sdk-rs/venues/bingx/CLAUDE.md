# BingX agent notes

An unread or BingX-refused position mode is unknown, never one-way: any write that picks a
side or `reduceOnly` goes through `Trading::needs_mode` (TEAL-1164, README "Position mode").
Commands share one read in flight; a blank answer is read once more, then the stored mode stands.

Protective amend admission preserves the guard's `PROTECTIVE_AMEND_REFUSED` cause
alongside `invalidInput` / `notSent` so callers can warn based on the typed refusal (TEAL-784).

BingX swap LIMIT price moves use `cancelReplace`, which has no mode that keeps the original
when the new order is refused. Quantity bounds and `tradeMinUSDT` are refused `notSent` first;
a reply that cancelled and names the new order failed is a refusal, not Unknown, and other
backend refusals say the order may have been cancelled and end Unknown, so the orders are
re-read (TEAL-32). See `sdk-rs/venues/bingx/README.md`.

Cancelling an unfilled single-lot BingX bracket entry also cancels its linked TP/SL legs
(TEAL-179), as on OKX; a partly filled entry keeps them. BingX keeps `clientOrderId` on
LIMIT/MARKET only, so legs are found by the order ID placed with, else by the symbol's open
orders (ET2). Link and failure rules: `sdk-rs/venues/bingx/README.md` "Entry-cancel TP/SL cascade".

VENUE_STATE v6 carries native placement links and pending linked legs across engine
handoffs (EYJ); accepted entry price replacements keep their link only with
`ONLY_NEW`/`ONLY_PENDING`. Unrestricted replacements retain unknown lineage across
refresh/handoff and only probe/name possible legs, never cascade them. Complete stream
omissions preserve REST-confirmed attachment absence (F06/DZG), while incomplete or
invalid evidence still requires a fresh open-orders read. Omission carry is only for
LIMIT/MARKET without exact native replacement provenance; zero-price LIMIT fences.
Imports never evict local links and retain pending placements across omitted frames;
an empty probe cannot settle pending placement. See the README amendment section.
A stream row that newly fences an open order's price moves triggers one prompt
open-orders read on the data source (F51), never per routine update or in a loop.
Exact native leg IDs still cascade under lost-lineage uncertainty, but never
override explicit pending legs or the transported pending-overflow bit.

Placement links also survive an engine restart (TEAL-501): the engine exports them as
scoped restart state and the web page engine keeps them per account in localStorage, one
record all its tabs merge into. Other scopes and unreadable records apply nothing; a bracket
leaves only once its entry and legs are known closed, and stays removed. A dead engine leaves
the last record. A failed cancel's error and report carry the restore result and leg counts, never IDs. See README "Bracket links across an engine restart".

BingX sent cancel/amend invalid-input diagnostics carry only closed request shape;
its bounds and replacement-provenance semantics live in `sdk-rs/venues/bingx/README.md`.

Confirmed stop moves transport bounded native-ID supersession chains; only a
complete consistent chain with its final native link resolves a pending move.
Pending placements and probe generations carry market scope; missing/conflicting
scope and proof overflow remain conservative. Versions 1–5 still import without
the new authority. See README's VENUE_STATE contract (TEAL-374).
Resolved proof chains compact at capacity, and proofs age with their retained
or pending leg client. Routine confirmed moves must not exhaust global pending
capacity; aged identity replay remains a per-client ambiguity.
Proof membership uses per-query sets to avoid nested proof scans during import.

Orders are limited to 10 a second per UID, so scaled orders are spaced by `order_limit` on both products.
Spot reads its balance and open orders once, after a command's last write (`Run::unread`), never
after each leg (TEAL-1219). BingX also caps open orders at 200 a contract.

A moved stop or take profit whose replacement BingX definitely refuses puts the original
back once at its old trigger (protection Restored, TEALSTREET-NEXT-EK1), and so does one that
never left (`Run::put_back_unsent`, OKX's rule); #3828's "no put-back" still holds for unclear
outcomes and TP/SL links seen during the move; a row the stream only dropped is read once first,
except after an unsent replacement: the engine admits no read there, so nothing goes back. Replays send an enabled
`stopGuaranteed`/`priceProtect` as a string and leave a disabled one out: BingX types them as
strings, and the replayed JSON boolean drew 109400. TypeScript has no flag replay or put-back.

The Spot public socket always subscribes `BTC-USDT@ticker`, followed or not, because the
data-silence limit watches only that stream (TEAL-1312; same reason as Binance Spot's ticker
connections). An unfollowed BTC price is recorded as received but never written to the store.
