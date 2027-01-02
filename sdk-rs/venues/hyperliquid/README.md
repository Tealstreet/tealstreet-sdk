# Hyperliquid write outcomes

Hyperliquid writes follow the legacy TS serial/grouping behavior, except that
plain placements are batched, within one command (see Batched placements) and
across queued commands (see Separate commands in one action), and a passive plain
limit amends with one native modify (see Native limit amends). The
shared WritePlan records outcomes and has no validation or dispatch authority.

Stop-after-UNKNOWN is a recorded parity exception (Sean/daxx, 2026-11-08;
doc #3355). A genuine Unknown halts further physical writes for that action,
including replacement after an uncertain cancellation. The engine duplicate-write
fence remains authoritative. Unknown never triggers a retry or protective put-back.
Definite refusals retain the TS behavior; an already-terminal perp cancellation
can still proceed to replacement.

A perp position TP/SL (`amount: 0`, `positionTpsl`) always sends `r: true`, even when
reduce-only is not requested (TEAL-486), like the frontend's own position TP/SL frames.
A sized reduce-only stop at least as large as the position goes out as one too, unless it
says `attachedStopScope: "order"`, which keeps its size.

A cancel-then-replace amend's replacement and its put-back are placements: their
legs and journal rows classify as `Place`, so HL's documented place refusals
(post-only would match, margin, minimum value, …) settle the replacement as
declined, with HL's text, not Unknown. Its cancel leg stays `Amend`, as does a
native modify (TEALSTREET-NEXT-EKA). The failure then has no top-level outcome:
its journal holds the applied cancel and the `notSent` replacement, and nothing
is fenced. A native modify's lost order reads the same way when HL's words after
its cancel are one of those documented place refusals (TEALSTREET-NEXT-F23).

**Only a listed text proves a refusal** (`PLACE_REFUSALS` and `NATIVE_ERROR` in
`trading/custody.rs`, tests `refusal_texts.rs`). A whole-position stop reads the same
place list, under its Setting intent (`FULL_POSITION`), because HL refuses it in the
same words as any order. "Order price cannot be more than N% away from the reference
price" matches with any whole N, also for an amend's replacement and a moved or
put-back stop; `venueMessage` then says "N%", the message HL's own number. Every other text stays Unknown and is never resent;
in an answer for several orders each row is judged on its own (TEAL-1325).

A cancel answered "Order was never placed, already canceled, or filled" still
continues to the replacement unfenced (TEAL-58), but HL cannot say whether the
order filled. The amend's cancel row is `notSent` (rejected, HL's text), never an
applied cancel. A failed replacement says the original "was already closed (filled or
cancelled)", not "was cancelled" (or, for a sized stop, "was removed").

**Every engine checks that its signer belongs to the saved main wallet** (`account_owner.rs`, TEAL-1487). The
question (`userRole` of the signer) goes out last among the startup's small reads, takes
nothing from the read budget orders use, and no write waits for it. Only
proof that it does not refuses every write, queued ones and cancels included, with `WRONG_MAIN_WALLET`:
- the signer is an API wallet of another account (`agent`), or a wallet itself (`user`), and
- `userToMultiSigSigners` answers `null` for the main wallet. A multi-signature account reads as an ordinary `user`, so
  it is asked about by name, and is never held.

`vault`, `subAccount`, `missing`, an unknown role, an unreadable answer, and no answer after four tries hold nothing. An
account with a vault or sub-account address, or whose main wallet signs for itself, is not asked about. A page's own
engine asks for itself, because it sends writes of its own. Every engine tells the trader as soon as it knows, a page's
own included: the host shows one text once.

An order that went out before the answer is named with its coin and side (`order.sent_unchecked`), each once and at most
20. Its bracket legs go with it.

**A refused write has it asked again, at most every ten seconds**, because the trader can put it right on the exchange
itself. The refused write is over and is never sent by itself. Only a clear answer lifts the refusal, and then the next
write goes out without a reload: the API wallet belongs to the main wallet, the main wallet's signers are listed (a
multi-signature account), or the role is `missing` (Hyperliquid refuses such a key itself). Any other answer, or none,
keeps the refusal. These reads count in the budget, unlike the
first ones. Another signer or main wallet always comes with another engine, which asks for itself.

**A sent leverage or margin change holds only the orders that could open its coin**
(`trading/setting_slot.rs`, TEAL-1338). Once sent it leaves the queue's one active place and waits
beside it. Other coins, closes, reduce-only orders, cancels, and stops and targets that are reduce-only
or cover the whole position go out at once; before, all of them waited up to 20 s for its answer. Any
other order in the same coin, a sized stop without reduce-only included (TEAL-1379), or an amend of one,
may open or grow a position and waits for every change asked for before it. A confirmed change lets it go,
and so does a proven refusal, since the old setting is then still in force. A change that ends Unknown
(20 s, or a 5xx) ends it `NotSent`: nobody knows which setting it would have opened with. An order sent
after that goes out. One change is out at a time, none is ever resent, and a late answer finds no job.
HL takes leverage and margin mode in one action, so sending one needs the other known. After an Unknown
change the engine reads the coin's settings back (`activeAssetData`), a frame-fed page too, which also
asks its source. Until that read lands, an engine that reads its own account refuses the coin's next
change. A page refuses only the other kind, however long it takes, because it may have no address to
read with; setting the unknown one again ends that. A proven refusal leaves a page as it was before.

**A leverage or margin change first reads the half it was not given** (`trading/setting_read.rs`, TEAL-1470).
`activeAssetData` for the account being changed says what is in force; the store only says what was last heard,
and is never sent. The read goes out when nothing before the change can hold it back any more. Until the answer
the change waits in the queue: everything passes it that would pass a sent one, and only orders that could open
its coin wait. No answer in 5 s, a failed read or an unreadable one ends the change `NotSent`
(`CHANGE_NOT_SENT`), and those orders then go out, since nothing changed. An answer that disagrees with a change
confirmed less than 2 s ago is asked for again after 300 ms, then after twice as long each time, because HL's reads
can lag its writes. From then on only an answer that shows the confirmed change counts: without one by the limit the
change ends `NotSent` too. An answer older than
2 s when the change's turn comes is read again. No read goes out for a change that is refused anyway, or for the
leverage of an isolated-only market. A page without its account's address looks that up first (`userRole`).
Builder-exchange (HIP-3) markets have no `activeAssetData` feed, but the read answers for them (checked 2026-12-31
against live positions). A flat one that allows cross is therefore changed as the account has it, not isolated as TS did.
Until a coin's setting is read, every market shows HL's own default: cross, at 20x or its maximum if lower. Only an
isolated-only market starts as isolated.

**A write without an answer does not hold up protection** (`trading/beside.rs`, TEAL-1370). Trades
still leave one at a time in the order asked, except that these go out while an earlier one is
unanswered or still reading: reduce-only orders, stops and targets that only close, moves
of such a stop, and cancels. Before, every coin waited up to 20 s for one lost answer.
- In another coin they pass unless they name the same order or client ID.
- In the same coin only a new stop, target or close passes, and only for a position the store shows;
  a close no larger than that position. More could only come from the unanswered write.
- It waits behind an order of the same kind on the same side, whose unknown outcome could make it a
  second copy, and behind a cancel that is placing a separate stop. A grid's stop does not wait for a
  like one: the grid sends a second only on purpose, once the first has gone unanswered too long. A cancel, an amend or a stop move
  never passes in its own coin, so a new stop still goes before the old one's cancel.
- An order that could open waits until nothing is unanswered. What counts is the reduce-only flag that
  is sent (`sent_reduce_only`, the function `wires()` uses), so a stop without it waits. An order with
  only `close` counts as a close: the engine marks it reduce-only. Spot has no flag, so it waits.
- A cancel that only waits for its next look at a separate stop holds nothing back, as before.
- Four trades are under way at most: one ordinary and three that passed. With a sent leverage change
  that is five writes, one short of the six connections a browser opens to one host. Each has its own
  Plan, context and nonce, and nothing is ever resent.
- Hyperliquid's 334 ms gap between writes still holds. One that would only wait for that gap stays
  queued until it is over, so closes asked for together still share one action.

**The trader's own actions go ahead of a grid's waiting writes** (`trading/trader_first.rs`). A grid
can queue dozens at once, and a manual cancel or stop in its coin left only after all of them.
- A grid's write is a placement whose client IDs this server all gave to a grid (`is_from_grid`; the
  marker alone can be copied), or a cancel sent with `own_orders` that names only orders with
  `GRID_MARKER`. Everything else counts as the trader's: the app, scripts,
  the other algos, and the trader's own cancel of a grid's order.
- A trader's action is queued ahead of every grid write that has not left. That equals having asked a
  moment earlier. The trader's own actions keep their order.
- A grid's write stays queued until the 334 ms gap is over, so what is asked for in between still goes
  first. An action therefore takes the next write; if it may not pass one under way in its coin, it
  waits for that answer too, but not for another grid write.
- To keep it so, a grid's writes also hold back while a trader's action only waits for an answer, up
  to `TURN_MS` after the last write. After that the answer is taken as lost and a grid's stops go on.
- A grid's stop for something no stop covers yet, the first one or a larger one for later fills (its
  client ID starts with `GRID_FIRST_STOP`), lets the
  trader's actions go first for `STOP_WAIT_MS`, so a script that never stops sending cannot hold it up.
  It then takes the next write, even past what the trader asked for in the same coin, and the trader's
  actions take the one after it. Everything else of a grid's keeps waiting.
- Any stop of a grid's goes ahead of the grid writes that only tidy up (cancels, resting orders), as
  each of those would leave its fills bare for another 334 ms. It does not pass a market close, nor a
  cancel that still works out its own stop. `tests/grid_stops.rs` measures it with the grid itself.
- A trader's cancel of an order a grid is already cancelling isn't sent again: it gets that cancel's
  answer, and if that still waits it now goes as the trader's own (`Venue::cancel_asked_again`). A
  cancel-all does the same for every cancel of the grid's that it waits for.
  "Cancel without the stop" stays the trader's choice there too.
- A grid uses at most three of the four places under way, but for such a stop once it is due.
- A cancel that first gives a filled part its own stop still reads before it cancels, and the grid's
  writes in that coin wait for it.

One job is active; the others wait in `Trading::beside` with their own timers and reads. Every
callback (answer, failure, read, timer, ready, retirement) first brings its own job back to the active
place (`bring_job`, `bring_amend`, `bring_timer`). A new callback that uses the active job must too.

**A plain cancel never reports "cancelled" for an order that filled** (`trading/cancel_check.rs`,
TEAL-1262). For the same answer it reads each such order's final `orderStatus` (a fence read,
bounded by `AMEND_READ_MS`, asked again while it still says open) before the command ends:
- cancelled (`canceled` and the like, e.g. a repeated cancel): the cancel resolves, quietly. As
  with any cancel, part of the order may have filled first;
- `filled`: the cancel rejects `ORDER_GONE` (Rejected), its row `notSent`, saying it had already
  filled, with "N of M" when the status gives the sizes. When the same command did cancel another
  order the whole is Unknown, as any partly applied batch, and the rows say which;
- `triggered`, or no answer in the bound: Unknown, keeping HL's words and asking to check fills.

Until that proof the row is `unknown`, never `applied`. A command that also had a row refused ends
at once without the reads, so its gone rows stay `unknown`.

A caller that cancels and places again therefore places only after a proven cancel. The store
row goes either way, since HL proved the order is not open. Amends, stop moves and protection
jobs read their own orders and are unchanged. TWAP and the chaser treat an `ORDER_GONE` row as
ended, not as left open.

**A cancel names the client ID** (`cancel_cloid`, TEAL-1596). An edit rests an order under a new order ID
and ends the old one as `canceled`, so a cancel by order ID that crosses an edit from another window,
device or server finds nothing and the old ID still reads cancelled. The client ID stays through an edit:
- every cancel here (single, all, a close's, a stop move's, a filled part's stop, an algo's own) goes as
  `cancelByCloid` when each of its orders has a client ID no other open order has. Of two open orders
  with one client ID Hyperliquid ends the newer (live 2027-01-02), so those go by order ID.
  `cancel_group` keeps orders with and without a client ID in separate requests;
- a "never placed" answer then reads `orderStatus` by client ID, which names the newest order that had
  it: an edited order that filled reads `filled`, where its old ID reads `canceled` (live 2027-01-02);
- an order without a client ID (placed on Hyperliquid's own site) still goes by order ID, and so does an
  entry whose filled part gets a stop first: only the order that was read is protected, so an edit of
  it since must not go with the cancel. The same holds for an entry the read lists with fills under a new ID;
- a cancel that finds nothing and reads `canceled` is no proof either way: an edit that leaves the client ID
  out drops it (live 2027-01-02). The dex's open orders are then read once, for at most 2 s, before
  the cancel resolves. An edit ends the old ID and rests the new one at the same millisecond, with a higher
  ID. A row that fits, a list that still has the old ID, or no answer makes the cancel Unknown with
  "may still be open". It is never cancelled on that match: several orders can share the time;
- an order whose status could not be read "may still be open". Only `unknownOid`, asked again until the bound because it can
  lag an edit by half a second, keeps the "already closed" words: no such order ever rested;
- an entry with a filled part is looked for the same way, but only after the stop for what filled has gone
  out. That read only adds the warning;
- a whole-stop move looks for an old stop it could not find the same way, and says both may be open unless that
  proves it gone. Whether it fired or was cancelled does not matter there.

**A whole-position stop moves by placing the new one first** (`trading/stop_move.rs`, TEAL-1158).
Whole stops rest side by side on HL (live, TEAL-1182), so the old one is cancelled only
once an order list shows the new one; `waitingForTrigger`, or an `oid` in the answer, proves nothing
(TEAL-1087). While it waits (up to `stop_move::SHOWN_WAIT_MS`, 10 s, shared with Auto SL) the job sits
in the queue and other trades go out. A refused new stop leaves the old one untouched. One never
listed, or an unknown answer, keeps the old one and says both may still be open; so does a cancel
that fails, naming both prices. If the position looks closed meanwhile, a position read issued after
that decides: flat cancels both stops, still open cancels only the old one. Sized stops, a whole stop
given a size and every take profit still cancel first; the put-back below serves all three.
The order list it waits on, and the position read that proves a side flat, are fence reads:
critical and unstaged, so a history backfill or
background reads holding the shared `/info` budget cannot hold it back (TEAL-797). The old stop's
cancel follows the listed new stop, not the amend's 5 s sizing bound: inheriting that bound left a
cancel listed after it never sent ("HTTP request was not released") and both stops open (live
2026-12-27). A cancel proven unsent says plainly the old stop was not cancelled, keeping "may
still be open" for NX's order-risk toast (the old stop may have fired meanwhile). It is not tried
again: the engine seals a command whose write failed as failed, and its only resend is the
classifier's one per leg for a venue refusal.
A moved stop keeps the first eight hex digits of its cloid on both paths, so Auto SL's stays Auto
SL's, as on venues whose amend keeps the order.
HL accepts a whole stop already past the mark and fires it at once (live 2026-12-24), so the engine's own
crossed-trigger check is what refuses that move; HL itself refuses an off-tick price.

Protective put-back kept per Sam's decision, SPLIT_PLAN_INVARIANT.md exception 2
(doc #3355). After a definite replacement refusal the captured original goes back once with a
fresh identity: same size, trigger, kind and limit price. HL's modify cannot spare a sized stop this:
it rejects triggers without `always_place`, and it cancels before it places. A sized original goes back
under `na`, and no other stop supersedes it: sized and whole stops rest side by side (seen live with
an Auto SL stop appearing mid-move, 2026-12-24). One the cancel found already
closed may have fired, so it is not put back. An unconfirmed put-back says the position may have no stop.
Source, fill, position, newer-protection and fresh-mark checks remain unchanged.
The journal records this recovery without controlling dispatch.

Unknown publications retain placed native IDs and indexed Unknown/NotSent rows.
The terminal error, Unknown elements and `order.outcome_unknown` telemetry carry
`We couldn’t confirm this change. Check your open orders before trying again.`. The literal is intentionally copied
from the engine under the lead's venue-local wording rule. Telemetry identifies the
command and lists actual placed IDs and unknown indices as comma-separated fields.

Recording tests in `after_failure_parity.rs`, `write_plan_preflight.rs` and
`spot.rs` cite the TS continuation sites and pin this exception, accepted prefixes,
standard wording, journal rows, telemetry and absence of later writes.

The engine Unknown hook reports sealed HTTP failures and released transport loss,
including frame-fed engines. Venue-decoded Unknown keeps its existing event;
transport failure completion uses the engine reporter to avoid duplicate events.
Both reporters use the NX #9262 projection: command is `command.<decimal ID>`
(a bounded ASCII label), outcome is literally `unknown`, and the comma-separated
placedOrderIds and unknownIndices lists are capped at 16 entries. Native order
IDs contain 1–32 decimal digits and retain only a prefix of whole entries fitting
the engine’s 512-byte string-field limit. Indices are integers in 0–65535. Invalid
lists are omitted as a whole. These telemetry caps leave the complete journal intact.
The engine hook adds only request (`^[0-9]{1,20}$`, an internal correlation ID)
and optional numeric HTTP status in 100–599. Absent or invalid status is omitted.
No URL, endpoint, query, body, signed payload or other field is projected.
Hosts add the venue and account identifiers.

## Batched placements

TS placed a PlaceOrders command's rows one signed `order` action at a time, so a
burst of N orders took N paced round trips. Now consecutive plain limit/market rows
on one DEX (core perps, spot, or one HIP-3 DEX) share one `na` action of at most 40
rows (up to 39 cost one request of weight, 40 cost two). Reduce-only stops of their own
size share one the same way, with each other only. Any row with an attached leg, and any
other trigger (a target, a stop for the whole position, a stop without the reduce-only flag),
keeps an action of its own, as before, so `normalTpsl` and
`positionTpsl` grouping never contains another command's or row's order.

Each status row settles its own order, in caller order: a refused row is NotSent
and fails only itself, and its siblings stay placed and acknowledged. A reply whose
row count differs from the batch, or that cannot be parsed, proves nothing about
any row, so every row is Unknown. A `waitingForFill` row in a batch has no parent
and is Unknown as well. A failed write still halts the command's later writes, and
nothing is resent. One action takes one nonce, so signing is unchanged.

## Separate commands in one action (AGT-145)

Plain placement commands that are already queued when the next placement's write
is built join that write. The founding job admits its Plan as a row-attributed
execution (`Cx::begin_serial_row_execution`) and adopts each queued command
directly behind it with `Cx::adopt_planned_observer`. Each command declares its own
rows, so its outcome comes from those rows alone; nothing infers attribution
(`docs/plans/RUST_EXECUTION_GROUPS.md`, "Row-attributed planned executions").

- Nothing waits for later arrivals. A lone order, or one whose queue is empty, goes
  exactly as before. Only commands already parked behind the write join it.
- A command joins only if its whole job is of the founder's class (`batch_class`): plain
  orders, or reduce-only stops of their own size without an expiry, on the founder's DEX, each
  building one `na` row, and the action stays within 40 rows. Amends, protective
  edits, brackets and other triggers never join. A job with a client ID that is held by
  then never joins either, since that ID refuses the whole action (TEAL-48); it
  goes alone and only it is refused. The first job that does not qualify ends the
  batch, so queue order holds. Stops are the exception: they already leave before an order in
  another coin, so they join past one too. **Since 2026-12-30 that also holds while another write has
  no answer yet, for every account, with or without a grid:** a stop then joins past queued orders that
  must wait for that answer. Before, the first of those ended the batch, and the stops behind it left
  one at a time. A stop still never joins past a job about its own coin that could go now.
- A follower's caller deadline must not be earlier than the founder's, because the
  founder's deadline gates the shared release. Once adopted, the engine completes
  it, and the venue clears its own intent timer.
- Each command receives only its own rows. A refused row fails only its command,
  an unproven row makes only its command Unknown, and siblings stay placed. A lost,
  short or unparseable reply has no per-row facts, so every command is Unknown.
  Nothing is resent.
- `CommandProgress` identities and `order.outcome_unknown` telemetry are published
  per command, for that command's rows only.

`tests/cross_command_batch.rs` pins these rules. With a simulated 400 ms round trip,
25 single-order commands took 25 writes and +10.0 s to the last result before this
change, and take 2 writes and +0.8 s after it. The first command still lands at
+0.4 s.

Stops share since 2026-12-30 because like stops of one coin never pass each other
(`trading/beside.rs`): the 50 stops of a grid whose levels all fill at once took 50 writes,
and the last left after 16 s. It now leaves in the third write, after 0.7 s. That Hyperliquid
takes several stops in one action is proven live (2026-12-30): each gets an answer of its own, in the
order sent, and a refused one leaves the others standing.

A request Hyperliquid cannot read (HTTP 422) is refused whole, and so is every row in it.

A row's answer names its client ID. When one names another order than the one sent in its place,
nothing says which answer belongs to which order, so every row is Unknown (`answers_match`).

**An order whose size rounds to 0 is refused** by the engine when the command arrives, with its attached
legs and its batch (`order_minimum::placement_refusal`). A stop or take profit is checked once more as its
row is built (`small_stop::no_size`), which also covers the stops the SDK makes itself. Hyperliquid takes a
size of 0 as the whole position. Only a stop that asks for no size at all is sent that way.

## An account whose streams are refused (TEAL-1517)

Hyperliquid can refuse an account's topics while reads still answer. Orders and positions then stay stale
(`CoreCx::set_account_stream_refused`) until the account's state streams again and none of its topics waits for an
answer: a read alone never makes them current.
- Auto SL, grids and hosts go by those flags, as after a lost stream; Auto SL still places a missing first stop after
  its wait. Chase and TWAP do not read them. Orders a trader sends are never held back by them.
- The account asks again on a new socket after 30 s, then each time later, up to 5 minutes.
- The trader is told once per outage, after 30 s without the account's stream, whatever ended it
  (`account.updates_missing`). `account.updates_back`, with the same `since`, says that it streams again. Warnings that
  hosts show are the engine's `log::code::SHOWN`; any other warning reaches only the log.
- A perps socket that opens but brings no account state is treated the same. Spot is read again every 10 s, so silence
  alone leaves it current.
- A refused setting topic (`activeAssetData`) or market topic loses only itself, with its own notice.

## Order stream protection evidence

[WS orderUpdates](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions)
uses `WsBasicOrder`, which omits reduce-only, order type, trigger metadata and
attached children. REST `frontendOpenOrders` and `orderStatus` include the richer
[order metadata](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint).
Missing stream `reduceOnly` retains an observed value instead of becoming false.

Perp account sockets subscribe once to `openOrders` with `dex: "ALL_DEXS"`.
Hyperliquid moves a native trailing stop's `triggerPx` on that stream without
an `orderUpdates` event. An owned `Trailing Stop Market` row publishes its
current trigger as the existing trailing-stop order type and price. Later
snapshots update that same order's price without replacing its size or status.
Fixed stops, removals, and order-read coverage still follow the existing
`orderUpdates` and `frontendOpenOrders` paths. The store's per-symbol read fence
preserves a newer trailing price while allowing REST to reconcile other markets.

Before any amend write, the fresh status read must confirm the native order type
and reduce-only value. The outgoing amendment uses that confirmed reduce-only
value, and final transport release refuses a later change before the first write.
A plain limit also requires an explicit empty `children` array; a trigger also requires explicit `isPositionTpsl` grouping evidence.
Missing evidence, a trigger classified as a plain order, or an observed
attached child refuses visibly before cancellation or modification. Observing a
parent's `children` fences edits to both parent and listed legs for the session;
later omissions cannot erase the relationship. Dispatch and final transport release recheck this fence before the first write.
Frame-fed writers cannot infer an absent entry parent from a child's own empty
`children` list or `isPositionTpsl: false`, and frames carry no linkage. So a sized
TP/SL's amend first reads `frontendOpenOrders` (its market's dex) under the amend's
bound: none lets the
edit proceed, and a failed or unreadable read refuses NotSent before any write
(TEALSTREET-NEXT-F5Z). The read is per amend, never cached. Without that proof the
edit still refuses with an instruction to edit TP/SL on Hyperliquid; a fresh,
consistent position-level `positionTpsl` grouping needs no read.
After a confirmed cancel or supported terminal miss, late linkage cannot veto
its captured replacement. If a sent cancel's reply is lost, the SDK stops without
sending a replacement, reports Unknown, and asks the user to check open orders.
If linkage arrives after a confirmed cancellation or native modify, the accepted
writes and replacement IDs remain in the result journal, while the command
reports unconfirmed protection and explicitly asks the user to check replacement
orders and protection. A definite replacement refusal retains its native reason
alongside this warning; lost or unreadable replies retain the uncertainty warning. Known native write outcomes remain applied in the journal;
it cannot claim native attachments were preserved. Known linked
contracts must be edited on Hyperliquid until reconstruction can preserve them,
with two exceptions.

**A TP or SL whose entry still waits whole moves in place** (TEAL-1600, `admit_waiting_leg`). Live 2027-01-02 on HYPE:
`batchModify` of the leg rests it under a new order ID with the same entry; cancelling the entry takes it
along; once the entry fills, the moved leg works; a refused price ("Order has invalid price.") leaves it as it
was. Only a new trigger price, with the client ID kept, and only on its own side of the entry's price, since past it
the position would close as it opens. The stream does not say which entry a leg belongs to, so a sized TP/SL in
a coin where an entry waits also reads the open orders, once, beside its own status (`LegReads`: status first, both
critical, and nothing is sent before both are in); `entry_of_leg` then keeps the link. Without that read
a waiting leg beside an open position would be replaced by a stop of that position. A resized leg, a limit leg, and
one whose entry has filled in part still refuse with `LINKED_LEG`.
After an entry or its leg was moved, `orderStatus` of the entry lists no children, or the leg from before, while
`frontendOpenOrders` lists the right ones (live 2027-01-02). So the status is believed only until a parent is known, and
the list a limit edit reads anyway decides for an entry moved elsewhere. Before, such an entry could be moved once only.

The other: A price-only native modify of an unfilled entry keeps its
children: verified live 2026-12-09 on BTC, HL rested the new oid (ALO) with the
same child oids and triggers under it. HL does not resize the children, so a size
change, a partly filled entry (checked again by the sizing read), a leg, and a price
that needs cancel-then-replace still refuse. Those refusals carry the typed
`PROTECTIVE_AMEND_REFUSED` NotSent warning with the way forward in the text (DZG),
ahead of the generic post-only and quote refusals. The frame-fed unverified
entry-linkage refusal (F1W) stays an untyped NotSent with its original "Hyperliquid
amendment not sent: …" text, which NX already reports as its own expected refusal. A fill or size change seen after the sizing read withdraws the
admission at the final release claim with the same warning. Linkage first seen after the
sizing read still vetoes the write, and an admitted modify whose reply is lost or
unproven keeps the unconfirmed-protection outcome. A definite refusal keeps its native
reason: after HL's cancel it also says the original was cancelled and its replacement
declined; before the cancel it says the order was not changed.

## Native limit amends

Queue custody retains the caller's original deadline (TEALSTREET-NEXT-ENG).
The five-second amend prerequisite budget begins once the job becomes active
and starts its first sizing read, bounded by the remaining caller time. Waiting
behind a prior write cannot consume that read budget. Sizing retries, mark reads
and the final first-write claim share the captured bound; none restarts it.
A queued amend still expires as Timeout/NotSent with "nothing was sent" if its
caller deadline runs out. Once a write is released, its outcome is retained and
an uncertain send is never retried. Amend failures retain the captured order type,
reduce-only flag and market class in `amendTarget`, including local enqueue
refusals and caller deadlines that expire while another trade holds the queue.

Native amends obtain their own quote evidence when no UI book is subscribed,
or its quote is stale (TEALSTREET-NEXT-EWR/F3N). After sizing, one full-precision
`l2Book` read shares the original amend deadline; it adds no subscription and
does not restart the budget. Its coin, levels, timestamp and rounded wire price
are checked before preparation and final release. Newer stream evidence wins,
including at equal timestamps. Failed, unreadable or expired reads leave the
order unchanged as NotSent, with no Unknown rows or telemetry. Late replies
cannot authorize a successor. A possible write still retains its actual outcome.

A resting plain limit amends with one `batchModify` row (TEAL-33). TS amended by
cancel-then-replace; this is a deliberate departure. The action never carries
`always_place`. The row keeps the order's client ID when it has one. An order
without one (placed elsewhere) is modified without one, never given an invented
client ID; HL echoes the cloid on `frontendOpenOrders` and `orderUpdates` rows of
every order placed with one. The fresh reads below size it first, so a partly filled
order modifies only what is left.

**What is left of a partly filled limit (TEAL-1185).** An amend's `amount` is the new
total, filled part included; HL's modify and the replacement of a cancel-then-replace
take what should rest. So both send that total (or the old one, for a price-only edit)
minus the filled part, rounded down to the lot. Measured live on mainnet, 2026-12-24:

- `orderStatus` keeps an **open** order's placement-time `sz`, however much has filled
  since. It never sizes an amend. It can answer `unknownOid` for a listed order (TEAL-1129).
- `userFills` can lag a fill that the open-orders listing already shows.
- `frontendOpenOrders.sz` is right while the order is open, so it is the source of the
  filled part (the stored row counts too when it has seen more). An order the listing
  misses has its status and listing read again twice, then the amend is refused `notSent`: fills unknown.
- Once the order has **ended** (`filled`, `canceled`), its `orderStatus.sz` is exact.

A total at or below the filled part, or nothing left, is refused with nothing sent.
A fill can still land between the listing and the write, so after HL accepts the
modify or cancel the engine reads the old order's `orderStatus` until it is terminal,
within five seconds, before the command finishes:

- After a cancel, the replacement is sized from those final fills. If nothing is left,
  or the fills stay unknown, nothing is placed and the error says so.
- After a modify, any fill beyond the listing's is cut from the new order with one more
  `batchModify` (or a cancel, when what would remain is below HL's minimum), and that
  order is checked the same way, at most three times. A linked entry is never cancelled
  for this, because that would drop its TP/SL.
- A final read or a cut that fails is shown: "… may still be open for more than you
  asked. Check your open orders." Nothing is resent.

Triggers, sized or whole-position, are not part of this and keep their status sizing.

Live mainnet captures (TEAL-29, `tests/fixtures/hyperliquid-batch-modify.json`)
show that HL cancels the original first, then places the new order:

- **Accepted** (`resting`/`filled`): HL returns a new oid and cancels the original.
  The answer echoes the cloid (`{"resting":{"oid":N,"cloid":C}}`). The original row is
  retired and suppressed, and the new oid takes its place under the same client ID,
  resting as ALO. A `filled` answer leaves no open row and refreshes the position.
  The result names the new oid.
- **`Error placing new order during modify: …`**: HL cancelled the original before
  the new order failed, so nothing rests. This reports the same lost-order outcome
  as a refused cancel-then-replace replacement: the order is noted as cancelled with
  its replacement declined, and nothing is resent. A documented place refusal after
  it (margin, minimum value, post-only would match, …) is a known partial with no
  top-level outcome and no fence; other words, or an admitted linked entry whose
  children may have gone with it, stay Unknown. HL rests every modified order as ALO,
  even one sent as GTC (`accepted_new_oid_original_cancelled`), so a book that
  crossed the new price in flight refuses it as post-only. That loss reads "Your X
  order was cancelled but not replaced: Hyperliquid treats amended orders as
  post-only …", with no `POST_ONLY_REFUSED` suffix (TEALSTREET-NEXT-F23). The
  recorded cancel (a known effect) retires and suppresses the row, so a lagging read
  cannot restore it.
- **Refused in validation** (`Price must be divisible by tick size.`, `Cannot modify
  canceled or filled order`), or a top-level `status: "err"`: the cancel never ran.
  The outcome is Rejected: "Your X order was not changed". `Cannot modify canceled or
  filled order` also schedules order and position reads, because the order has
  ended without saying how.
- **Any other refusal**, a reply that is not one readable order row, an HTTP failure
  or a lost response: Unknown, fenced until a settled order read, never resent.
  An immediate `orderStatus` was seen to lag an accepted modify, so a single read
  is never taken as proof.

A modify that does not apply restores the client ID's previous placement record,
so a later frame for the unchanged order never adopts the refused price or ALO.

**Client IDs.** `orderStatus` by cloid answered with the *cancelled* original after an
accepted modify, while the new oid held the cloid. So nothing after a modify is read
by cloid. Every check is keyed by oid, and a client-ID lookup is answered from the
held successor. The answer also carries `attached`: the TP/SL orders last listed under
that entry's `children`, each with its ID, client ID, trigger price and size. A waiting stop
has no row of its own and its client ID is minted here, so this is how an algo finds it. It
says the stop was placed, not that it is still there. Until a list has shown it, the answer
carries `attachedStopClientId` instead: the ID minted for the stop sent with that entry, which
does not say HL took it, only what to look up. HL also accepts a cloid already on a live order, which would leave
two live orders sharing it. So a caller client ID is held, account-wide, by a stored
order or by the record of a sent placement, and a placement carrying a held or
queued cloid is refused `notSent` (TEAL-48). The check runs when the placement is
admitted and again when its write is prepared, because an earlier placement or
another session may take the cloid while it waits.

A placement's record holds its cloid from the moment it is sent, so an order that
may be live without a stored row still holds it: an Unknown outcome, or a
full-position trigger HL acknowledges with no oid. The uncertain-placement fence
alone would not cover these, because it is per symbol and lets enforced
reduce-only closes through. A terminal frame releases the cloid (one for an order
whose oid was suppressed before this placement was recorded does not, so a stale
frame cannot free a newer placement that reused it; our own cancel ack does not
count as earlier), and so does a proven refusal (a refused row, a top-level refusal, or a
failure before release), so a rejected placement can be retried with the same
cloid. The 500-record cap evicts expired, store-backed and acknowledged records
before a pending one (no oid yet, or an oid-less trigger) that alone holds a cloid. Otherwise the record
expires after 30 minutes (`RECORD_TTL_MS`); until then, an order that ended without
a terminal frame still holds its cloid. Standalone spot reads no order frames, so
there only a proven refusal or that expiry releases it.

Only a modify carries a cloid forward; a cancel-then-replace replacement always
mints a fresh one.

Modify is used only where the new price cannot take liquidity. HL rests the new
order as ALO, and an ALO that would cross fails after the cancel, losing the
order. So the modify path takes only a limit on the passive side of the mid (the
mark when there is no mid). The caller's time in force decides what happens
otherwise, not the ALO HL rests a modified order with: a GTC modified once is
still GTC to the next amend. These keep cancel-then-replace:

- a GTC limit priced at or through the mid, so that it may fill as asked;
- a GTC amend with no reference price;
- stop and take-profit edits, which HL's modify rejects without `always_place`.

A post-only amend at or through the mid, or with no reference price, is refused
`notSent` ("a post-only order can't move through the market; cancel it and place a
new order"). Sending it would lose the order, and switching it to GTC could fill
it. The caller's GTC intent is held only in memory, so after a reload a modified
GTC rests as ALO with no known intent and is treated as post-only: never sent as a
crossing modify, never switched to GTC.

Mid/mark is only the existing path-selection hint. Every native modify (including
GTC) and post-only limit amend also checks a real opposing BBO or depth quote.
The quote must be finite, positive, no more than five seconds old and at most one
second ahead of calibrated venue time;
missing or stale quotes trigger the bounded on-demand read above. A quote still
fresh at sizing proceeds without an extra headroom refresh: waiting for an optional
read could consume the amend deadline and refuse an otherwise valid modify (TEAL-498).
Preparation and the final release claim still check current quote age and future skew.
If a required read cannot provide evidence, the amend refuses `notSent` with
fresh-quote guidance, including HIP-3
DEX markets. The price is rounded exactly as on the wire before comparing it with
the best ask for a buy or best bid for a sell; equality crosses. A linked entry
that crosses this quote receives the typed `PROTECTIVE_AMEND_REFUSED` warning,
including when mid/mark alone would have admitted the modify. No mark fallback
can authorize a modify. Callers need timestamped venue book evidence; an untimed
shared book alone remains `notSent`. Standalone spot uses its finest retained depth
tier with that tier's own timestamp, so fresh coarse data cannot refresh a stale
fine quote. Raw-time command deadlines remain unchanged.

The checks run again when the modify is prepared, after the queue wait and sizing
read, and the quote check runs at the final HTTP release claim. A GTC price that has become executable is refused `notSent` ("the market
reached its new price before it was sent"), and a retry plans cancel-then-replace;
a post-only one gets the post-only refusal.

Compared with cancel-then-replace, this removes the second request and with it
the gap between cancel and place. A tick-size refusal now leaves the order intact,
and the client ID stays with the order. It does not protect against every
placement refusal (TEAL-246):

- **$10 minimum value.** Every amend (modify or cancel-then-replace) of an order that is not a
  reduce-only stop or take profit (see "Small stops and take profits") is refused
  `notSent` when its remaining size at the new price is worth under $10. A limit is
  valued at its wire price, after the five-significant-figure and decimal rounding,
  because that is the price HL checks: on a market with five size decimals, 0.11 at
  90.94 is $10.0034 but is sent as 90.9, $9.999. Live captures (`min_value_uses_limit_price`,
  `refused_min_value_cancels_original`) show HL values an order at its limit price on
  both sides of the mark, never at the mark.
- **Margin** is not checked. HL publishes only the margin to open a position
  (`size * mark / leverage`), not how a resting order is admitted (reservation price,
  netting against other orders and the position, unified collateral), so any check
  would be a guess. A modify refused for margin (live capture
  `refused_margin_cancels_original`: "Error placing new order during modify:
  Insufficient margin to place order.") is reported as the lost order it is: the
  original was cancelled and its replacement declined, and nothing is resent.

## Confirmed fill reconciliation

A confirmed perp `filled` reply schedules a `clearinghouseState` read for its
DEX through the existing 350 ms coalescer and account-read admission. This also
covers the core DEX, which the periodic HIP-3 poll does not read. A delayed private
stream must not leave a confirmed fill waiting indefinitely for a position update.
The reply never creates a position: only a usable account snapshot or live fill
does. Failed reads preserve state, newer stream evidence wins, and no write is
retried. Resting replies and quiet accounts gain no position polling.
Frame-fed page engines leave reconciliation to their account-frame provider;
they do not arm local position-refresh timers or account reads.

## Cancellation reporting

**Cancel by client ID (TEAL-1121).** HL accepts a full-position stop or take profit as
`waitingForTrigger`, with no oid, so its placement returns the cloid. A cancel may name
that cloid (or the cloid of any open order): it is matched to the row carrying it and
sent by that row's oid. A cancel sent before the row is listed is held by the engine
(`placement_acks`, at most ten seconds) and goes out when the row arrives. If it never
does, the refusal says HL hasn't listed the order yet, not that it isn't open. Two open
rows sharing a cloid cancel neither.

An amend by cloid works the same way (TEAL-1124). The engine swaps the cloid for the listed
row's oid once (`Venue::orders_named_by_client_id`), after that wait and before its stop
checks, order minimum, locks and this adapter, so each of them judges the real order.

Decoded failed cancellation batches retain an indexed logical journal beside
the engine's native classification and partial metadata. Confirmed rows report
`applied` with effect `cancel` and their existing target IDs. Unproven rows
report `unknown` with the native diagnostic. Cancel targets remain absent from
created-order IDs; an empty created-ID list does not mean no cancellations applied.

A decoded Unknown row publishes `We couldn’t confirm this change. Check your open orders before trying again.`
and one independent `order.outcome_unknown` event correlated by its `command` label.
Native error text remains available in `venueMessage`. The journal and diagnostic
do not authorize dispatch, retries, restoration or store changes.
Decoded cancellation facts settle the command's passive journal before terminal
publication; one correlated event retains the actual Unknown indices and placed IDs.

`tests/support/beta_batch_outcomes.rs` records the real cancel payload, checks
store effects and empty created IDs, and pins journal, terminal guidance and
diagnostics independently with the Unknown row first, middle and last. A
confirmed cancellation succeeds without Unknown diagnostics; an already-gone one does once its
final status shows it cancelled (TEAL-1262).

`CancelOrdersWithSymbols` cancels an id the store holds no row for only when the
command carries `own_orders`: the chaser or a TWAP naming an order it placed, so
the asset is proven. Any other caller's rowless id is refused NotSent before
sending (TEAL-25): on perps "Order was never placed, already canceled, or filled"
on a wrong asset is already-gone, so it would drop the row while the order
rests on its real asset. A listed row's own asset routes its cancel.

A row a snapshot dropped while it was open (`Store::lost_order`: a reconnect, or a
page engine's later source snapshot) is cancelled from that kept copy, by its own
asset, in `CancelOrders` and `CancelOrdersWithSymbols` alike (AGT-394, TEAL-289).
A cancel's success or already-gone answer ends the copy; an Unknown or refused
answer keeps it, a size-0 whole-position stop included, and is never resent. A
`Creating` or `Updating` copy cannot prove whether the order rested, filled, or
was cancelled; an unconfirmed cancel stays Unknown and keeps that copy until
venue evidence resolves it (TEAL-300). An id with no row or kept copy is refused
NotSent unless `CancelOrdersWithSymbols` carries `own_orders`, and is otherwise
never guessed onto an asset:
"Open orders are still loading" while the store's orders are unloaded, otherwise
"isn’t among your open orders".

## A grid's stop: expiry and cancel by client ID

- **Only a grid's own shared stop can carry `expiresAfter`.** The server sets it for a client ID
  (`client_order_id::set_expiry`), so no client can ask for one. The check of the signed statement
  admits it only on an action with one reduce-only `sl` order whose client ID has `GRID_MARKER`. Every
  other action is signed and sent as before, byte for byte.
- **The hash** ends in `0x00` and the expiry as eight big-endian bytes, after the vault part. The
  vectors in `sign.rs` were computed with `harness/hyperliquid-protocol.mjs`.
- **It always goes alone** (`batch_class`). The expiry is per action, so other stops would expire with
  it. Stops queued behind it still share an action past it.
- **It never leaves within a second of its expiry** (`EXPIRY_LEAD_MS`). Then it counts as not sent
  (Timeout/NotSent), and the grid sends the next without an expiry.
- **`Store::exchange_time`** is the newest `time` of the account's state, and only one within a minute
  of our clock counts. It also notes when Hyperliquid last said that the account is out of requests.
- **A device that signs for the server** checks the same statement. One with an older version refuses a
  stop with an expiry.
- **Measured on mainnet** (2026-12-31, one try each): a write 1 s before its expiry was accepted, one
  0.5 s before it was refused with "Action already expired". That never becomes an order and costs five
  requests. It is a Timeout/Rejected, so the grid sends the stop again. A stop that rests stays after
  its expiry.
- **"Order was never placed, already canceled, or filled"** is the same answer for a cancelled stop, an
  ID never used and an expired placement. It counts only with the placement's answer, or once the
  expiry and the margin have passed.
- **`cancelByCloid`** goes only for an `own_orders` cancel of an ID with `GRID_MARKER` that no open
  order has. Its result is read by the same client ID, and an unknown order counts as ended, not as
  cancelled.

## Cancelling a partly filled entry (TEAL-1267)

An entry's attached stop (`normalTpsl` child) works only once the entry has filled whole, and
Hyperliquid cancels it with a partly filled entry (mainnet 2026-12-27; evidence in
`docs/plans/callers/teal-478-attached-stop-scope.md`). So `CancelOrders` and
`CancelOrdersWithSymbols` protect the filled part first. The engine's `cover` module decides and words it, for BloFin too; the
reads, writes and waits here are in `src/trading/cover.rs`:

1. Orders that need nothing go at once. An opening perp limit in a market with a sized stop resting on
   the other side, or any such limit while the order list is unloaded or stale, is read first:
   `frontendOpenOrders`, then `clearinghouseState`. An order this engine sent without legs is not.
2. The filled part gets a sized reduce-only stop at the attached stop's own price, sized for
   what is held and not already covered by a stop at least as near. Several partly filled entries are
   sized one by one, so their stops together can exceed the position; being reduce-only, they cannot open one. Auto stop loss's client ID tag
   carries over.
3. The entry is cancelled only once a list shows that stop: an accepted answer proves nothing rests.
4. After the cancel, the entry's final `orderStatus` (which can say `open` for seconds) or its stream
   row says what filled meanwhile, and that part gets a stop too. An entry that filled whole keeps its
   own stop and the separate one is cancelled, if both are listed.

**An entry Hyperliquid calls already gone is never reported cancelled unless its final status says so**
(TEAL-1262): once its stops are settled the command fails, saying it had filled or that this is not
confirmed. The engine takes no later write once a gone order's status check settles, so that check runs
only on the command's last cancel. An order found gone while entries still need protecting is not read
and is told as not confirmed.

A stop that is refused, unconfirmed or never listed, or a read with no answer, **holds that cancel**:
the command fails with a message that names what was cancelled and contains `CANCEL_HELD`, the other orders still go, nothing waits for
a person, and an unknown stop is never sent again. `Command::CancelOrdersWithoutStop` (wire
`cancelOrders` with `withoutStop: true`) is the trader's "cancel anyway". A filled part worth
under $10 at the stop's price is cancelled with a notice and gets no stop: Hyperliquid would accept one
and refuse it only when it fires (TEAL-1298), unless it closes the whole position by itself. For the same
reason a stop that small on the list counts as none. What fills during the cancel is valued the same way. When
the first part was too small, both parts are valued together: one stop for all of it if that is enough,
else the notice names all that has no stop.
A separate stop under $10 that was the whole position stops counting once more fills. One stop for all of it is
placed then, and the small one is cancelled only when that is listed.

**Each order of the cancel has its own result, found by its order ID** (TEAL-1306, `Cover::outcomes`):
the journal has one row per write, and a separate stop's comes before its entry's cancel. A stop that
may still be open is a further row after the named orders. When another order's cancel fails, an entry
not reached yet still gets its turn from the engine, with its stop first; "Too many cumulative requests
sent" is the account's own limit and stops the rest. "Cancel anyway" of several orders works the same.

A stop named in the same cancel is one the trader gave up, so it is not replaced; a symbol or account
cancel names them all and is unchanged. An entry cut elsewhere (another client, Hyperliquid itself)
raises a warning that its filled part has no stop, except `marginCanceled`, where Hyperliquid places
the stop itself. A take profit cancelled with the entry is named in the notice, not replaced (TEAL-1269).

### While the entry still rests

`CoverFilledPart { id }` (`coverFilledPart`, TEAL-1292) places the same stop without cancelling the entry. It is
safe to repeat: each call reads the open orders, `historicalOrders` and the position, and places at most one stop
for what is not covered yet. The engine never sends it by itself. The holder of the account's Auto SL lease asks
`filledPartsDue` and sends it: the hosted resident (`hosts/server/DESIGN.md`) or the web page.

- An entry is due about 1 s after a fill, on a current order list only, unless a whole-position stop as near is
  listed. A refused or unknown one is due again after 5 s, doubling; a further fill is due at once. After the
  entry ends it is due up to three times while a separate stop rests, so its own stop can take over. It is due once
  more when our stops add up to more than has filled, when one turns up within 10 min of the end, and when the position
  has closed.
- A dormant attached leg names its entry in `parentId`, from the entry's `children`, until that entry has filled
  whole or is no longer listed. A client reads from it that the stop still waits.

- Its `cloid` keeps the attached stop's first eight hex digits, then `f9`, a hash of the entry's ID, the lots of
  smaller stops it replaced, and a random rest. Any client can tell from the venue's rows what the part was given.
- One the trader cancelled still counts as given, so none is put back; history is asked at most once a minute per
  entry, and at once when one of ours leaves the list. A definite refusal does not count.
- One whose answer was **lost**, or that no list showed, counts too while it may still land. A later command
  then fails with "may still be open" instead of ending as done (`NotSent`, as it sends nothing itself). It stops counting only once an order list and `historicalOrders`, both asked for after it was sent,
  miss it twice, 60 s apart; `orderStatus` alone never proves it. A full history (2,000 orders) must reach back a minute
  before the send. The part then gets its stop. A cancel, and on BloFin an edit, waits for the same proof.
- Should it land after all, or two clients have placed one each, ours can add up to more than has filled. The extra
  ones are cancelled and the trader is told, once those that stay are listed and cover the whole filled part. One
  that fits by itself stays alone; else price, size and then the client ID decide, so every client makes the same
  choice. Where no choice fits, one for all of it is listed first. Should the one that stays go within 60 s of that, the
  part gets one again, once. Beside a position that has shrunk since it may have fired, so that waits until the history
  says how it ended, and is asked again meanwhile. Seen later than 60 s, or never
  explained, the trader is told instead, as it can be their own cancel. Once the position is closed, by the read and by
  the stream, all of ours go. The trader's own stops are never cancelled. A client that takes over sees this from the venue's rows alone
  while the entry rests; it cannot name the entry of a stop that lands after both the entry's end and the handover.
- One of ours that **fired** is looked at again: it can meet the rest of the trader's own order, which counts as
  filled while the position stays. What it left open gets one more stop, once, and only while the price has not
  reached it; otherwise the trader is told what is still open without a stop.
- Fills are collected, and told once, until a stop is worth the partial minimum at its trigger ($11.12 for a long, $10.10
  for a short; "Small stops and take profits" below), or closes the whole position, which has no minimum. A cancel places
  from $10 on: nothing more fills after it, and one that may be refused beats none.
- A partial stop worth less than that minimum, whoever placed it, does not count as cover. One of ours is replaced: the
  larger one is placed and listed first, and only then is the smaller one cancelled. The trader's own are never cancelled.
- A whole-position stop on the list means nothing is placed.
- Once the entry has filled whole and its own stop is listed, the separate ones are cancelled.
- A cancel of the same entry waits for a stop still being placed, and counts it.

## Protective-edit mark freshness

A protective cancel-then-place is vetoed at the cancel's release unless the mark
was observed within five seconds (`FRESH_TICKER_MS`). `fastAssetCtxs` diffs omit an
unchanged mark, so a quiet mark on a streaming symbol used to age out and refuse
the edit (AGT-47). A later row for the symbol omitting `markPx` now confirms the
mark this socket last sent, only while the stored mark still equals it. A new
socket, an unreadable frame, an explicit null or a mark set by any other source
retires that proof; other symbols' rows never supply it.

When the mark would still not be fresh one second after sizing (capped at the
amend bound), the amend reads `activeAssetData` once under the same owner and
bound before anything is canceled. A failed, mismatched or unanswered read refuses
with the order unchanged; a 429 retries within the same bound, as the sizing read does.
A read's mark is discarded when the stream observed the mark after the read was
queued, so a delayed snapshot never replaces a newer mark.

The sizing read (`orderStatus`) can answer `{"status":"unknownOid"}` for a trigger that
`frontendOpenOrders` lists as resting (TEAL-1129). Every caller gets that answer, for
seconds after the order was placed, so asking the same read again does not help. The amend
then reads the open orders, under the same owner and bound, before anything is sent:

- **Listed under its oid:** that row sizes and proves the amend as the status read would, and
  is the fill evidence for a plain limit (TEAL-1185), so the list is not read twice.
- **Listed under a new oid with its cloid** (another session's edit): that row takes its
  place, unless it is no longer the same kind of order, a size-only edit would undo a new
  price, or a new size was asked for and its total differs; then it refuses as changed elsewhere.
- **Not listed:** both reads are asked once more after 300 ms, then the amend refuses
  `rejected` / `notSent` with "the order is no longer open".

A list can be stale, so on this path a cancel that finds no such order ends the amend and
places nothing. Placing would risk a second stop. A whole stop places its new one first
(TEAL-1158), so there the same answer only says the old one is gone: the move is done. A cancel with an unknown outcome also
places nothing, as on every amend. A reply that cannot be parsed says "unreadable".

The put-back after a refused replacement never consults the mark: the position is
unprotected until it lands, and the original trigger was already accepted. It is
re-placed as-is even when the mark has already crossed its trigger, and the venue
fires it; it is never converted to a market close (AGT-47, Sam 2026-11-20). Only a
closed position, newer protection or a fill since the cancel stops it.
Its client ID is fresh but keeps the original's first eight hex digits, so an Auto SL
stop goes back with its tag and a trader's own stop goes back without one (TEAL-1182).

Rediscovering the market list (a HIP-3 catalogue retry) carries existing ticker
rows without re-dating their marks (AGT-55), so it neither passes a stale mark nor
pre-empts an in-flight `activeAssetData` read.

## Candle catalogue readiness

The first nonempty catalogue opens MARKETS before all HIP-3 DEX and optional spot
rows arrive. A candle read for a missing row waits only while its catalogue is
unresolved; an existing core row can read immediately. A completed relevant
catalogue or explicit exclusion refuses with `Market not found`, even if an
unrelated DEX is still loading. Failed/malformed discovery is not proof of absence.
Optional spot publication is not completion: every universe row must resolve to
a usable market or explicit exclusion. Usable siblings publish and explicit
exclusions still refuse. Standalone spot records the same per-row exclusion facts
as merged spot, so an excluded row refuses immediately even while a malformed
sibling remains unresolved.

A missing row waits only while discovery can still resolve it: a catalogue read
is outstanding or a failed one is scheduled to retry. Core, HIP-3 DEX, standalone
spot and the `perpDexs` list all retry a failed or malformed read on the startup
backoff until it succeeds. With nothing running, the read refuses at once with
`Market metadata unavailable` (`VenueUnavailable`), never `Market not found`.
Merged spot is best effort and is not re-read after a usable answer, so its
unresolved rows take that refusal. AGT-168: a failed `perpDexs` read was once never
retried, so every HIP-3 read waited its full bound for the life of the engine.

The wait owns its original command Context and timer, capped at 20 seconds and
any shorter caller bound. Discovery and HTTP share that deadline; neither arrival
nor an early host timer renews it. Deferred release runs outside the discovery
HTTP callback and rechecks the original Context. Retired generations cannot send
or complete a reused command ID. Candle time geometry is captured at receipt.

A queued candle read reserves 20 plus one weight per 60 candles its sent span can
return (ceil(span/step)+1; `1M` is a fixed 30-day bucket), matching Hyperliquid's
documented charge. The cap is 6,000 rows (120): a full 1m reply was seen at 5,182.
A flat 104 queued chart-sized reads ~15 s each (AGT-113); the shared host budget
derives the same weight from the request body.

## Shared background issuance

The browser host stages ordinary account reads before the venue creates their
HTTP Context (TEAL-798). Separate account workers share twelve issuance slots
per resolved `/info` admission key. The coordinator reads that key's debt and
updates a separate anonymous lease row in one IndexedDB transaction. It issues
work only when debt plus outstanding reserved work leaves two seconds below
the existing 48-second normal/bulk ceiling. This staging neither charges nor
replaces physical admission; its classes, 429 floor and budgets remain unchanged.

Core account reads retain precedence over other queued account work. A read
waiting for issuance holds back only other staged reads; the same engine's
candle, history and exempt reads still dispatch into the reserved headroom. Critical,
fence and live builder-approval reads bypass this staging, and every DEX still participates in the
reconciliation cover. Once issued, each background read keeps its existing
20-second deadline. Slots release on completion or host retirement, with bounded
leases recovering abandoned workers. When the staging row cannot be written, each
realm issues through its own memory pool with the same twelve slots and headroom,
bounded by the last shared clock it saw; fallback admission already costs double.
While an intent waits, `startup.incomplete` carries `backgroundIssuanceWaiting`,
its weight and the staged reads queued behind it. `Request::class` names every
account read's priority and whether it is staged, with no wildcard default.
Lease lifetimes use absolute performance time across realms, so wall-clock jumps
cannot prematurely release a live slot. A staging-row failure does not switch
otherwise healthy physical admission to fallback storage.

**Reads an order waits on are critical (TEAL-797).** With many accounts on one egress,
routine reconciliation holds the shared debt near its 60-second ceiling, where a normal or
bulk read is never admitted. Two order reads used to sit there. The client-ID lookup (a
`Query::OrderByClientId` that reaches the venue) settles a placement whose answer was lost,
so it is critical, not bulk caller history. It failed "HTTP admission deadline expired" beside
an order that had filled. The approval read an opening cancel-then-replace amend waits on is
also critical and takes no account slot, though a settings check's own approval read stays
normal. Left normal, it waited out the amend's bound and refused it unsent, and every write
queued behind it waited that long. A place or cancel never reads `/info` and never waits on
the budget. The SDK leaves a failed lookup to its caller, because that caller owns the
unknown outcome.

**A chase's fills read goes ahead of routine re-reads (TEAL-1311).** Before a chase places again,
and when it ends, it reads the fills of the orders it cancelled, for at most 16 s. That read used
to be bulk, behind every order re-read. A fills query with an `order_id` and a `from_ms` above 0
is now `ReadPriority::Settlement`: ahead of routine account reads, behind the critical ones, and
it always leaves 20 weight free so a stop's own check fits beside it. In the shared budget it is
`Reconciliation`, so with many accounts on one egress it still takes its turn with their re-reads.
`order_id` may name several orders joined by commas, answered by one read. This read is all or
nothing: a list cut off at the venue's limit, or a failed later page, fails the query, where
caller history keeps its partial rows and the `history.incomplete` notice.

**A fill re-reads only its own exchange's orders (TEAL-1311).** Re-reading the main exchange and
ten builder exchanges costs 220 weight, 13 s of the allowance, and an account that kept filling
asked for it about once a second. `schedule_dex_orders` reads one exchange and owes one read of
every exchange within 60 s (`CENSUS_AFTER_MS`), which corrects an update missed elsewhere.
A reconnect and an unconfirmed write still re-read every exchange at once.

The SDK has no active-account signal. Active-account-first scheduling would need
a caller-supplied hint; no such hint is introduced here.

The cold-start WASM fixture covers four, eight and twelve account engines sharing
one egress, including a public candle read with a two-second deadline during
bootstrap and a concurrent critical amend read. A critical read can still consume
the reserved headroom; staging grants no candle priority over reconciliation.

## A saved setting nothing can be signed with (TEAL-1452)

Hyperliquid's reads take an address in any mix of upper and lower case, and need no private key. So an account
whose vault has a wrong checksum, or whose private key has the wrong length, loads and shows its orders while
nothing it asks for can be signed. `setup_problem.rs` names the field: once as an `error` notice while the account
loads, and again on every refused write, `notSent`.

| Saved value                                                                      | Result                                                |
| -------------------------------------------------------------------------------- | ----------------------------------------------------- |
| vault in lower case, upper case or with its right checksum, with or without `0x` | signs, sent as saved                                  |
| spaces around the vault                                                          | left out, then as above                               |
| vault in mixed case with a wrong checksum, or not an address                     | "The vault address of this account isn't valid."      |
| no main wallet, and an API wallet field that holds a vault with a wrong checksum | "The API wallet address of this account isn't valid." |
| private key of 40, 62 or 66 digits, zero, or outside the curve                   | "The private key of this account isn't valid."        |
| private key with a space, an odd number of digits or no hex                      | the same words, but the account can't start           |

- It refuses exactly what signing refuses. A wrong checksum in the main wallet, or in an API wallet field that
  names the agent, never kept an order from going out and is not mentioned.
- The engine that reads the account gives the notice. A page's frame-fed engine only refuses.
- A signing failure that no setting explains (credentials replaced while a write waits, a lost signing handover,
  an unusable clock) reads "The order wasn't sent. Please try again."
- Forms ask `invalidAccountField` (safe-cex) before they save, which judges a vault and a key the same way.

## Stop-entry brackets (AGT-115)

`wires` groups legs (`normalTpsl`) only with a limit or market entry. A stop or take-profit
entry with a non-zero attached leg used to be placed without it; `preflight` now refuses the
whole batch before any write with the engine's shared `stop_entry_legs_refusal` copy.

A market entry dropped its legs too until AGT-117. It is a marketable Ioc limit at the
slippage-capped price, so its legs now group with it exactly as a limit entry's do: market
triggers at the entry's size (reduce-only on perps), each with the entry's `p` (the venue
applies its own 10% slippage when a trigger fires). Verified live 2026-11-21 on a perp: a 220
DOGE market buy with SL and TP answered `[filled, "waitingForTrigger", "waitingForTrigger"]` and
both legs rested as reduce-only triggers of 220. The reply names only the entry, so the result is
that one ID; the hosted receipt counts no separate legs for Hyperliquid, and a refused leg stays
partial evidence.

Spot (the standalone venue and spot pairs in the perp account) has no trigger orders. The venue
refuses a spot bracket, limit or market entry, as one row for the whole group: "Placing trigger
orders is not enabled on spot trading yet." (live 2026-11-21, HYPE/USDC, nothing filled or
resting). `BATCH` classifies it as a refusal, so the command is refused rather than unknown.

Protective source capture refuses unloaded positions with "positions still loading;
try again" before any write. Loaded positions with no matching closing-side exposure
keep the existing "position not loaded or already closed; order unchanged" refusal.
Only a reduce-only trigger needs that exposure: a stop entry (not reduce-only) opens
or adds to a position, so it is edited with or without one (TEALSTREET-NEXT-DZG). If its
replacement is refused after the cancel, it reads as a replaced order's loss with no
protection claim, unless it also closes an open position.
The frame-fed entry-linkage proof remains the earlier guard in both cases.

## Small stops and take profits (TEAL-1298, TEAL-1424)

**A partial stop must still be worth $10 when it fires.** Hyperliquid accepts a smaller stop or take profit,
attached or separate, and refuses it only then (`minTradeNtlRejected`); the position stays open. Measured live
2026-12-31: what counts is the market price at that moment, not the trigger ($9.70 at the market and $10.19 at the
trigger was refused, $10.01 and $10.04 filled). A fired stop's limit rests about 10% past its trigger. A stop that
closes the whole position has no minimum, sized (larger than the position too) or `positionTpsl`.

| Stop               | Side | Fires when price | Worth when it fires | Needed at the trigger |
| ------------------ | ---- | ---------------- | ------------------- | --------------------- |
| stop loss, long    | sell | falls to it      | the trigger or less | $11.12 (10 / 0.9)     |
| take profit, long  | sell | rises to it      | the trigger or more | $10.10                |
| stop loss, short   | buy  | rises to it      | the trigger or more | $10.10                |
| take profit, short | buy  | falls to it      | the trigger or less | $11.12                |

A buy can fill any distance below its trigger, so for a short's take profit $11.12 is the same allowance, not a
bound. The $10.10 is $10 and a small margin, because the exchange values the order at the market price. The $10,
the 10% and the margin are read from `safe_cex_engine::order_minimum::HYPERLIQUID_PARTIAL_STOP` alone.

- `trading/small_stop.rs` refuses it `notSent`, for the whole command, when it is worth less than that at its
  trigger price and closes only part of the position. The refusal names the smallest size that works, in the coin
  and in dollars, or only says to close the whole position when no smaller size would do. Every host, algo and script places through this one check. The position counts together with the market orders
  and the adding limits in the same command. A move that would land there is refused before the cancel, so the old stop stays.
- `mark_whole` decides once, when the command arrives, whether a reduce-only stop closes the whole
  position, and takes its size away if so. The check and the wire (`s: "0"`, `positionTpsl`) both read
  that. The rule is shared with KuCoin (`engine/src/whole_stop.rs`). Market orders in the command count as filled
  whether or not the fill was seen; limits do not, so a limit that closes the rest never makes a smaller stop whole.
- A stop with `attachedStopScope: "order"` keeps its size, so it never counts as whole: under the minimum it is
  refused even when it covers everything open. On an entry the scope changes nothing.
- While the position list is incomplete or stale a new stop is not refused, but a move of a sized one
  under the minimum is: it keeps the old stop. A whole-position stop still moves, and so does Auto SL's own when it
  gets no looser and no smaller.
- Auto SL's own stops (cloid prefix `0x74736173`) are otherwise never refused by this check, on their own or on
  the entry whose client ID carries that prefix, so no check leaves a position without one. A separate partial one
  under the minimum is sent as a whole-position stop. The entry's take profit is still checked.
- `trading/small_stop_watch.rs` looks at the resting stops again after every private frame and read. One the position
  has outgrown, one sent while the list was out of date and one placed elsewhere are each told once
  (`order.stop_too_small`, with the amounts as fields), with the size that works. It never changes an order, and judges
  nothing until the position list is current. Auto SL's own is told only if it is still there after 30 s, since Auto SL
  puts a whole-position stop in its place. A hosted account replays the notice (`Venue::standing_notices`) to a client
  that joins while the stop still is too small, until one client has heard it. So an entry's stop is fine while that entry is the whole position, and an
  add that makes it a small part is told.
- The stop for an entry's filled part (`trading/cover.rs`) is still placed from $10 at its trigger: one that may be
  refused beats none. While a cancel looks after such a stop, the watch above says nothing about it.
- A resting stop or take profit that the venue refuses as it fires raises `child_leg.failed` with
  `fired: true`, `orderType`, `reduceOnly` and, for a value refusal, `minimumValue` (`MIN_ORDER_VALUE`), so
  hosts need no minimum of their own. The message gives the reason in plain words; `status` keeps
  Hyperliquid's own. Only a reduce-only one says the position may still be open; any other is called a
  stop entry. The stream's row names no trigger and `triggered` arrives in the same frame, so the stored
  order says what it was. `reduceOnlyRejected` (the position was already closed) stays silent.

## New orders under $10

Hyperliquid refuses a new order worth under $10. The engine refuses it first, `notSent`, and names a size
that works (`engine/src/order_worth.rs`, the rule of every exchange that publishes a minimum value);
`trading/small_order.rs` does the same for stop entries and edits. Rounding to the size step alone can put a $10 order there. This check is
Rust-only: `packages/safe-cex` has no Hyperliquid order placement of its own.

- An order that crosses the book is valued at the market, not at its limit. Live 2026-12-28 on BTC, sent
  as limits 5% through the market: a sell worth $10.18 at the mark and $9.67 at its limit filled; a buy
  worth $9.70 at the mark and $10.18 at its limit was refused.
- So a market order counts at the market price, a sell limit at the higher of its own and the market
  price, and a buy limit at its own. Which market price HL reads is not published: the highest of mark,
  last, mid and oracle decides, and the size named is enough at the lowest.
- A stop entry (a trigger that is not reduce-only) counts at its trigger price, when placed and when
  edited alike.
- One limit or market entry that is too small refuses every order on its market. A batch of stop entries is
  refused only when all are too small.
- Left to HL: reduce-only orders, an order that could close a position (also when the position list is
  incomplete or stale), and spot, whose minimum is documented but was not measured.
- An entry that passes can still be refused by the small-stop check above for the stop sent with it.
