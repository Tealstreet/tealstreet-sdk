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
Public keeps connect 20 s, idle 20 s, ping 5 s and backoff cap 16 s. Private keeps a 10 s
connection deadline, separate 10 s authentication deadline, ping 5 s and idle 20 s.
Pongs refresh liveness but never extend authentication. Only definitive code 0
login proof enables subscriptions and private financial payload publication.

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

An entry with attached TP/SL moves the same way (TEAL-247). BloFin's amend-order
edits "a single limit order" and leaves TP/SL fields it is not sent unchanged.
Live 2026-12-03 on DOGE-USDT (TP 0.07, SL 0.045): in-band moves kept the orderId
and both legs; `102123`/`102122` (band) and `102051` (a move past the stop) left
the entry, its price and both legs as they were. The read-back must show both
legs' triggers as stored, and each present leg's execution price (`tpOrderPrice`/
`slOrderPrice`) and trigger reference (`tpTriggerPriceType`/`slTriggerPriceType`)
wherever the stored order knew them, read from the order or its first
`attachAlgoOrders` entry as the census reads them; otherwise the accepted edit
stays unconfirmed. Legacy TS
cancelled and re-placed such an entry, which lost it to any of those refusals;
this is a deliberate parity exception.

An attached leg's native cancel target is its entry, so cancelling only the leg
would cancel the entry. A listed inline leg named without its entry is refused
NotSent before any write; named with its entry, it rides the entry's one cancel.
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
edit; as on master, the proof applies only the edited row's price or size and closes
nothing, and the census it asks for at once closes the order and its legs. Only the edited price or size may read otherwise: an entry whose attached
legs, execution prices or trigger references read otherwise than stored stays an
unconfirmed edit to check, filled or not. An attached leg's edit reads its entry, and the entry filling is not the leg
filling: that read stays an unconfirmed edit to check. As on master, it checks the other leg's
trigger only when the stored order has one. The orders channel can also push a transient row showing the new price on the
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
elsewhere landing before the read-back is handled, is newer than the proof. As on master,
such an edit is still reported done: only the store keeps the newer frame's state, since a
failure would invite a retry. BloFin frames carry no edit sequence: until a frame shows the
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
stored protection references normalize to the TS default `last`.
Standalone and conditional attached stop losses default to mark when the caller
omits a trigger source. Explicit TP/SL sources are sent for standalone stops
and entry brackets. Cancel-and-replace that preserves a conditional entry’s
attached stop or a whole-position stop requires its known trigger source.
The in-place TP removal can still run when its cancel-and-replace fallback
cannot preserve the stop.
Order snapshots and private stream rows publish venue-reported sources. A private
update inherits no leg or field from an earlier row and removes no leg: only the
census removes one (see Protection updates). A protective edit copies verified
sources into the store; newer conflicting observations keep the proof out of the store
but the edit is reported done. As on master, only a read-back of `canceled` or
`order_failed` reports the order no longer open: a stream frame that ended the order,
or named a caller after dispatch, never fails an accepted edit. A read whose only row for
the id names another explicit caller, or a stored copy now naming another caller, is
never applied: the edit is reported done and an immediate census reconciles the order. A terminal readback
with the edited terms can still prove the edit. See [BloFin's trading
API](https://docs.blofin.com/index.html#trading).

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
The existing native amendment fast path retains its cancel/re-place fallback
for a surviving TP/SL sibling after a definite refusal. An accepted removal its read
cannot prove is reported unconfirmed and never releases that cancel (fail-closed).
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
failures and failing envelopes stop. `WritePlan::record` only reports outcomes;
it neither validates payloads nor grants or refuses dispatch.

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
An id with no row, acknowledgement or routable copy is refused NotSent and never
guessed onto a symbol: "Open orders are still loading" while the store's orders are
unloaded, otherwise "isn’t among your open orders". BloFin does not answer
`CancelOrdersWithSymbols`, so a named cancel is refused before planning.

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

## Protection updates

The instrument and native order family are part of the order identity. A
conflicting census row preserves the stored order and leaves its market
unproven for write reconciliation. A conditional amend requires conditional
readback even when a native TP/SL row reports the same algo ID.

Every row is read as sent, as on master: nothing is inherited from an earlier row.
A trigger or execution price that is null, blank, omitted or malformed text reads
0: a trigger of 0 means no leg, and an execution price of 0 means market (`-1`)
when the leg is placed again. A bool, array or object price or size fails its row:
the feed skips it with a `row.skipped` error ("Malformed BloFin order row; retaining
known order") and keeps the known order, and the census rejects it. The feed
and the census take a trigger from the row when it is above 0, otherwise from the
first `attachAlgoOrders` entry; the amend read-back takes any non-zero row value
first. BloFin's `orders-algo` trigger push, which sends top-level nulls beside its
attached legs, therefore reads its legs from the attachment. An empty, null or
absent list gives none. That push also names the trigger's own algoId as its
`tpslId`; such a row is the trigger order, never a native TP/SL order.

The private feed never removes a leg, as on master: a row adds or updates only the
orders and legs it maps, and a leg it no longer shows stays, with its price and
trigger type, until the next census. A frame never rewrites an entry's attached leg
sources: those, like the legs, change only in the census, which clears a leg that
reads 0. A native TP/SL order's census row never changes its entry: the entry
follows its own row. A working census row that maps to no order keeps the stored
copies its own ids name and leaves its market unproven. A row without its margin
mode or position side records them as missing, so a replacement that needs them is
refused before anything is sent. A conditional row without its order type and a
positive trigger maps to nothing. A complete terminal TP/SL row seen first keeps a
delayed live replay closed: a tagged one for its own caller, an untagged one only for
an untagged replay, never another tagged generation. A live ordinary row whose size reads 0 (omitted,
null, blank or malformed text) maps to nothing either, so the known order stays. A
native TP/SL size that reads 0 is whole-position protection.

Removing one leg in place is proven, as on master, by the kept leg still reading a
positive trigger; nothing is closed, and the removed leg waits for the census. A definite native refusal permits cancel-and-replace only while the
surviving leg still matches the planned size and protection source at HTTP
release. Each explicitly confirmed cancel restores its surviving leg before the next
chunk. A partial cancel or failed restoration drains only the remaining
confirmed restoration work and reports the failure. An inline edit that would cancel a partly filled entry requires its
reported stop source before replacing the entry.
