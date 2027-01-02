# Lighter grouped protection sizing

Grouped limit TP/SL orders check the parent minimums and child triggers before
one OTO/OTOCO submission. Each protective child has native amount zero and closes
the parent fill; it is not checked as a standalone minimum-quantity/notional lot.
This matches the [legacy grouped-order builder](https://github.com/Tealstreet/tealstreet-sdk/blob/431ba3dd4aa8191ee27ef7a76fba30ae290b1ff4/packages/safe-cex/src/__tests__/reference/lighter/lighter.exchange.ts#L2514-L2562).

Market minimum exemptions and remainder-based lot allocation retain legacy TS
behavior. Ordinary non-market lots and native limit batches retain their existing
minimum checks before submission.

An Unknown placement halts remaining writes for that action. Its failure includes
"We couldn’t confirm this change. Check your open orders before trying again.", accepted order indexes and the
indexes whose placement is uncertain. The engine's mutation journal retains the
accepted prefix. Venue-reported uncertainty publishes one closed NX #9262
`order.outcome_unknown` event correlated to the latest submission, with placed
order indexes from that journal; engine-owned HTTP failures emit through the
engine hook. This is the approved
stop-after-UNKNOWN parity exception; uncertain placements are never replayed.
Acknowledged group legs remain uncertain until individually observed, including
when a later write fails: that failure is Unknown and lists the unproven legs as
unknown, while a definitively refused later order is listed as neither (TEAL-913).
A submission made while legs are unproven stages the same words, so an
engine-sealed 5xx or timeout lists them too; the Unknown telemetry hook drops
those staged unknown indexes from its placed ids.

Protective edits use a genuine MARK receipt no older than five seconds. Missing
or stale proof triggers one unsigned target-market orderBookDetails read under
the initiating owner, each bounded to 20 seconds. Nothing has been sent yet, so a failed
read is made up to three times, at least a second apart, and none starts more than
four seconds after the first, that second of spacing included; a rate-limited one is not repeated. Each failure
logs its reason and HTTP status, and so does a failed account or order snapshot.
Neither logs the answer's text. Only an accepted target
market MARK row grants proof; Last, Index, frame arrival and delayed envelope
completion cannot renew it. Every final send, including replacement, nonce
retry and put-back, retains the same pure veto with no I/O inside it.

The reference read consumes `order_book_details` with a native `market_id` and
`mark_price`; `exchangeStats` has neither field and cannot grant MARK proof.
See the official [OrderBookStats](https://github.com/elliottech/lighter-python/blob/5cf8b4812a270152f430791440482b21f433f2b5/lighter/models/order_book_stats.py)
and [PerpsOrderBookDetail](https://github.com/elliottech/lighter-python/blob/5cf8b4812a270152f430791440482b21f433f2b5/lighter/models/perps_order_book_detail.py) models.
An unavailable/failed/invalid/delayed public reference refuses before any write
with `PROTECTIVE_AMEND_REFUSED`, `InvalidInput`, `NotSent`, the last read's reason
and refresh guidance.
The shared warning contract applies only with no write effects; post-cancel
loss or uncertainty remains unchanged.

Frame state v2 adds the source's exact validated standalone native parameters;
receivers validate them against the ingested order without importing any MARK
receipt. Receivers keep those rows until the next venue state, because the source
resends them only when they change. A later frame that changes the order without
changing its row re-derives the original against the order it now holds
(TEALSTREET-NEXT-F7X). An unreadable venue state also counts as the next one: it
drops the rows it replaced. Empty provenance still exports the existing 11-byte v1 form; new readers
accept both versions. A v1 source grants no protective-edit provenance. Deploy
matching source and receiver builds to use v2; older readers reject the new
version. See [protective edits](../../../../docs/plans/callers/lighter-protective-edits.md).

A resolved frame receiver cannot rebind its account, including address selectors.
Each protective edit retains its initiating account through the public read and
final sends; foreign metadata retires pending edit bindings, even if A returns.

Missing exact standalone original parameters refuse a protective edit before any
I/O with `PROTECTIVE_AMEND_REFUSED`, `InvalidInput` and `NotSent`. The unchanged
stop remains visible; refresh open orders before editing again. Sparse native
rows revoke prior edit provenance rather than borrowing missing fields, and v1
frames cannot grant it. A complete accepted native row can grant it again.
The shared engine reports this refusal as a warning only with no write effects.

A position-tied stop (native amount 0: a filled bracket's legs, or a position TP/SL
from Lighter's own site) closes the whole position and is a valid original (TEAL-942).
It moves only by native ModifyOrder with amount 0 while it waits on MARK, price only:
a size change, or any edit that would need a cancel and replacement, refuses `NotSent`.

An edit by the ID a placement returned (its client index) targets the native row once the
stream has named it. Our optimistic copy under that index stays listed until the next
census but holds no original, so editing it always refused (TEAL-942).

## Builder-fee exemptions

Attributed Lighter orders carry Tealstreet's builder fee (`builder()` in
`src/trading.rs`). `Options::builder_fee_exempt` removes it: the order carries no
`L2TxAttributes`, and the fee gate's tier check (`accountLimits`) and approval read
(`/account?`) are skipped with it. The decision is latched per job at the fee gate,
so a nonce retry re-signs the same way.

The flag is set only by the registry from the one cross-venue engine option
`builderFeeExempt` (`EngineOptions::builder_fee_exempt`); there is no Lighter-specific
public option. The earlier signed `lbx1.` token path was removed: no key was ever shipped.

Note: `lighterIntegratorAccountIndex` (public, mutable) overrides the integrator
on every network, matching the legacy TS resolver. Whether production should
honour it on mainnet is a separate product decision.

## Placement proof (AGT-45)

A `sendTx` acknowledgement only says the sequencer queued the transaction; the
order can still be canceled at execution (margin, slippage, liquidity) or the
transaction can fail. Every ordinary placement therefore records an engine
pending placement and parks its Plan for at most 10 seconds while background
reads prove it: authenticated `accountOrders` by client index (up to 20 per
read), and `tx?by=hash` for a placement whose row has not appeared. An `open` or
`filled` row, a fill, an untriggered stop's `pending`, or a resting order's later
`canceled`/`-expired`/`-oco`/`-child`/`-liquidation` resolves it; a reason-qualified pre-rest
cancellation (`canceled-margin-not-allowed`, `-post-only`, `-reduce-only`,
`-position-not-allowed`, `-too-much-slippage`, `-not-enough-liquidity`,
`-self-trade`, `-invalid-balance`), an unfilled market/IOC order that ended
(`canceled`, `canceled-expired`, ...), or a failed transaction (`status` 0 with a reason
in `event_info`, or for a group in its `oe`) refuses it `Rejected` with the venue reason and code, and
withdraws the optimistic row. A `status` 0 that gives no code or text proves nothing. Only exact
statuses resolve: `in-progress`, an unlisted spelling and a non-trigger `pending`
keep polling. When every order of a batch is decided but only some are live, that is a known
partial result: it carries the live IDs and every different refusal reason, and the refused
rows go. Its kind is `InsufficientBalance` only when margin explains every refusal, counting a
nonce failure after a transaction that failed for margin; otherwise it is `Rejected`. No proof
by the bound is Unknown; nothing is resent.
An executed transaction (2-5) can still have done nothing. Its `event_info.ae` then carries an error
and Lighter lists no order, so `ae` is the only answer. Two are recorded live (2026-12-28,
TEALSTREET-NEXT-FGM) and refuse at once: `21738` "invalid reduce only direction", for a stop with
nothing to reduce (no position, or one on the other side; only the first gets `ReduceOnlyNoPosition`), and `21700` "invalid order index", for an edit of an order that has ended. `ae` is
empty when the action worked, and such a transaction used its nonce.
**Any other `ae` refuses nothing by itself**: part of a market or IOC order may have filled first, and
a resend would double it. It takes an `accountOrders` read that starts after the executed transaction
was seen, asks for that order, and lists no row; and because Lighter's servers can lag each other, the
transaction itself must say it made nothing: `to.i` (its order) and `t.s` (its trade) both there and
both 0. The same two zeros are needed for `21738`. Otherwise the outcome stays Unknown.
**A missing or unreadable field never proves anything here.** A read without its `orders` list, or with
a row that does not say whose it is, shows no order missing. An ended row refuses only with a readable
`filled_base_amount` of 0.
While a read fails or shows nothing, a stop or take-profit counts as placed once the account's own
orders list it under its client index as `open` or `pending` (`OrderExtra::taken`, which also crosses to
a page engine). `in-progress` does not count, and neither does a listed limit order: Lighter can still
refuse both.
Reads back off 250 ms to 2 s. One still unanswered after 4 seconds is joined by a second, so a read
that hangs does not use up the bound; the slow one stays open and its late answer still counts. A proven placement keeps the legacy 100 ms pace
before the command's next write, which continues from the settled call. With an
account stream, grouped TP/SL keep their stream proof, and a guarded put-back keeps its `RestoreProof`.

A frame-fed engine (the page engine that signs LOCAL and COSIGNED writes) has no
stream, so it proves a grouped entry with its TP/SL by the same reads, under the same
10 seconds (TEAL-1278). It asks for every leg by the client order index it minted, so
its data source's release does not matter. All legs live: done, with every ID. All
refused, or the one transaction failed: `Rejected` with the entry's reason. An `ae` on
the executed transaction, `21738` included, refuses nothing here: it does not say which of the
group's orders exist, so only their rows decide and a missing one ends Unknown. A group's event also
has another shape than a single order's (recorded 2026-12-29): it lists its orders in `i` and nests
`to` and `t` under `oe`. Some
refused: a known partial result that names the refused leg and its reason, keeps the
live IDs, and carries each leg's role and result in `elements`. A refused entry refuses
its stops, whose rows may lag. Lighter lists the rows together, 0.9 seconds after the answer when
measured; a late refusal lists none, and just the failed transaction (`status` 0) reports it, in
Lighter's own words: a group's entry is never reduce-only, so `21738` does not say that it was.
A row missing beside a resting entry is decided the same way. A stop ended as `canceled-child` was placed only if its
entry rested and then ended with no fill: Lighter also cancels the stops when the trader
cancels a partly filled entry, and that position has none. A leg with no decision by the
bound is Unknown, and nothing is resent. Until then a cancel or edit of a leg by its
client index is refused. Each group in a ladder is proven before the
next is sent; a refused leg ends the ladder.

## A cancel beside an unconfirmed order (TEAL-1284)

One transaction goes out at a time, but a job that only waits for Lighter's word on what it sent
(a placement, a plain edit, or a cancel's own proof) does not hold that place. It is parked
(`Trading::parked`) as soon as a cancel waits, and its reads and bound run on. The cancels go first, then a
ladder whose next order may go; any other command waits until nothing is parked, as before. A cancel
overtakes only placements that open a position. A close, a stop or an edit queued before it goes first,
and so does the rest of a placement whose unsent orders close or protect.

Cancel-all sends the cancels of the resting orders at once. It also ends a ladder (`OrderLimit::UNSPACED`
makes the engine say so): orders not sent yet are never sent, unless they only close. What the placement
did send is cancelled by the engine once it is confirmed; if it never is, the cancel-all ends Unknown.

**Nonces.** Every transaction takes the next one of a single counter, so a cancel has a later nonce than
the placement it overtook. `nextNonce` may not count that placement yet: a read never sets the counter
below the nonce after the last accepted, unconfirmed transaction, except after a `21104` refusal. A
placement that stays unproven resets the counter only when no later transaction was accepted, as that
proves its nonce was used, and not while one is on its way, as a read could then hand its nonce out again.

## Plain limit amends

An unguarded limit edit is one native `ModifyOrder` (tx 17) of the resting order,
with trigger price 0 (the venue's nil trigger) and the left-of-total amount. A
refusal leaves the original untouched. Edits that cannot be one modify (split
lots) refuse before any write; there is no cancel-then-replace fallback.
An edit of a filled order is refused unsent with the `OrderGone` cause: Lighter reported the
fill, and its row stays as `Closed`. A cancelled order's row is dropped, so its edit is refused
unsent as "not found" with no cause: a missing row does not prove a cancel.

The tx 17 acknowledgement is not the result (AGT-77): a size-up the venue
refuses for margin is queued, then fails at execution and leaves the order
unchanged. The ACK records an engine pending receipt (the engine allows one for
an Amend intent as well as a Place) and parks the Plan under the same 10-second
bound while `tx?by=hash` proves it. An executed transaction (status 2-5) completes
the amend only when its `ae` is there and blank, as Lighter sends it for every edit that worked, one
that fills at once included (recorded live 2026-12-28). An `ae` of `21700` or a failed transaction (status 0)
refuses it `Rejected`, "Lighter order not
changed: <venue text>"; anything else is Unknown by the bound. Guarded
protective modifies keep their own proofs.

An executed modify moves the stored row when its proof concludes (TEAL-219), under
the ordering rule below: the price, and the amount as the native size the modify
left (every plain modify sends one, a price-only edit too, converted from the
venue's integer units) plus the filled amount it executed against, with remaining
to match. With a tx time that is the filled amount at proof, which every write
since planning predates; without one the row moves only if its fill is unchanged
since planning. A fill the store has not yet seen when the proof arrives cannot be
counted (the tx read-back carries no fill), so the total is short by it while
remaining (the size the modify left) is exact; the edit's own frame, stamped at the
tx, and the census the proof asks both carry the venue's total. A census already
in flight when the proof concludes predates the move, so the proof's own follows
once it settles, answered or failed. A plain modify asks
its order census once the proof concludes, not
at the ACK: a census answered before the tx read-back cannot be ordered against it
and would block the move. The census asked after it is assumed to read the state
the tx left; if Lighter's order read lagged its tx read, that census would show the
pre-tx row until the next frame or census. A frame-fed page never moves the row
itself: its rows come from its source, which streams the edit. The move leaves the row's
`last_update` as the write that set it: the move changes no fill, and a later
amend's execution veto compares an execution's venue time against it, so the local
clock (skewed either way from the venue's) must not stand in for it. A failed or
unproven modify leaves the
row. The tx read-back carries the sequencer's `transaction_time` (µs), the clock
an order frame's frame-level `transaction_time` (the tx that sent it) uses —
checked against mainnet: a trade's `transaction_time` equals its tx read-back's;
the existing per-order source guard already orders frames by it. With it, the row
moves only if every write to it since the edit was planned is a frame stamped
before the tx:

- a frame stamped at or after the tx is newer than the proof, so the row it left
  stands, even one back at the planned value;
- a write since planning that no frame-level time orders (an untimed frame, a
  frame with only row-level times, or any census row) blocks the move, and the
  row waits for the next frame or census;
- a row last set by frames stamped before the tx moves (an edit made elsewhere
  that the modify then overrode);
- a later frame stamped before the tx is stale and dropped, including an edit made
  elsewhere the store never saw and both older frames after an edit away and back.

Only a frame-level `transaction_time` is compared: `updated_at` is whole seconds,
an untimed frame's receipt time is the local clock, and nothing shows that an
order row's own `transaction_time` advances on every change, so none of those
ever drops a frame or orders a write. Without a time on the read-back, only a row
still reading the (price, amount) it read when the edit was planned moves (to within
half a native price tick and size step) and no
frame is dropped; there an untimed frame back at the planned value can be
overwritten until the next frame or census. A dropped older frame takes its fill
progress with it; the edit's own frame or the next census carries the cumulative
fill. The records end with the order (an accepted terminal frame, REST cancel, or
a census that no longer lists it).

**A failed or unproven transaction resyncs the nonce.** A failed tx did not
take its nonce, so continuing the local sequence made the next write fail
`21104 invalid nonce`. A status-0 transaction (placement or modify) and a proof
that expires invalidate the counter, so the next write reads `nextNonce` first.
An order-status refusal (`canceled-margin-not-allowed`) executed its transaction
and keeps the sequence.

**Each transaction gets its own nonce resync** (TEALSTREET-NEXT-FC5). The counter is
per engine, so another tab, device or app signing with the same API key can leave it
stale. A single, ungrouped place, cancel or setting (never a modify) answered `21104` is
re-signed once with a fresh `nextNonce`, once per transaction rather than once per command.
It is never retried when rate-limited (405/429), on 5xx, or for a protective edit answered
408, and a protective put-back never retries.

Only a definitive lone `21104` refusal, with nothing earlier in the command acknowledged,
ends `Rejected` with cause `STALE_NONCE` and asks the user to try again. Every other
`21104` (grouped or batched, rate-limited, unproven, or after an earlier
acknowledged write) keeps the existing outcome and wording rules: see `Request::Submit` in
`src/trading.rs` and its tests.

## Cancel ids (TEAL-303)

A cancel id is a native order index or the client index a placement returned. A
current row under the id wins, then a frame-fed UI cancel's pinned row. A client
index's mapping resolves only to its native order's current row (or an unnamed
placement), or to that native order's own kept copy when a list dropped its row: a list
without an order does not prove it gone (TEAL-1303). Another order's copy under the same
number is never signed. A mapped id with neither is refused NotSent and open orders are
re-read. An id with no current row and no client mapping cancels through its lost copy.

## Cancelling several orders (TEAL-1303)

Cancel by id, by symbol and everything built on them (cancel all, nuke, Auto SL, leftover
TP/SL) go through `src/trading/cancel.rs`. Each order that may still exist gets its own
cancel transaction. An id nothing here knows, a refused cancel or one left without an
answer stops none of the others, and no cancel is ever sent twice after an unclear answer.

A rate limit (HTTP 405/429 or code 23000) and a refusal of the account, API key, signature
or permission do stop the rest: the next cancel would get the same answer. Orders not sent
yet are NotSent. With up to 100 cancels in the command, the accepted ones keep waiting for their
proof, also when the limit hits a `nextNonce` read between two cancels. Over 100, an unproven
answer (HTTP 429) ends the command at once and the accepted ones are Unknown. After a rate limit,
the proof reads run at most every two seconds. The refused cancel itself is Unknown on an HTTP
429, which the engine never takes as proof that a write was refused.

After an unanswered cancel the next one reads `nextNonce`, which may not count that cancel
yet: Lighter's own Python SDK advises waiting 350 ms before it reads one for the same key. While
the nonce read is not above the unanswered one's, it is read again, twice at most, 750 ms
apart. If it still has not moved, the next cancel takes the same nonce, so at most one of
the two runs and neither order is reported cancelled without proof.

Only Lighter's codes 21600, 21709 and 21715 say that the order is not active. Any other
refusal, "account not found" included, is a plain refusal that names the order.

The `sendTx` ACK only queues the transaction, so each order's outcome comes from Lighter's
own rows (`accountOrders` by client index, else `accountInactiveOrders`) or the private
stream, for up to 10 seconds after the last send:

- cancelled or expired: a success, even when part of it filled first. The stream's
  `expired` is told apart from `filled`, which share `OrderStatus::Closed`.
- filled: `ORDER_GONE`, "had already filled before the cancel".
- not shown either way: Unknown, check your open orders and fills.
- refused as not active but still listed open: Rejected, and it says so.
- nothing known about any named order: nothing is sent, NotSent.

The command succeeds only when every order is proven cancelled. Otherwise it fails with one
element per order. It is Unknown only while one of them is; a mix of proven endings is a
partial result without an outcome of its own. The one exception: after an unanswered cancel the
engine keeps the whole command Unknown, even once its order is proven cancelled. Over 100 cancels in one command run as
one plain sequence, because the engine lends at most 120 independent writes: there a lost
answer still leaves the rest unsent, each reported as such.

## Stop-entry brackets (AGT-115)

Legs attach only to a limit/market entry that is not reduce-only: grouped OTO/OTOCO for a
limit, separate trigger steps after a market. Any other entry with a non-zero leg, and a
reduce-only limit/market with one, used to be placed without them; `prepare_orders` now
refuses the whole command before any signing with the engine's shared `stop_entry_legs_refusal` copy, or its own reduce-only copy.
