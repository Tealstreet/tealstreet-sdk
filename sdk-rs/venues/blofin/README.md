# BloFin socket liveness

BloFin's static Unknown-outcome hook emits one `order.outcome_unknown` event for
engine-sealed uncertainty, including frame-fed delivery and transport loss.
Native-decoded and journal-derived Unknowns, such as an ignored native row or a
refused continuation, use the same projection once from the job's single failure
terminal, for the first answer that left the job Unknown. A released call lost in
transport belongs to the engine hook. So does a terminal the job saw as definite
but the engine's journal seals Unknown, such as an already-gone amend cancel, an
unproven cancel row under envelope `0`, or an accepted ID over the engine's field
budget. Neither path changes classification,
dispatch, retry or put-back.

The projection matches NX #9262's closed fields: `command` is
`blofin-<numeric command ID>`, `outcome` is `unknown`, and `request` is the internal
decimal request ID (1–20 digits). `placedOrderIds` contains only 1–32 digit native
IDs; `unknownIndices` contains only recorded Unknown indices in 0–65535. Both are
comma-separated lists capped at 16 entries; whole IDs also stay within the engine's
512-byte string bound. Empty lists mean no such detail was retained. Optional
numeric `status` is emitted only in 100–599. No other fields, native diagnostic
text, URL, endpoint, query, body or signed payload enter this projection.

Both feeds use the engine-managed lifecycle with independent epochs and retries.
Public keeps connect 10 s, idle 20 s, ping 5 s and backoff cap 16 s. Private keeps a 10 s
connection deadline, separate 10 s authentication deadline, ping 5 s and idle 20 s.
Pongs refresh liveness but never extend authentication. Only definitive code 0
login proof enables subscriptions and private financial payload publication.

The public connect deadline must stay well under the engine's 20 s `ws.public_unavailable` wait. At
20 s one hung dial showed that notice before its first retry (TEAL-1226); at 10 s the retry goes out
about 11 s in. BloFin documents one new connection per second per IP, but on 2026-12-26 it accepted six
at once and eight back to back, and one socket carried all 1,030 ticker and funding topics.

The unchanged Primary SessionAuth provider signs a fresh login per current
Opened. The signed login is never an interest or replayed on reconnect. Public
interests preserve refcounts and books5 sharing; sequence gaps request managed
repair. Retirement invalidates books before replacement rows. See
`docs/plans/RUST_BLOFIN_MANAGED_SOCKETS.md` and production-binding controls in
`tests/managed_sockets.rs`. Replay tapes are scripted evidence, not live account
connectivity evidence.

Dispatched writes answered by HTTP 429, 408 or 5xx remain unknown through the
engine journal, regardless of a native refusal body. Native code `429` inside
HTTP 200 is also unknown, including a row with order ID `0` under an
`All operations failed` envelope: it cannot prove that nothing was placed or
authorize a protective put-back. Native rate failures direct the caller to
Check Open Orders and retain the venue code/message as diagnostic evidence.
Reads and documented definitive refusal codes on other statuses are unchanged.
Price-band refusals 102122-102125 (min/max buy, min/max sell) are Rejected
with BloFin's own limit text, such as "Order maximum sell price is 302,471 USDT".
They come back with order ID `0` and were captured live, not taken from the docs table.

A resting limit's price move or resize (an amount equal to the current total
counts as no resize) is edited in place with one `POST /api/v1/trade/amend-order`
carrying only `newPrice` and/or `newSize`, then read back through `order-detail`;
it is never cancelled first (TEAL-29, Sentry ECJ). `newSize` is the new total:
BloFin's docs say that for a partly filled order it "must not be less than the
filled size", and a total at or below the known fill is refused NotSent. Live 2026-12-01 on DOGE-USDT: in-band moves kept the orderId; a
move past the band (`102123`) and a matching post-only move (`102060`, Rejected
for amends only) left the order resting unchanged; that refusal's message ends
with the engine's `POST_ONLY_REFUSED` (TEAL-209).

A limit or market entry sends its attached TP/SL in the plain `tp*`/`sl*` fields only; a
trigger order sends them in `attachAlgoOrders` only. BloFin refuses both forms on one order
(`152612`, since 2026-12-23) and places nothing (TEAL-1216).

An entry with attached TP/SL moves the same way (TEAL-247). BloFin's amend-order
edits "a single limit order" and leaves TP/SL fields it is not sent unchanged.
Live 2026-12-03 on DOGE-USDT (TP 0.07, SL 0.045): in-band moves kept the orderId
and both legs; `102123`/`102122` (band) and `102051` (a move past the stop) left
the entry, its price and both legs as they were. The read-back must show both
legs' triggers as stored, and each present leg's execution price (`tpOrderPrice`/
`slOrderPrice`) and trigger reference (`tpTriggerPriceType`/`slTriggerPriceType`)
wherever the stored order knew them, read from the order or else the
`attachAlgoOrders` entry holding that leg (BloFin may list TP and SL as separate
entries), as the census reads them; otherwise the accepted edit stays unconfirmed. Legacy TS
cancelled and re-placed such an entry, which lost it to any of those refusals;
this is a deliberate parity exception.

An attached leg's own trigger is edited through its level: `amend-order` with
`attachAlgoOrders: [{attachTpslId, newSlTriggerPrice}]`. The plain `newSlTriggerPrice` on the
order is refused every time with `102136` ("Please update the app to the latest version."),
siblings or not, tighter or looser, and nothing moves (live 2026-12-27 on DOGE-USDT, TEAL-1252).
BloFin names the level (`attachTpslId`) in the pending list, order detail and the orders channel;
the level's trigger type, execution price and other leg stay as they were, and the read-back
checks each leg's trigger and stored type. `102067` ("filled, triggered, canceled or does not
exist") refuses this edit alone: on any other amend, the amend-tpsl that drops one leg above all,
it is Unknown and nothing more is sent, since the stop may have fired. VENUE_STATE does not
carry the id, on purpose: a page and its server update at different times, and a page refuses
every write on a version it cannot read. A frame-fed page reads the order first instead.

An `amend-tpsl` puts every leg whose trigger type it omits on `last`, edited or not, and even
for a size-only edit; it refuses a type for a leg the order lacks (`102034`). Each edit therefore
restates a present leg's `mark` or `index` (live 2026-12-27, TEAL-1252). `amend-algo` keeps it.

An attached leg's native cancel target is its entry, so cancelling only the leg
would cancel the entry. A listed inline leg named without its entry is refused
NotSent before any write; named with its entry, it rides the entry's one cancel.
Named beside other orders it stays and the others are cancelled (TEAL-1169). A cancel
BloFin definitely refuses does not stop the ones after it either, and the command fails
naming each order that stayed; an unclear answer or a rate limit still stops the rest.
The docs say amend-order removes a leg whose trigger price is sent as `0`, but how a
removed leg reads back has not been captured, and every native edit here must read back.

Leg edits on a partly filled entry keep the guarded cancel and re-place. Between
the cancel and the replacement the entry is read through `order-detail`: it must
read `canceled`/`partially_canceled` with the fills the replacement was planned
from. A read that is unreadable, unlisted or still resting may predate the cancel
and is repeated up to twice, 500 ms apart; a fill, or a read that never shows the
cancel, ends the edit with no replacement sent.

BloFin reports an amend's result on the orders channel (`amendResult`), so a read
straight after the ack can still show the order as it was (Sentry ETG: accepted
ETHUSDT limit moves read back at another price). A read-back that differs or cannot be
read is repeated up to twice, 500 ms apart, before the accepted edit is reported
unconfirmed. Nothing is re-sent or cancelled.

A move that races a fill is acknowledged (`code 0`, "Order modified") and then failed
on the orders channel (`amendResult` -1); order-detail reads the order `filled` at its
old price (live 2026-12-16 on BTC-USDT, Sentry ETG). That read is final: it is not read
again and reports that the order filled before the edit applied, kind Rejected, with
the accepted write kept in the journal. An order that filled at its new price proves the
edit. Only the edited price or size may read otherwise: an entry whose attached
legs, execution prices or trigger references read otherwise than stored stays an
unconfirmed edit to check, filled or not. An attached leg's edit reads its entry, and the entry filling is not the leg
filling: that read stays an unconfirmed edit to check. The orders channel can also push a transient row showing the new price on the
filled order before the `-1` row, so a frame is never taken as proof of an edit.

An in-place edit whose read-back matches completes with the edited order's id, which
it keeps; a DELEGATED receipt settles an ID-less ordinary amend as Unknown (TEAL-215,
live 2026-12-02). An accepted edit that does not read back reports no id.

A proven edit (ack plus matching read-back) moves the stored row at once: price
or trigger, a size edit's amount, and the tp/sl trigger on every source naming
the edited tpsl order or entry, which the next edit's read-back compares against
(TEAL-216). With the private socket down no frame follows and no census runs, so
nothing else would. Only a row or source still reading what it read when the edit
was planned moves: a frame that changed it meanwhile, such as an edit made
elsewhere landing before the read-back is handled, is newer than the proof. BloFin frames carry no edit sequence: until a frame shows the
latest edit, a frame still reading a (price, amount) the row held before any
unreconciled proven edit is stale. It changes no price, size or source and only
advances fill progress. A frame showing the edit, or any other pair, clears the
fence; a census keeps it only while the row still reads as proven. An entry's
attached leg rows see no frame of their own (the entry's frame moves only its
source), so a leg edit moves nothing once the source reads other than this edit's
own trigger and either differs from what it read when the edit was planned or
was written since (an edit away and back): that write is newer than the proof.
A census since planning counts as a write for every source, including ones it kept
unchanged, so it can block a leg proof that was uncontested; the leg then shows its
earlier trigger until the next census re-derives it (#4024).

Trading validation and compensating writes follow the legacy TS adapter.
Normal split lots and grouped rows do not gain a whole-plan native min/max gate;
legacy partial-placement cases remain known issues. Existing zero-size and
trigger shape/provenance checks remain in the venue driver. Unknown
stored protection references normalize to the TS default `last`, which is
BloFin's own default for a row that reports none, so an edit never moves an
existing stop off its real source.

A fresh standalone or conditional attached stop loss defaults to mark when the
caller omits a trigger source (TEAL-755); take-profits keep last. A standalone
stop or take-profit takes its leg source, then its own `triggerType`, which names
only its own leg. Explicit TP/SL sources are sent for entry brackets; an entry
bracket with no chosen source sends none. A replacement, with or without a stored
source, keeps master's `last` for a source it cannot carry over.
Order snapshots and private stream rows publish the venue-reported sources,
including on an entry's attached legs, so an edit carries a reported mark. A
TP/SL leg's source is only its per-leg field: live (2026-12-18, DOGE-USDT), the
`orders-algo` push for a mark stop read `slTriggerPriceType` `mark` beside a
generic `triggerPriceType` `last`. A later stream or snapshot row that omits an
unchanged leg's source keeps the one that leg's own latest row reported; a
carried source is not read-back proof for an edit. A guarded replacement's cancel
must clear every one of master's own reference for the leg (a carried copy reads
as last), the reference the replacement sends, and last when the entry's source
was carried, at planning and at the final send. A merged leg sends
`last` for an unrecognised source. See
[BloFin's trading API](https://docs.blofin.com/index.html#trading).

Once an entry is fully filled BloFin replaces its attached leg with a TP/SL order under
a new `tpslId`, with no client id. `sourceOrderId`, on the census and the
`orders-algo` stream alike, is the only word of which entry it came from (live
2026-12-27, TEAL-1252), so the row publishes it as `parentId` with `stopScope`
`standalone`, as Orderly's do: Auto SL knows the stop of an entry it sent and places
no second one, while the stop stays the position's own, with its own edit and cancel.
OKX needs no such link, as its legs are separate orders under client ids derived from
the entry's. A row with no `sourceOrderId` is never matched to an entry by
price or size: Auto SL then treats the stop as the trader's. One that carries an `orderId` instead (not documented,
never seen live) names that order as `parentId`, without `standalone`. TS published neither field.

PARITY-EXCEPTION (AGT-46): TS refused reduce-only triggers; the port sends them
on order-algo with the documented string `reduceOnly: "true"` and lists reduce-only
trigger rows as reduce-only Conditionals. Close-only and non-GTC triggers stay refused.
Whole-position trigger rows (`size: -1`, AGT-46 follow-up #3740) retain native
provenance but publish `amount: 0`, `remaining: 0`, `close: true`; their trigger-time
quantity is not inferred from a potentially stale position snapshot.
Split allocation also follows TS: round equal lots and append the rounded native
remainder. For amount 11/12 with maximum 5 and step 1, the payload sizes are
`[3,3,3,1]`/`[3,3,3,2]`, including TS's quantity shortfall. Rounding can also
overshoot: amount 6 with those bounds yields `[3,3,1]`.

`WritePlan` reports per-element outcomes without selecting execution policy.
Cancelling one leg of a TP/SL order never costs the other one (TEAL-1547). An `amend-tpsl` with that
leg's trigger at `0` takes it off; the order is never cancelled and placed again for it, which left the
position without its stop for 0.7 s and more (live 2027-01-01, XRP-USDT). Legs of several pairs cancelled
together each go as a part of their own (`shared_cancel`). `trading/leg_removal.rs` reads what follows:

- **Accepted** is not proof (TEAL-868): only a read without the removed leg, and with the kept one, ends
  the removed leg's row and drops it from the kept leg's source. A read that still lists both, or fails,
  is repeated up to twice, 500 ms apart; then the cancel fails as unconfirmed and both rows stay.
- **Refused**: BloFin's list is read once. Both legs there: they stay, and the cancel fails saying so.
  Only the leg to remove there: the order is cancelled. That leg gone, or the whole order: done, and a
  whole order's end is read from its history. An unread list sends nothing more. `102034` is such a
  refusal: the amend restates the kept leg's trigger type, and BloFin took that leg off before.
- **Accepted, but neither leg listed**: `orders-tpsl-history` shows the legs an order still had when it
  ended (live 2027-01-01). The kept leg missing there was taken off on BloFin itself and is never placed
  again, nor is one of an order that fired (`effective`). A kept leg that was still there is placed again
  once, with the price and size of that past row and for no more than the position read next holds, and
  the trader is told. Both legs in it mean the whole order was cancelled elsewhere: nothing goes back. If the
  history stays unclear, only a stop goes back, and only when a fresh list shows no stop on that side. A list
  that leaves out a stop still resting there would get a second, reduce-only one beside it.

A frame sent before a proven removal does not bring the leg back, and a frame moving the leg after
the removal was planned is newer than the proof.
A cancel that removes a TP/SL leg it puts back (the held opposite leg a
full-position placement merges) is re-checked when it is
released: the kept leg must still be open on the same side at the same trigger, size
and caller, in the same position, with the same source and execution price. Otherwise
the cancel is refused before it is sent (TEAL-868). A row that already ended keeps its
status when the cancel is issued, so the check sees it. Each cancel chunk checks the
legs it and the chunks still queued remove; an earlier chunk's legs already read
cancelled. Each chunk's put-backs go right after it, before the next chunk, so a later
chunk's refusal or failure leaves the earlier legs restored. Cancel chunks go in
master's order and placements in master's order, interleaved: a placement goes once
every chunk up to the one whose legs it puts back has gone, and a chunk never overtakes
an earlier one. A replaced plain order's read-back follows its cancel, before any
put-back, after the same pause master leaves it: every later chunk's pause. Cancel bodies stay master's byte for byte. When a full-position merge's held
opposite legs fall in different cancel chunks, its first chunk is treated like a chunk
that failed in master's order: the chunks before it go as master sends them, it and
every later chunk are withheld whole, with each merge that needs one of them, and
placements that put no held leg back still go. Every ending of the command then names
the withheld symbols, beside any venue error; when only withheld work remains, nothing
is sent. When the command stops early (a later chunk's kept leg changed, at issue or at
release, or BloFin refuses a chunk or a placement outright), every queued placement that
needs no unsent chunk still goes, in master's order: independent orders, and put-backs
whose held legs BloFin acknowledged cancelling: every row of an envelope-0 answer, as
master's success path reads it, and
the accepted rows of a partly refused chunk. Only
placements needing an unsent or refused cancel are dropped. An unknown outcome sends
nothing more. Every ending of a command that cancels held legs or withheld merges gives
one account, composed from the job's own journal as it ends (`Job::account`): the withheld
merges, each definite refusal the journal settled with its reason, then every order never
sent. A placement row is named by its symbol (BloFin refused it, or it never left: refused
at release, unprepared, unsigned or over the host's request budget, which always settles
`NotSent`); a cancel row by its reason alone. BloFin's text enters every reason through
`venue_reason`: spaces and trailing stops trimmed, and "code N" when nothing is left. An
accepted or unknown row is never named, nor is an amend's refusal. The
engine-sealed unknown terminal (staged through `present_plan_failure`), BloFin's own
unknown and definite terminals and the preflight terminal all use it;
`every_terminal_names_each_failed_and_unsent_order` checks it over each fault at each
request attempt, against the terminal's journal.

An unknown cancel row is not a refusal: it halts the job as unknown. A reply that misses, repeats or
misnames a row proves none of its refusals, so those rows settle Unknown too (TEAL-994). A `PlaceOrders`
merge keeps master's put-back even after a refused cancel, since its one row also carries the caller's
new leg and a duplicate beats no stop.

This fencing and ordering keep a two-part invariant against the master it replaced
(TEAL-868): every request is one master plans and sends on its success path for the
same plan, with the same body; and the position is never left with fewer protective
orders than master would leave. Cancelling one leg of a pair is the exception, above.

Fallback steps are registered in the same journal, while unused branches remain
notSent. Master's original-order protective put-back requires a proven refusal
and no accepted replacement IDs: protective put-back kept per Sam's decision,
SPLIT_PLAN_INVARIANT.md exception 2.
Its planned and dispatched effects use the same journal. Accepted cancels, settings and amendments use
`Applied` with known target references. Cancel targets never become created IDs;
engine classification, reconciliation fences, custody and signing remain intact.

After-failure dispatch follows the legacy TS envelope/message rules: normal
batches stop on a non-success row message; TP/SL children and normal/TP-SL
cancels continue after definite row refusals under envelope `0`. Trigger row
failures and failing envelopes stop. A TP/SL row refused under envelope `0` (code
`102014`, `tpslId:"0"`) still lets the rest go, then fails the command with BloFin's
reason instead of an empty success (TEAL-954). On `order-tpsl`, an exact
`102114` in an HTTP success reply to a size `-1` placement proves a duplicate
refusal only when there is no acceptance evidence or conflicting row identity
(TEAL-969). A TP/SL placement acknowledgement requires the exact submitted
`clientOrderId`. A partial-success batch retains each confirmed, correlated
placement in the journal, even if another row has no usable order ID.
A put-back definitely refused (a row under
envelope `0`, an error envelope or HTTP refusal, or refused before release) after BloFin
cancelled its held leg leaves that leg gone unless another accepted put-back carried it.
Every definite terminal then keeps its account, adds the gone note once and marks the error
unprotected; an unknown one, engine-sealed or not, adds the note only.
`WritePlan::record` only reports outcomes; it neither validates payloads nor grants or
refuses dispatch.

PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08; Sam to verify,
doc #3355). The shared engine halts further writes for the action after a genuine
Unknown, even where TS ignores that row. No automatic retry or continuation is
allowed. Definite refusals retain the TS dispatch rules above.
Active recording tests in `tests/after_failure.rs` pin each affected path,
including native lots, grouped batches, protective children, cancellation,
replacement and sibling compensation. Failures retain placed IDs and indexed
Unknown/notSent outcomes, show "We couldn’t confirm this change. Check your open orders before trying again."
(a setting command ends "Check the setting before trying again." instead), and emit an Unknown telemetry event. The engine fence remains unchanged.
Engine-sealed HTTP Unknowns retain the same telemetry through the venue's
retirement/reconciliation callback, without routing the reply through its decoder.

Unknown native placement codes, including internal errors and duplicate client
IDs, also remain unknown under an `All operations failed` envelope with order
ID `0`. They cannot authorize a protective put-back. Uncertain placement rows
direct the caller to Check Open Orders; native diagnostics remain available.
Missing or contradictory success row codes also cannot authorize put-back.
Unknown cancellation rows and top-level placement/cancellation failures use the
same uncertainty guidance while retaining their native diagnostic evidence.
Only documented native refusal codes can authorize put-back; no synthetic text
marker is accepted from the wire. Blank, missing, and malformed write replies
remain unknown and direct the caller to Check Open Orders.

Leverage, margin-mode and position-mode writes use the same uncertainty guidance
when a native setting response proves neither success nor refusal, including a
blank code in HTTP 200. They retain native diagnostics, leave local settings
unchanged and never resend the POST. Documented setting refusals still name the
setting and its actual code/message.

BloFin answers `set-position-mode` with code `400` "Bad Request" for every body
from a Tealstreet key, including `{}` and an invalid mode, while `set-margin-mode`
and `set-leverage` on the same key validate parameters (`152001`). A live probe
on a flat account with no orders showed this on 2026-12-03 (TEAL-230). The
request is the documented shape. The refusal is BloFin's, not the request's or
the account's open exposure. That exact top-level answer (HTTP 200, code `400`, "Bad Request")
therefore tells the user to change position mode on BloFin and reload; any other
code-400 reply, including a nested row, keeps its native text. The outcome stays a refusal and the native
code/message stay in the journal.

Every failed write uses the dispatched attempt's classifier verdict before
choosing journal text or a fallback. Internal errors, blank codes and unlisted
codes retain Unknown guidance on HTTP 200 and HTTP 400, including native edits
that remove one combined TP/SL leg. An uncertain replacement or put-back never
authorizes another POST or claims the position is definitively unprotected.
This also applies to row-level errors under a success envelope: a blank row
code with unexpected failure text cannot acknowledge a cancel or native edit.

BloFin renders terminal write failures and warnings after the engine journal
chooses the final classification. Unknown writes always say Check Open Orders,
including transport loss and timeouts on settings, native stop edits, and combined
TP/SL leg removal. The original diagnostic remains in the message or native
diagnostic fields. Definite refusals keep their wording; an unknown response
never permits another POST. The trading table covers these failures for every
write path, including replacement and put-back dispatches.

Placement and cancellation batches classify envelope uncertainty before trusting
any row. Internal, blank, unlisted and rate-limit error envelopes make every row
Unknown, even a matching refusal, acceptance or already-gone row. They apply no
row acknowledgement to the Store and cannot authorize put-back or replacement.
Success code `0` and aggregate status codes `1`/`2` retain their row semantics.
Normal placement batches attribute rows by exact `clientOrderId`. Confirmed
rows survive shortened or reordered replies, and unmatched requests stay Unknown.
Repeated acknowledgements for one placement keep its ID once. Conflicting rows
for one client ID leave that placement Unknown. Unattributed rows make the batch
Unknown and stop serial dispatch while keeping confirmed placements.
An uncertain error envelope emits one `order.outcome_unknown` event alongside
the existing logical child-failure report and its per-element journal.

A row a snapshot dropped while it was open (`Store::lost_order`: a census that
omitted it, or a page engine's later source snapshot) is cancelled from that kept
copy by its own symbol and the route the copy proves (AGT-394, TEAL-289): an
order on `cancel-batch-orders`, a trigger (a Conditional, whose id is its algoId)
on `cancel-algo`, a standalone TP/SL leg on `cancel-tpsl` by its tpslId. A leg
attached inline to its entry, unless its entry is cancelled with it, a placement
still creating, and one leg of a tpsl whose other leg is still held, unless both
are cancelled together, stay refused: `cancel-tpsl` would end the other leg unasked.
Each native target carries one cleanup set, whichever route the request names first
(a listed row, a placement acknowledgement or a kept copy): its listed rows, the
requested kept copies routed to it, for an entry its own kept copy and the kept legs
attached to it inline, and for a tpsl the kept copies of its legs. An accepted cancel
or an already-gone answer (`1000`, `102068`) ends that whole set, answering as for
a listed row; an Unknown answer keeps all of it and is never resent. A copy is
never marked Canceling or reopened.

**Already gone.** `1000` is documented as already cancelled, and is that proof unless its text is the
"filled, triggered, canceled or does not exist" one, which `102068` and `500` carry too. That text says
only that the order ended, so a plain cancel then reads it (TEAL-1262, `src/gone_order.rs`): `order-detail`,
`orders-tpsl-history` or `orders-algo-history`, by its id. A leg attached inline counts as cancelled only when
its entry's `order-detail` says cancelled with a zero `filledSize`. See "A cancel that finds its order already gone" in `sdk-rs/README.md`.
An id with no row, acknowledgement or routable copy is refused NotSent and never
guessed onto a symbol: "Open orders are still loading" while the store's orders are
unloaded, otherwise "isn’t among your open orders". BloFin does not answer
`CancelOrdersWithSymbols`, so a named cancel is refused before planning.

## Cancelling a partly filled entry (TEAL-1292)

BloFin has no working stop for a partly filled entry, and cancelling the rest drops the stop it was placed
with (live 2026-12-27; `docs/plans/callers/teal-478-attached-stop-scope.md`). After a whole fill it lists one
stop for the entry's size, a new order naming its entry. So `CancelOrders` gives the filled part a stop first.
The engine's `cover` module (`sdk-rs/engine/src/cover.rs`) decides and words it, as for Hyperliquid;
`src/trading/cover.rs` holds BloFin's reads and writes, all on the cancel's own Plan:

1. Orders that need nothing go at once. A limit entry whose row carries a stop, or whose row or source this client does not
   have, is read first: `orders-pending` for its instrument, and, when something has filled, `orders-tpsl-pending` and
   `account/positions`. An entry that list leaves out is read by its own ID (`order-detail`): 0.2 s after a fill the list was still
   empty (live 2026-12-27), so absence proves nothing. The larger of the read and streamed fills counts.
2. The filled part gets one sized reduce-only `order-tpsl` at the attached stop's price, with that stop's
   margin mode, position side, trigger source and execution price, never larger than what is held and not
   already covered by a sized stop at least as near. A whole-position stop on that list is enough wherever it
   stands: BloFin's carry no owner, so it may be auto stop loss's own.
3. The entry is cancelled only once `orders-tpsl-pending` shows that stop by its ID.
4. `order-detail` then says how the entry ended. More fills during the cancel get their own stop. An entry
   that filled whole (its cancel then answers "gone", or is accepted) keeps BloFin's own stop, and the separate one is cancelled once
   BloFin lists a stop naming that entry (`sourceOrderId`). Until then both stay and the trader is told; the filled part never has none.

Each read is asked again every 500 ms, ten times at most, also when the call itself failed; other BloFin commands wait behind it. A stop that is
refused, unconfirmed or never listed, or a read with no answer, **holds that cancel**: the error contains
`CANCEL_HELD`, the other orders still go, and an unknown stop is never sent again. `CancelOrdersWithoutStop` is the
trader's "cancel anyway". A stop named beside its entry, and a symbol cancel, give the stop up. An entry cancelled in part
elsewhere raises one warning when its filled part is held with no stop. Pins: `tests/filled_part_stop.rs`.

### While the entry still rests

`CoverFilledPart { id }` (`coverFilledPart`) places the same stop without cancelling the entry. It is safe to
repeat: each call reads the entry, its stops, their history and the position, and places at most one stop for what
is not covered yet. The engine never sends it by itself: the holder of the account's Auto SL lease asks
`filledPartsDue` when one is due (rules in the Hyperliquid README's section of this name) and sends it. That is the
hosted resident or the web page.

- Its `clientOrderId` is the 16-character default BrokerID, `f9`, a hash of the entry's ID and a random rest. Any
  client can tell from BloFin's own rows what the filled part was given.
- One the trader cancelled (`orders-tpsl-history`, the newest 100 of the instrument, asked at most once a minute per
  entry, and at once when one of ours leaves the list) still counts as given, so none is put back. A definite refusal does not
  count. One whose answer was lost follows the Hyperliquid README's rule: it counts until both lists miss it twice, 60 s
  apart. BloFin refuses a request signed longer ago (152405), and a full page of 100 may leave a stop out.
- One of ours that **fired** is looked at again: it can meet the rest of the trader's own order, which counts as
  filled while the position stays. What it left open gets one more stop, once, and only while the price has not
  reached it; otherwise the trader is told what is still open without a stop.
- Extra stops, a closed position and a stop that goes right after an extra one follow the Hyperliquid README's rules too.
- A whole-position stop on the list means nothing is placed.
- Once the entry has filled whole and BloFin lists its own stop (`sourceOrderId`), the separate ones are cancelled.

### Editing an attached leg of a partly filled entry

BloFin cannot make that edit in place, so the entry is cancelled and placed again for the rest, and its stop now
covers only the rest. The filled part first gets a stop at the edited price, listed before anything is cancelled;
a separate stop it already has moves there instead. If that fails, the edit is not sent and the error says so.

## A write without an answer (TEAL-1372)

An account's commands go out one after the other, but a close, a stop, a target or a cancel passes one
that nobody has answered. The rule is shared: `sdk-rs/README.md` "What may pass a write without an
answer". What is BloFin's own:

- `Trading::jobs` holds the commands under way, each found by its command ID or its Plan. A callback
  takes its own job out and puts it back; none may ask for "the" active one.
- **The two legs of a whole-position order never cross**, nor do a move or a cancel of one of them, since
  BloFin keeps both in one order. `Blofin::work` gives them one shared name per side.
- A cancel that first gives a filled part its own stop holds its coin until it has ended: a close beside
  it would change the position that stop is sized by. The cancel itself still passes an opening.
- At most four commands are under way at once. BloFin allows 30 trading requests in 10 seconds per user.

`closing_orders_only_close` (TEAL-1409) is `true` only while the account is known to be in hedge mode.
Measured there on 2027-01-01: a close without a position is accepted and cancelled at once, a stop without
one is cancelled when its price is reached, and a stop twice the size of the position closed only the
position. One-way mode was not measured, so a new stop beside an unconfirmed order is still refused there.

## A cancel that finds its order already gone (TEAL-1279)

"Already gone" (1000, 102068, or 500 with BloFin's "does not exist" text) can mean the order
filled. The engine reads the open orders once and new orders on the market go ahead meanwhile.
An order that opens a position stays listed as `Canceling` until that read, so hosts keep
counting its risk. A stop, take-profit or reduce-only order is removed at once: it adds no risk,
and a new stop must not merge with one that is gone. An edit's own cancel is unchanged.

## Stale request timestamps (152405)

BloFin refuses an `ACCESS-TIMESTAMP` more than 60 s behind its clock with 152405,
before processing. Every request is signed at dispatch, so a 152405 means the
signed request was held before delivery (typically across device sleep) or the
host clock was off. Reads report it as that refusal, with its venue code, instead of a missing
list, and keep their existing retries, each freshly signed. A write's 152405 proves
only that the late copy was refused: a host resend after sleep can follow an earlier
delivery that executed. Writes therefore stay Unknown, with check-open-orders guidance
naming 152405, are never resent, and halt a TWAP. Startup still treats it as transient.
BloFin documents no server-time endpoint; protocol time stays the host's
synchronized clock (TEALSTREET-NEXT-E6R).
