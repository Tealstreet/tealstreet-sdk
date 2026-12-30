# BingX perpetual swaps

A protective edit whose final check finds no positive position on the closing
side ends `invalidInput` / `notSent` with `PROTECTIVE_AMEND_REFUSED` and asks
the user to refresh positions (TEALSTREET-NEXT-EQQ). It sends no cancellation
or replacement. Missing state never authorizes the edit.

The independent native/fixture-only `bingxspot` variant is described in [BingX Spot](SPOT.md).

A typed sans-I/O venue for `safe-cex-engine`, supporting stablecoin-margined
perpetual swaps. Public snapshots replace every supplied depth level; the
internal public feed sends descending asks, which are sorted before delivery.
Account polling supplements the private stream. Listen keys recover separately
from socket liveness, with epoch guards on old requests and timers.

REST open-order rows with readable identity, symbol, side and quantity remain
visible and cancellable when optional fields fail to parse. Diagnostics name
the malformed fields without their values. Degraded rows do not authorize
amendments or clear uncertainty fences; a clean snapshot restores metadata.
Private execution frames retain their strict decoder.

The [official private stream schema](https://github.com/bingx-api/api-ai-skills/blob/main/skills/swap-ws-account/api-reference.md)
uses `li` for a TP/SL child's parent order ID; REST uses `parentOrderId`.
Both names retain the full string identity. Observed parent/group links and
attached TP/SL fence replacement of the child and its parent for the session.
Incomplete stream rows still record positive linkage before financial mapping.
REST rows likewise retain readable links and TP/SL prices before display recovery,
snapshot admission or terminal suppression; they grant no amendment authority.
Unreadable attachment fields retain unknown protection; only readable empty
metadata can prove absence and release a replacement.
Missing stream reduce-only and close-position flags retain observed values.

The stream omits REST attachment metadata. Its absence is unknown, so a price
move requires a subsequent readable REST snapshot before cancellation or
`cancelReplace`. A known native attachment refuses replacement even after later
omissions. Quantity-only LIMIT edits use native `/amend`, retaining venue
protection. Pending price edits recheck unknown/linked evidence before the first
write and at final transport release. After a proven cancellation, late linkage
cannot veto the captured replacement. A placed replacement with unconfirmed
attachments explicitly asks the user to check TP/SL and retains its accepted IDs
and write outcomes. `VENUE_STATE` v3 carries these fences and
attachment knowledge to frame-fed consumers; older state cannot prove absence
or clear an existing unknown fence by omitting its row.
Confirmed terminal rows retire unknown attachment evidence after any active
amendment settles; observed native links remain fenced for the session.
Sparse terminal metadata and suppressed replays follow the same retirement.
An active frame-fed amend retains its uncertainty and TP/SL warning when its
independent data source retires the original row; omission is not absence proof.
When that bare omission is the only evidence and `cancelReplace` succeeded, the
command signs one Query Order read of the ORIGINAL order (5 s bound) before it
settles (TEAL-510). A closing limit or stop moved by cancel then place earns
the same read after its placement succeeds (TEALSTREET-NEXT-F8G). Only a row that meets the open-orders absence rule (same id,
complete metadata, no parent, group or non-zero TP/SL) clears the warning. A take profit
or stop may name a parent: BingX's `li` is the entry it belongs to, not TP/SL on it, and
the row that closes it is often the first to carry it, so that link neither warns nor
fences the closed order. That
rule does not ask whether the order could be replayed: a stop's re-read row is
CANCELLED and carries BingX's `positionID`/`stopGuaranteed`, so judging it by the
replay rule kept the warning on every stop move (TEALSTREET-NEXT-F94). A
refusal, foreign or partial row, failure or late reply keeps it. The kept warning names its
cause in closed words before "check TP/SL" (TEALSTREET-NEXT-F94): the re-read's HTTP
status class (never the number, which host health patterns read) or BingX code, an
unproven row, a failed or late read, protection seen or left unknown during the change,
or an unknown link to its TP/SL orders. Outcome, severity and IDs are unchanged; a few
rarer paths (fences, child protection, an unqueued read) still give the plain text.

A limit move that saw TP/SL on the old order, during the change or in that re-read, signs
one Query Order read of the NEW order instead of only warning (TEAL-1261; 5 s bound, never
repeated). The move sends no `stopLoss`/`takeProfit`, and BingX does not document what
becomes of the old order's. Both legs on the new row clear the warning. Both fields present
and empty, as BingX's own example row shows them, say the order no longer has its TP/SL,
unless an open TP/SL order names either order or this client placed, or may have placed, separate legs for it. One leg keeps the warning and names that leg, because
which legs the old order had is not known. A missing or blank field, another order's row, a
refusal, a failure or a late reply keeps the "check TP/SL" text. A stop's move is left out:
its link to its own entry reads like TP/SL and would make that claim false.

Price amends
declare the read role for this, so their mark and band prerequisites use
`preflight_public_read_context` and stay unsigned.

A placement with `close: true` reduces exactly as `reduceOnly` does: hedge mode
names the held side (`SELL`/`LONG`, `BUY`/`SHORT`) and one-way mode sends
`reduceOnly`. Sending it as opening would open a second position, and BingX
refuses that for its margin (`101204`). Stops with `close` keep `closePosition`. A
full-position `STOP_MARKET`/`TAKE_PROFIT_MARKET` read over REST (quantity 0, `closePosition`) records exact native
provenance like any other stop, so its trigger moves; the replacement resends
`closePosition` and its native flags with the held opposite position's size as
`quantity`, which swap requires beside `closePosition` as placement sends it.
Without that position it is refused before the cancel (TEALSTREET-NEXT-F51).

Hosts connect directly to REST `open-api.bingx.com`, internal public WebSocket
`ws-market-swap.qq-os.com`, and private WebSocket `open-api-swap.bingx.com`.
Gzip/deflate frames are inflated by the browser/Worker/native transport before
entering the core. No Tealstreet proxy/tunnel is used. Browser REST requires
permitted CORS egress or a transport on a server/Worker; API allowlists must
include that host's direct egress IP. The internal public host is not BingX's
documented public protocol and remains a deployment dependency for TS parity.

Only a POST, the one request with a body, declares `Content-Type: application/json`.
GET, PUT and DELETE (Spot and listen-key renewal included) send no Content-Type, as
BingX's reference client and the legacy TS wire did. BingX binds a DELETE that declares
JSON from its empty body and answers 109400 "does not meet the requirements", whatever
the query holds: every single cancel, and from #3828 every guarded TP/SL edit, failed
that way (TEALSTREET-NEXT-EK1/E3F, TEAL-34). The old invalid `application/json,
charset=utf-8` escaped this only because BingX did not read it as JSON. Header
selection does not change signing or query/body bytes.

Time-range fields (`startTime`/`endTime`, `startTs`/`endTs`) go out through
`Params::time`, which floors to integer milliseconds. BingX answers 109400 ("The
request you constructed does not meet the requirements") to a fractional value,
and calibrated `protocol_now()` and caller-supplied bounds can both carry one.

Writes are sequenced and never retried after transport failures. A refusal
BingX makes before processing, a bad signature (100001) or a stale timestamp
(109400 or 100421 naming it), is re-signed and resent once on the initial write; later
ordered writes never resend after an accepted prefix. A timestamp resend reads
BingX server time and recalibrates this account's signing clock; a refused managed
read's one resend waits for that read to settle, so it signs on BingX's clock (F7T). Batch inputs
are formatted before the first write, retaining the existing input rules. Caller IDs are honored verbatim on
one ordinary order or rejected before writes. Leverage changes without a side
update both hedge sides sequentially, matching the engine's symbol-level API.

Legacy TS formats all placement rows before sending them, but does not validate
every lot or TP/SL child for notional, require a MARKET last-price reference,
or impose a combined native-write count limit. Ordinary quantity amendment
checks normalized quantity bounds. These known partial-placement cases
retain the pre-existing behavior rather than adding a new validation gate.

An unguarded LIMIT price move uses native `cancelReplace`. BingX documents only
`STOP_ON_FAILURE` (stop if the cancel fails) and `ALLOW_FAILURE` (place even if
it fails); no mode keeps the original when the new order is refused
([Cancel and Replace Order](https://github.com/BingX-API/api-ai-skills/blob/main/skills/swap-trade/api-reference.md)).
So, unlike legacy TS, the replacement's quantity bounds and `tradeMinUSDT` value
are checked first and a breach is refused `notSent` (TEAL-32). A hedge-mode close
carries no `reduceOnly`, so it also takes this path and its check: such a close
below `tradeMinUSDT` cannot be price-moved, and the original stays open.

Both LIMIT price-move paths (`cancelReplace` and the closing limit's cancel,
confirm, place) also check the `tradingRules` limit-price band before anything is
sent (TEAL-51), so a `101211` refusal cannot cost the original. BingX publishes
the ratios (`buyMinPrice`, `buyMaxPrice`, `sellMinPrice`, `sellMaxPrice`) but not
the reference they multiply. A keyed live test has not yet settled it, so the
move is refused only when it falls outside `[min × reference, max × reference]`
for mark, index and last alike. That refuses only moves BingX would refuse
whichever of them it uses. It needs a band cached in the last ten minutes and
receipts of all three references from the last 5 s. Any that is missing is read
once (unsigned `tradingRules?symbol&timestamp`, `premiumIndex?symbol`,
`ticker?symbol`) under the command's preflight. A failed or unusable read refuses
the move `notSent`. The final Claim of the first destructive write (the
`cancelReplace`, or the closing limit's cancel) judges the band again, including
on any re-sign. It uses the release time and current receipts, with no I/O, so a
reference that moved or aged after admission still refuses `notSent`.

A reply with a successful `cancelResult` whose `newOrderResult`/`replaceResult` says
the new order failed, with nothing beside it that contradicts that, is a refusal: the
cancel is reported as applied, the replacement as `Rejected` with BingX's reason, and the
command is not Unknown (unlike legacy TS, which gave no reason and kept the original in its
store until a re-read). A successful cancel with a missing, unread or contradictory result,
or a duplicate client ID, says the order was cancelled and is Unknown.
`cancelReplace` is sent only for an order proven free of TP/SL, so a failure that placed
nothing names TP/SL only when they, or an open row that could not rule them out, were seen
during the move. The stream dropping the cancelled row before the reply is neither
(FG0/FFZ). `cancelMsg`/`replaceMsg` are kept as the venue's reason. BingX's
limit on open orders is not checked first, so it can still cost the original. Every other non-gateway refusal of the whole
request says the order may have been cancelled. It is also Unknown, so the orders
are re-read, even when the code table lists the code as a definite refusal.
Gateway codes (100xxx), stale timestamps and missing-order replies precede the
cancel: they claim neither and keep their outcome. None is ever resent.
Protective edits are cancel, confirm, place (#3828). When BingX definitely refuses
the replacement of a moved stop or take profit, the original goes back once at its old
trigger, with its own type, size and enabled native flags, and the edit fails with
protection Restored and no single outcome, since every step is known
(TEALSTREET-NEXT-EK1). Without BingX's own copy of the order the result says the stop did
not move, never "unchanged", and names a size the market's step changed.
A replacement that never left (the engine or signer refused it, or it was vetoed at release)
puts the original back once too: the edit fails with the reason and "your original order was
put back". It is not put back when the original changed or filled, or while its TP/SL is in
doubt, because the engine admits no read after an unsent write.
A put-back that is refused or never leaves ends Unprotected with both reasons; an unclear
replacement, or one sent in several parts (Unprotected if refused), puts nothing back. A TP/SL link seen during the move
stops the put-back until it is sent, and after that keeps the "check TP/SL" warning. The
stream dropping the cancelled row is no such link: one read of that order settles it, before
the put-back if the row was already gone. Nor is the entry that a take profit or stop belongs
to (`li`). BingX types `stopGuaranteed` and `priceProtect` as
strings; the replay sent `stopGuaranteed` as the JSON boolean its row carried, the only
difference from placement's set, and drew 109400 after the cancel had landed. An enabled flag
now goes out as a string, a disabled one (BingX's default) is left out as placement does, and a
numeric one refuses the edit before the cancel. The TypeScript reference does neither half: it
re-places with placement's own parameters, replays no native flag and puts nothing back.
The cancel reply alone must prove the id, terminal status and zero fill. A local
row that changed or filled contradicts it; a row an orders snapshot dropped after
the cancel was sent does not (TEALSTREET-NEXT-EM6).

Only STOP_MARKET, TAKE_PROFIT_MARKET and TRIGGER_MARKET stops move. The limit
triggers STOP, TAKE_PROFIT and TRIGGER_LIMIT (placed on BingX itself; they map to
stop-loss/take-profit) refuse `notSent` before any request with static,
user-facing text, as do trigger size changes. NX groups those texts as a warning.

Lot allocation follows `bingx.exchange.ts:1544-1564`: take
`ceil(amount / maxQty)` equal rounded lots, then append the rounded native
remainder when nonzero. Each quantity is rounded independently, so their sum
can differ from the normalized requested amount. Recording tests in
`tests/trading/allocation.rs` pin the six audited sequences, including integer,
half-step and thousandth-step cases.

Attached SL and TP each send once at the normalized entry amount, independently
of the entry lots (`bingx.exchange.ts:1567-1595`). Failure text counts accepted
entry lots from the journal: accepted children never confirm a refused entry,
and an accepted subset is described as a partially placed entry.

## Position mode (TEAL-1164)

`Store::hedged` is false until the mode is read, so it alone never means one-way.
`Trading::needs_mode` is the one test before a write picks a side or `reduceOnly`:
orders, leverage and price moves with an unread or refused mode first sign one
`GET /openApi/swap/v1/positionSide/dual` in their own preflight. A failed answer refuses
the command `notSent`. Commands share that read: those that need the mode while it is in
flight wait on it, then all run in order or are all refused `notSent`. If the reading
command ends without an answer, the next waiting one reads. The account's own reads and a
leverage re-read are separate requests.

A blank answer names no mode and never changes the stored one. With no trusted mode it is
read once more; a second blank settles on the stored mode, one-way if there is none, and
logs `setting.caution` once. BingX refuses a write whose side doesn't fit its mode, so a wrong
one opens nothing. The account's own read does the same and loads positions meanwhile.

A read that a completed `SetPositionMode` overtook is ignored: the write's mode is newer.
One that a refusal overtook proves nothing, so its commands are refused `notSent`.

A price move also reads it when its order's `positionSide` contradicts the stored mode,
and is refused if they still disagree, since a wrong side would lose a stop after its
cancel. Cancels, size changes and margin type never wait.

BingX takes API orders on a non-crypto contract (`<NAME>USD-USDT`) only in hedge mode, and
the user may have just switched on BingX's site. An order, close or price move there with a
saved one-way mode therefore reads the mode once and is refused only on that fresh answer,
before anything is cancelled: `amend` runs placement's own market check
(`position_mode::takes_orders`) ahead of every price move.
Leverage has no such local refusal: BingX's own refusal re-reads the mode, as below.

A 109400 starting "In the Hedge mode," or "In the One-way mode," or any refusal saying a
"non-crypto symbol with one-way mode" isn't supported, proves the stored mode
wrong, so it is unknown until read again; in a frame-fed engine that outlasts source
frames repeating it. The refused write set nothing. Leverage sent as `BOTH` then
re-reads the mode in the same Plan and repeats once if it is hedged; otherwise BingX's
refusal stands. An order is never resent: the next one reads the mode first. The account
also reads the mode again at once and keeps refreshing positions meanwhile, so a close can
still read its position fresh.

A private reconnect does not re-read the mode, because its answer always starts another
positions read as well. As in the TypeScript exchange, a mode changed elsewhere while the
socket was down stays stored until a position row, a position update or a refused write
contradicts it. A write sent before then is refused by BingX, never put on the wrong side.

## Entry-cancel TP/SL cascade (TEAL-179)

Attached SL and TP are standalone TRIGGER_MARKET orders, so cancelling only the
entry used to leave them live. Under TEAL-19 option c, cancelling an entry that has
not filled at all also cancels its legs; a partly filled entry keeps them
unchanged. The design follows OKX's (`../okx/README.md`, "Entry-cancel TP/SL
cascade").

**The link.** A single-lot bracket shares one client ID stem: `tslk` and 32
lowercase hex characters. The entry's `clientOrderId` adds `e` and a mark naming
the legs it was placed with (`b` both, `s` stop-loss, `t` take-profit); each leg's
adds `s` or `t`. A caller client ID starting with `tslk` and 32 hex digits is
refused before any write, whatever follows. The prefix alone reserves nothing: a
plain `ts` ID starts with `tslk` by chance once in 961 mints (TEAL-1272), and it is
at most 23 characters, so none has the full shape.

BingX documents `clientOrderId` for LIMIT and MARKET orders only (Place Order),
so a TRIGGER_MARKET leg never answers to its link. TEALSTREET-NEXT-ET2: reading
legs by their link named both legs of every cascaded entry "BingX has no record
of it". Legs are therefore found by order ID, never by their link.

**The cascade.** Only `CancelOrders` cascades; cancel-all already cancels every
order on the symbol, and price moves never do. When the command covers a linked
entry with no fill in the store, it runs as one serial Plan instead of independent
calls, and its preflight carries a read role. After each linked entry's cancel:

1. The cancel reply proves it when its row has the entry's ID, `CANCELLED` (or
   `EXPIRED`) and `executedQty` 0. A row with a fill above 0 ends the cascade:
   the legs stay.
2. An already-gone entry (80016, 109421) or a reply without that row is read back
   (`GET /openApi/swap/v2/trade/order?orderId`) and decided the same way.
   "Order not exist" says the entry is not open, never that nothing of it filled
   (TEAL-1361). So a stop-loss or take-profit of that entry named in the same command
   waits for this read. It is cancelled only when the row shows the entry cancelled
   with `executedQty` 0. With any fill, another status or no answer it is kept, and its
   result is "not sent". The entry's own result follows its row. A read that fails in any
   way (an error status, an unreadable answer, a timeout, a dropped connection) keeps only
   that entry's stops; the other cancels still go out. The read goes out behind every
   cancel that doesn't depend on it, and only that entry's own stops wait behind it
   (TEAL-1367). It runs under the clean-up's bound of 120 s, taken as it goes out and anew
   after each read that comes back in time. Reads that time out one after another use one
   bound up after five; the entries left are then not read, and their stops are kept. A named stop whose client ID is
   not known here counts as the entry's when it is on the same symbol and opposite side.
   The same goes for an entry whose own cancel BingX refuses: it is still open, so its named
   stops, and those that count as its own, are kept.
3. Each leg the entry names that this client placed is read by the order ID
   BingX gave it (`GET /openApi/swap/v2/trade/order?orderId`). It is cancelled
   only if BingX reports it NEW, PENDING, WORKING or PARTIALLY_FILLED, with that
   order ID, no client ID or the exact linked one, the entry's contract,
   TRIGGER_MARKET (or STOP_MARKET/TAKE_PROFIT_MARKET, see below), the opposite
   side, and either `reduceOnly` or the entry's hedge position side, and this
   command does not already cancel it. A leg read open whose cancel then
   answers "order not exist" is named, never settled.
4. A leg whose placement this client still has queued, in flight or unconfirmed
   is named "may still be open": an open-orders read can't see it yet.
5. A leg this client has no order ID for (placed before a reload, from another
   client, or refused at placement), or whose remembered order BingX reports
   cancelled by something other than this command (moved in the BingX app, say),
   is decided by the symbol's open orders, as for an entry with no client ID
   below: no conditional order open (other than this command's cancels and the
   legs step 3 reads) settles it quietly; any other conditional order open is
   named as a candidate.

Moving a leg here cancels it and places a replacement with no client ID, which
takes over the link, so cancelling the entry cancels the moved leg. A move needs
a position on the leg's side, so the replacement may be STOP_MARKET or
TAKE_PROFIT_MARKET; step 3 accepts those types only for an order ID it holds.
A leg read cancelled while this client's move of it is still landing (or once
its link points elsewhere) is named. An open-orders read keeps its warning when
any stop move on the symbol overlapped it: one unsettled when the read was
queued or answered, or one admitted in between, since its replacement may have
landed after the snapshot.

The link is read from the entry's store row. A BingX client ID never changes,
so an order update or snapshot row that omits the optional field keeps the
known one, and this client also remembers the links it placed and the order
IDs of their legs (the last 256 brackets), so a row that arrived without its
client ID still cascades. A row that has never
carried its ID can't be followed. When its cancel reply shows a linked entry
cancelled unfilled, the command fails naming that entry's legs as "may still be
open". The entry's own reply row with a plain client ID, or a proven fill, lets
it succeed. Any other confirmed cancel (a bare acknowledgement, an unreadable row
or a missing client ID, as for an order placed in the BingX app) is decided by
ONE read of the symbol's open orders (`GET /openApi/swap/v2/trade/openOrders`,
TEAL-196), queued after every cancel in the command and shared by every such
entry on that symbol:

- no conditional order open (every row `LIMIT` or `MARKET`, or one this command
  cancels): no leg can be left, so the cancel succeeds with no warning;
- any other order open, of any type: the warning stays, naming each candidate's
  order ID, type and side;
- a failed, lost or unreadable read, or any row without an order ID: the warning
  stays.

A command covering such an entry runs as the cascade's serial Plan, with the same
not-attempted reporting. An already-gone reply (80016/109421) is ruling 5's
residual below.

Legs come from BingX, not the store, so a cancel from any client (web,
mobile/hosted, CLI) finds them, including before the stream delivers their rows.
Hosted bracket submits carry no caller ID (`trigger_refuses_caller_id`), so they
link too.

Nothing is left open silently. Each of these ends the command naming the entry
or leg that "may still be open":

- a refused leg cancel, naming the leg's order ID and BingX's reply;
- an entry not proven cancelled unfilled, or a failed read-back;
- a leg this client placed that BingX has no record of (80016, 109421) by its
  order ID, at any entry age: BingX gave it that ID, so an absence never proves
  it gone;
- a leg decided by the symbol's open orders when any conditional order is open
  there, or when that read fails, is lost or is unreadable;
- a leg row that fails the checks above, or in an unknown state;
- a lost read, or a lost or engine-sealed leg cancel, which keeps its Unknown
  outcome.

After a proven unfilled entry cancel, a failed leg cancel continues bounded
independent sibling cleanup, including transport loss and HTTP 408/5xx Unknown
(TEAL-362; `sdk-rs/README.md`). Its original journal outcome remains and that
cancel is never resent. An entry failure, a failed follow-up read or the cleanup
deadline still stops with honest warnings for every unresolved or unchecked leg.
User cancels left unattempted report that cause in their `elements` rows.
Every terminal also names earlier unresolved legs and every cascade call left
unsent. Past about 3.5 KB of detail it lists the linked entries instead, ending
in "and N more". The cascade's reads and leg cancels add no `elements` rows.

VENUE_STATE version 6 carries the bounded native placement-ID links to frame-fed
engines, including links for entries whose account rows omit `clientOrderId`.
Sent, unconfirmed linked leg placements remain pending after command retirement
and across handoffs; queued legs that never left are not retained. Later snapshots
cannot clear them by omission. Only a newly confirmed,
unambiguous native ID resolves pending placement, locally or after an import;
the entire incoming snapshot is merged before deciding uniqueness. A previously
known ID does not resolve a pending move. An empty symbol read cannot settle an unresolved
placement. A receiving engine retains its own placement links even at the 768-row
capacity; imports add only into free slots, never evict local links. Discarded
links set a sticky incomplete-lineage marker if their identity cannot fit.
Confirmed pending IDs are resolved before new pending IDs consume capacity.
A conflicting leg ID that cannot fit is retained as bounded pending evidence,
so the older stored native ID never becomes cancellation authority by omission.
Exact retained native leg IDs still cascade under lineage-only uncertainty;
an evicted entry link can still be identified by its valid bracket client ID,
but explicit unknown or conflicting rows always override that client ID.
The user's chosen entry cancellation always proceeds. An aged restricted
replacement can have a plain client ID, so lost lineage cannot silently rule
out its protection: a plain-ID cancellation can retain a partial warning even
after its entry cancellation is confirmed Applied.
Both retained and decoded pending lists are bounded to 768 IDs. A separate
sticky `pending_incomplete` overflow bit prevents exact retained IDs from
overriding lost pending-placement evidence. Versions 1–4 without that evidence
import as pending unknown; versions 5 and 6 carry it explicitly. Unresolved pending uncertainty
stays sticky for the engine session, including after a
legacy frame is followed by current frames. Lost identity is not restored by omission.
Overflow and aged
links remain conservative across handoffs: an unretained replacement cannot use a
plain client ID to silently rule out its old protection. This may require a symbol
read or warn about pending legs instead of cascading; it never authorizes a leg DELETE.
Conflicting
links for the same native ID become unknown, and conflicting native leg IDs fall
back to the conservative symbol read. A reserved client ID from a different stem
cannot prove the retained entry was cancelled unfilled. Successful `cancelReplace` moves an entry's
link to its replacement ID only when `ONLY_NEW` or `ONLY_PENDING` restricted the
cancel. An unrestricted `OPEN`/`WORKING` replacement might race a fill of the old
entry: its replacement's link is stored as unknown (`null` in the placement
list), never as authority to cancel the old protection. This bounded uncertainty
survives REST refreshes and engine handoffs, outranks stale known links, and
propagates through later replacements. Cancelling the replacement reads the
symbol's open orders and names conditional candidates as "may still be open",
without cancelling them. A native attachment-absence read cannot prove that the
old entry's filled position no longer needs those standalone legs.
Entry lineage and leg identity are rechecked after the entry cancellation and
leg read, and again at final HTTP release before a leg DELETE. A newly unknown
entry, pending leg or conflicting native identity keeps the warning, not the DELETE.

Entries placed before link tracking and placements whose native IDs no live engine
remembers use the conservative symbol read when the entry has no plain client ID
that rules a bracket link out. Split lots above the market's maximum quantity use
plain generated client IDs and have no retained single-entry bracket relationship.
When the store retains that plain ID and lineage has not been lost, cancelling a
lot does not schedule a symbol read; a standalone split leg can remain open without a warning. Check and cancel
split protection separately. A reload cannot recover an unreported linkage by
matching a conditional order's price, side or quantity.

Version 6 also carries bounded `(old native ID, new native ID, leg client ID)`
supersession proofs from confirmed stop moves. A single consistent chain replaces
its predecessors with the confirmed final native ID, including at capacity and
across further handoffs; stale snapshots cannot resurrect a superseded candidate.
Missing confirmations, forks, cycles, identity conflicts and unrelated candidates
retain pending uncertainty. Proofs age out with their retained/pending leg clients.
At capacity, a resolved chain keeps its newest edge; replaying an older forgotten
identity makes only that client's candidates ambiguous. This keeps repeated
confirmed edits from exhausting proof capacity or disabling unrelated cleanup.
Irreducible proof overflow retains the existing sticky pending-unknown fence.
Proof membership uses sets per leg query, avoiding repeated full proof scans
for each retained candidate during frame-state import.

Pending leg provenance includes its normalized market, captured from the admitted
placement even after a sent Unknown retires. Empty symbol probes and their overlap
generations consider only that market. Missing or conflicting market identity stays
unscoped and conservative. Scope and generation maps are bounded to 768 entries;
missing scope or generation capacity falls back to global uncertainty. Versions
1–5 still import: their links and pending evidence retain their prior meaning,
without supersession or market authority. Versions 1–4 still imply pending overflow
uncertainty. No transport Unknown is resent.

## Bracket links across an engine restart (TEAL-501)

VENUE_STATE carries the links only between live engines. A sleep-wake rebuild,
a re-registration or a reload starts a new engine with none, so cancelling an
entry placed before it could only name its legs (TEALSTREET-NEXT-F5X).
The engine now also exports its links as restart state
(`Engine::export_restart_state`, `safe_cex_engine::restart_state`) sealed for an
account scope the host chooses. The web page engine keeps it in the browser's
localStorage under `bingx:` and a SHA-256 of the environment and API key (never the key)
(`packages/safe-cex/src/exchanges/rust/restartState.ts`), so it outlives a reload, a
closed tab and a closed browser. It is saved before, as and after every order write goes
out and with every source frame the page engine applies, since a reload runs no dispose.
An engine that died exports nothing and leaves the last record. Restored links go
through the handoff import above, so a leg is still cancelled only by the exact
order ID it was placed with, after the checks of step 3. The ruling stands:
legs are never matched by price, size or order-ID adjacency.

- **One record, several tabs** (`src/trading/cascade/shared_links.rs`). A tab merges the
  stored record in before it writes, per bracket. Output is sorted, so tabs that know the
  same links write the same bytes and stop. A leg that settles, or becomes pending, wins by
  its revision; a tie stays pending.
- **One account.** A record sealed for another scope is refused before any of
  it is read; the host drops a record it or the engine cannot read, says so once and starts a fresh one,
  but leaves a newer build's.
- **Fail closed.** Another version, malformed JSON, links outside the 768-row
  bounds or an invalid link applies nothing, and the account behaves as before.
- **Removed only when closed.** A bracket leaves once its entry and every leg the entry
  names are known filled or cancelled, with no leg placement pending. An order is known
  closed by its own terminal status, or by its absence from a complete, current account
  order list requested after a frame that found this engine knowing the order. No timer
  removes one.
- **Removed stays removed.** A removal is kept as a mark (the 1,024 newest), so an older
  tab writing later cannot bring the bracket back.
- **Full.** Past 768 rows (256 full brackets) closed brackets go first, then the oldest.
  Dropping one not known closed is counted in `droppedOpen` below.
- **Account removed.** `forgetRestartState(exchange, key, testnet)` empties the record and
  leaves a dated marker, so an engine still running for the account cannot write it back.
  Records of accounts not used for 30 days are dropped when any account's is next read.
- **Pending legs stay pending.** A leg placement never confirmed still names its
  leg "may still be open" after the restart instead of settling on an empty read.
- **Lost pending evidence keeps nothing.** A session whose pending-placement
  evidence overflowed exports no links, and a record claiming that overflow is
  refused, so the bit that fences exact IDs is never stripped from them.
  The incomplete-lineage marker describes only the exporting session, so the new
  engine starts without it, as every restarted engine did before.

Each new page engine logs `bingx bracket links on restart: restored | none | refused |
unavailable`, and a failed order cancel carries the same on its error and Sentry report,
since the log scrolls out of a busy page's breadcrumbs: tags `bracket_links_restore` and
`bracket_links_refusal` (`account`, `version`, `malformed`, `tooLarge` or `lostEvidence`),
and extra `bracketLinks` with the legs `restored`, the legs `held` now, the brackets
`droppedOpen` for room and `engineAgeSeconds`. Leg counts are of known exact order IDs; no IDs. So an "order IDs
aren’t known here" warning shows whether this browser had a record (TEALSTREET-NEXT-F5X
recurred on 2026-12-16 with `none`: its ladder was placed before restart links shipped).
Residuals: localStorage has no lock, so of two tabs writing at the same instant one is
overwritten until its next frame or order write; links do not reach another browser or device,
which still name their legs; a hosted (DELEGATED) engine keeps its own links in
memory and is unaffected. Live check: not yet run, for want of a team BingX key;
`tests/trading/entry_cancel_cascade.rs` covers a bracket placed before a restart,
closed brackets, two tabs, a late old tab, a stale restored leg, a pending leg, lost pending evidence,
another account's record and corrupt records.

## Attachment omissions during amendment (EYJ, F06, DZG)

A complete LIMIT/MARKET WebSocket update with no optional native attachment fields
preserves prior REST-confirmed absence for the same order, native kind and position
side only when no exact native replacement provenance would be lost. Protective
updates that omit that provenance fence the edit until a fresh REST read rather
than authorize a replacement without its native flags. This prevents a routine
entry update before a price edit from refusing it, or
one during `cancelReplace` from reporting an accepted replacement as uncertain.
The standalone bracket's placement IDs remain the entry/leg linkage evidence.
Lost lineage alone does not turn a confirmed `ONLY_NEW`/`ONLY_PENDING` plain-order
replacement into an Unknown outcome. Its accepted result stays intact while
unknown lineage remains conservative for any later cancellation.

An order seen only on the stream has no REST absence proof. Incomplete, malformed
or financially invalid updates (including a zero-price LIMIT, but not MARKET)
still fence price edits until a fresh open-orders
read; positive native protection stays sticky. A complete stream row that newly fences an open order
reads open orders at once (or right after a read already in flight) instead of
waiting for the host-scaled poll, so a replacement or new stop is movable again
within one read (TEALSTREET-NEXT-F51). It runs once per newly fenced order: a row
that REST cannot prove either stays fenced without another read, and sparse,
zero-quantity or malformed evidence waits for the poll or its own re-read. The unsent refusal asks for an
open-orders refresh and retry, and is an SDK order warning. If protection becomes
uncertain after a destructive request was sent, its partial-outcome message and
severity remain unchanged, including the accepted replacement ID.

**Residual.** A plain order whose caller ID was crafted in the link shape before
this change reads as linked. Its legs are not ones this client placed, so the
symbol's open orders decide them: any conditional order open there is named,
never cancelled.

A second residual (accepted, maintainer ruling 5): an unfilled entry whose rows have
never carried its client ID, which another client already cancelled at BingX
without cascading (the BingX UI or a pre-change build). Cancelling the stale row
gets 80016/109421 with no row to read the link from, so a command whose entry proves
cancelled succeeds and does not name the legs. The other client's cancel left them open, as it would
without this change. Warning on every already-gone ID-less cancel, or reading
each one back serially, was tried and dropped: both change ordinary cancels.

A third residual (TEAL-196): the open-orders read can't see a leg whose placement
is still in flight from another client, so an ID-less entry, or a linked entry
whose legs another client is placing, cancelled within that window can succeed
while its leg is placed after the read. This client's own bracket placements
still in progress are named (step 4), and so is any of its stop moves that
overlaps the read; a replacement this client saw acknowledged just before the
read was queued, but that BingX doesn't list yet, is the same read-after-write
window.

**Live check: not yet run.** No team BingX key is available (KYB pending), so this
ships on fixture tests built from BingX's published Cancel Order and Query Order
replies (`tests/trading/entry_cancel_cascade.rs`). A live rerun, with a control on
the unchanged build first, is tracked on TEAL-179. Production found the
client-ID gap first (ET2); a live rerun should also confirm that a leg row read
by order ID carries no `clientOrderId`.

Prepared native writes use the shared `WritePlan` journal. Failures expose an
ordered `elements` array covering each placed, refused, unknown and unsent lot
or child, with exact client/native identities. Accepted cancellation, amendment
and settings effects use `Applied`, without claiming newly created order IDs.
Like the perp TS loop, later lots, batch rows and TP/SL children continue after
an individual definite refusal. A genuine Unknown halts further writes for the
action, including independent cancels, and asks the user to check Open Orders.
This is the recorded stop-after-UNKNOWN parity exception. Native confirmed-
cancel/definite-replacement-refusal restore stays kept pending policy. The
shared journal only reports facts; it never validates or schedules writes.

Unknown write outcomes emit one `order.outcome_unknown` warning per terminal
command, including engine-sealed HTTP and transport failures in frame-fed mode.
Native-decoded uncertainty reports when it halts the action; an engine-owned
failure uses the engine hook instead. Its bounded `bingx-perp-<id>`
command label identifies the venue; `outcome` is always `unknown`. The decimal
order-ID and unknown-index lists contain at most 16 entries. The optional request
is a decimal ID, and an optional numeric status is restricted to 100–599. No
other fields, request URLs, bodies or native error text enter this event.

An ordinary cancel answered `109400` with exactly `order not exist`, or `109421`,
is handled as `80016`: the order is not open, and its own status
(`GET /openApi/swap/v2/trade/order`) decides how the command ends (TEAL-1262, "A cancel that finds its order already gone" in `sdk-rs/README.md`). A linked entry's
read-back above serves as that read. Its symbols remain fenced until a fresh primary-key
order snapshot reconciles them.

BingX also answers `109425` "symbol not exist" to the cancel of a stop or take profit left over from a
just-closed position, on a live market (TEALSTREET-NEXT-FK9). That proves nothing by itself. For such an
order cancelled by its own ID, the engine holds the command (`Cx::cancel_doubted`) while `src/gone_order.rs`
reads the market's open orders. Only when that whole list does not show the order is its own row read, and
only that row says how it ended: cancelled, or filled. `109425`, `80016` or `109421` to that read says
neither, so the cancel stays "couldn't confirm" with `109425`, as it does for a list that shows the order,
a failed or unreadable read, or no answer within 5 s. An order found not open may have filled: the
positions are read again, and the queued open-orders snapshot takes it off the shown orders. Every
STOP/TRIGGER order counts, so a conditional entry too, and a leg named in the same cancel as its entry.
Other entries, the legs an entry's cancel takes with it, edits and symbol cancels keep `109425` as Unknown
at once.

Invalid-input diagnostics for a sent cancel/amend retain a closed
`bingxWriteShape`: endpoint family, method, allowlisted parameter names (including
only the _names_ `timestamp`/`signature`), numeric/numericOverInt64/other/missing
target-ID class and digit count, closed target kind, symbol-format class and replacement origin.
No parameter values, native identities, symbols, keys, prices or signatures enter
this record. Unknown parameter names are omitted and set `hasOtherParameters`.
Digit count64 means64 or more; nonnumeric/missing IDs use zero.
`numericOverInt64` is all digits above 9223372036854775807: BingX's int64 `orderId`
binder answers 109400 "does not meet the requirements" to it, as it does to a
fractional or exponent number. A precision-rounded id would still parse, so it
cannot produce that text (TEALSTREET-NEXT-EK1). Request shape is
captured before dispatch and survives authoritative row removal and journal
sealing. Success, ordinary auth/network errors and unsent local validation gain
no shape. A final109400 refusal is included even when its kind is not invalidInput.
A code-0 reply that still fails to prove its change ends Unknown and carries the
shape too, with a closed `unconfirmed` reason: `cancelUnproven` (a guarded edit's
cancel ACK did not prove CANCELLED, same id and zero fill), `cancelAck`, `amendAck`,
`replaceAck`, `placeAck` (that call's ACK did not match) or `placementUnproven` (a
guarded replacement proved no new order). Every other shape says `notApplicable`.
It stands in for the free-text `venueMessage`, which can echo venue text and is
never sent to Sentry (TEALSTREET-NEXT-EM6, DZG).

Replacement `observed` means this engine accepted that replacement ID;
`unobserved` makes no claim about earlier sessions or evicted evidence. The passive
cache retains at most64 IDs of at most64 bytes; it never participates in routing,
admission, retry or cancellation proof. The feature is linked only by BingX.
Hosts validate/detach the record, workers preserve it through command cloning,
and existing error tags index only its closed fields. Parameter names are split
into ten-name chunks so host tag-length bounds do not silently discard them.
The existing redactor and capture policy are unchanged.

The feature packs the record into an optional eight-byte word. Its thin
venue-message backing offsets that word in native error queues while preserving
the existing string/JSON view and trimmed text allocation. Builds without this
feature retain their original `Box<str>` backing.

The gate declares TS fixes for zero decimal precision, descending asks,
non-finite ticker placeholders, per-execution fills and terminal dedupe,
`cp` close flags, required full-position stop quantity, fail-closed bracket
sequencing, contradictory ACKs, trigger-source preservation and checks, and
fill-history query parameters. Tests derive
from BingX's published payloads and the SDK's documented runtime contracts.

Socket recovery uses independent engine `Supervisor` instances. Both bound
connection and listen-key acquisition to 10 seconds and use capped exponential
backoff with deterministic jitter that survives open/close flaps. Public silence
expires after 20 seconds, with `Ping` every five seconds; private silence expires
after 45 seconds, with `Ping` every 15 seconds. Native `Ping`/`Pong` replies remain
unchanged. Private expiry and watchdog recovery wait for backoff before POSTing
a fresh key. Failed token acquisition retains a minimum 30-second retry pause.
Retired epochs fence late token and keepalive responses.

History read refusals retain a typed kind, the numeric venue code, and a closed
`causeCode` (rate limit, key/permission, invalid parameters, venue failure, or
decode). These diagnostics do not change one-resend or strict history recovery
rules. Code meanings follow [BingX's error reference](https://github.com/BingX-API/api-ai-skills/blob/main/skills/references/error-codes.md).

Income-ledger and order-history decode failures additionally carry closed
`historyDecode` evidence: schema/reason and a `shape` of fixed field path,
expected/actual JSON types and envelope-code presence. `row.*` paths are relative
to one streamed row; indices, identities, amounts and raw parser text are never
included. Inspection runs only after an existing decode failure and cannot accept
or skip a rejected row. HTTP/key/rate-limit and transport errors keep their typed
refusals instead. Production diagnosis still needs this evidence from a failing
response; no claim is made that one schema change explains all historical alerts.
Inspection streams a closed set of fields and types instead of constructing a JSON
tree. Optional diagnostic storage keeps the engine's original two-byte footprint;
ordinary errors and socket-auth queues retain their existing allocation budgets.
An income page whose successful envelope carries `"data": null` is an empty page
(TEALSTREET-NEXT-F5N: BingX's answer for an income window with no rows). Only an
explicit `null` on income qualifies; a missing or non-array `data`, and any
orders page, still fail as `dataShape`.

REST order history accepts documented `PARTIALLYFILLED` as open and `FAILED` as
canceled alongside the existing status spellings. Other unknown states still
refuse the whole history read; this read-only mapping conveys no write authority.

Protective edits retain native closing authority and use a final managed-Claim
veto with a genuine <=5 s Mark/Last receipt. Every protective edit, including a
reduce-only LIMIT price move, cancels the original, requires a target-matching
terminal cancellation with zero execution, then places; native cancelReplace
remains only for unguarded LIMIT moves. A refused cancel leaves the original; a
refused or unsent placement after a proven cancel, with no original back in place, is
Unprotected with a re-place warning.
The placement's final Claim refuses if the cancelled original changed or filled
after its proof, and its ACK must name a fresh id on the edited symbol.
Ambiguous replies and guarded rate limits are Unknown, with no resend or put-back.
A missing or stale requested receipt triggers one unsigned Daily (Last) or
Premium (Mark) preflight read, bounded to 20 s with no retry, before destructive
admission. The target row retains its actual receipt time and is usable only
after the whole envelope succeeds, within the unchanged 5 s freshness limit.
Frame-fed edits use this same path; frame arrival never refreshes a reference.
A failed, sparse, wrong-source or delayed read leaves the original open. Final
Claims and re-signs still use the same pure veto. Only the veto is I/O-free;
re-signs retain their existing server-time reads and writes.
See [protective edits](../../../../docs/plans/callers/bingx-protective-edits.md)
for the native classes, proof requirements and frame-state version contract.
The genuine <=5 s per-source proof is intentionally stricter than legacy TS,
which optionally checked Store Mark without a receipt-age gate.

## Hedge leg on order rows (TEAL-487)

BingX takes no `reduceOnly` in hedge mode. Every swap order row therefore carries BingX's own
`positionSide` / `ps` as `Order.positionSide`: `LONG` or `SHORT` only, else unset. A stream row
that omits the field keeps the leg an earlier row of the same order named. Contract and
frame bits: `sdk-rs/venues/binance/README.md` "Hedge leg on order rows".
