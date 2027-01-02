# OKX legacy execution parity

## Missing public subscriptions

Native public WS `60018` refusals retire only an exact currently desired topic,
bound by returned `arg`, OKX's `...channel:<channel>,instId:<instId> doesn't
exist. ...` message (TEALSTREET-NEXT-E76, any channel) or the exact
`<channel> subscribe for <instId> doesn't exist`. A retired topic is excluded
from reconnect replay. Its refusal is reported as one warning per `instId`: a
burst refusing several channels of one instrument warns once, and an
`index-tickers` underlying is its own `instId`, so it warns separately. A
repeat refusal of a retired topic (a reconnect race) is not reported again.
A refusal that names no topic we stream is silent when a catalogue has since
removed its instrument or underlying: it answers a subscribe sent before that
removal, as each channel's refusal of a delisted instrument does once the first
one's refresh drops it (TEALSTREET-NEXT-E76). Any other such refusal stays an
error. A refusal of a topic we stream always retires it, warning unless its
`instId` already warned, so a relisted instrument warns again. OKX answers the unsubscribe that a
retirement or a departed instrument sends with `60035` (`Unsubscribe failed ...
doesn't exist`); a `60035` naming a public topic no longer desired is dropped,
since nothing was streaming, while one naming a desired topic stays an error
(TEALSTREET-NEXT-F8K, TEAL-588). `index-tickers` streams each product's
underlying (OKX's index id, e.g. `ZEC-USDT` for `ZEC-USDT-SWAP`, `BTC-USD` for
inverse), and a market without product metadata streams no index.
Retirement refreshes instruments at most once a minute; a retirement inside that
window refreshes them when it ends rather than not at all. The newest complete
catalogue read drops instruments OKX no longer lists, with their last ticker,
unless the account holds a position or order in them; a partial read, or one a
newer read superseded, only adds and updates. Partiality belongs to one catalogue
read, so a newer read never turns an older partial one into a pruning one. A
superseded read never cancels the newest read's re-read, and a read's product
metadata (its `index-tickers` underlying) settles with its rows.

Only a topic OKX refuses retires. A held instrument a complete catalogue omits
keeps its store row and keeps streaming every topic OKX has not refused. A
retired topic stays retired while its instrument stays in the store and OKX does
not list it again, so it is never retried on each refresh. Its retired topics
(and, for `index-tickers`, those of its underlying) are released when the
instrument leaves the store, or when the newest catalogue lists it again after a
complete one omitted it; either way a relisting subscribes every channel afresh.
A topic refused while OKX lists its instrument stays retired. The retired and
omitted sets only hold store instruments, so both are bounded by the catalogue.
The departed set holds what catalogues removed this session; a relisting releases
its id. Private/business errors, unbound refusals other than a departed
instrument's, and other public topics are unchanged, and stay errors.

## Historical fill fees

OKX v5 `fee` / `fillFee` is negative for a charge and positive for a maker
rebate. Historical fills negate that signed value into cost-positive
`commission`, matching the position journal's fee convention. Recent and archive
reads retain the same fee-field precedence, currency and missing-value handling.
`tests/history.rs` covers charges, rebates, zero and missing fees through both
endpoints. See the [OKX v5 fee definitions](https://www.okx.com/docs-v5/en/).

## Fill history paging (AGT-390)

A window read (a lower bound and no limit) walks
[`fills`](https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-transaction-details-last-3-days)
then [`fills-history`](https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-transaction-details-last-3-months)
in pages of 100, newest first, by `after=<smallest billId seen>`. Both endpoints
serve the same bills, so the archive continues below the recent endpoint's
oldest one. Pages are paced 100 ms on `fills` (60 requests per 2 s) and 250 ms
on `fills-history` (10 per 2 s). Each endpoint gets the orders axis's 50-page
budget; a spent budget ends the window `pageBudget`, a repeated cursor
`cursorStalled`, and a failed or unsigned later page `laterPageFailed`. A page
that could not reach its 20 s leg timeout inside the command wait is not sent;
the window ends `requestBudget`. Each stop keeps the accepted rows.
Any history page that got no usable answer (a lost connection, HTTP 5xx, or a 2xx that is not OKX's JSON)
is asked for once more after a second, once per read and only if that answer still fits the wait. After
that the read fails as `VenueUnavailable` (a lost connection as `Network`). Its message never quotes a
web page. A refusal, a page that used its own 20 s and a lookup by client order ID are not repeated. A limited read still takes one page per endpoint, without a
cursor. OKX no longer reports `pageFull`.

## Execution parity

The retained TypeScript adapter is the authority for trading rules. This change
adds outcome reporting without introducing whole-plan minimum, native cap or
wire-grid validation. Existing formatters and native execution owners decide
which writes are sent, retried, continued or compensated.

| Path | Legacy TS behavior | Rust scope |
| --- | --- | --- |
| Positive split tail below native minSz | `okx.exchange.ts:2266-2284` emits every positive remainder without a minimum-lot check. | Preserve the tail; no new minimum gate. |
| Row after the 20-row batch boundary | `okx.exchange.ts:2290-2315` sends batches serially. A later native refusal can follow an accepted batch. | Preserve native batch dispatch and report known outcomes. |
| Separate TP/SL children | `okx.exchange.ts:1758-1763,2181-2200,2318-2343` sends entry batches before full-input children, without native min/cap checks. | Match entry batching, child amounts and stable algo priority; remove the added child gate. |
| Ordinary amount/max/precision | `okx.exchange.ts:1751-1755,2226-2242` formats all ordinary rows and refuses nonfinite/nonpositive values before writes. | Retain matching preflight checks. |
| Opening conditional trigger/amount | `okx.exchange.ts:1759-1763,2162-2172` formats all algos and refuses a missing trigger or invalid amount before writes. | Retain matching preflight checks. |

Source paths above are under
`packages/safe-cex/src/__tests__/reference/okx/`; the same methods were checked
in the pre-move adapter at `4a3af89e6^`. The shared child derivation is
`packages/safe-cex/src/exchanges/base.ts:1446-1478`.

Known legacy issue: positive subminimum tails, later native rows and protective
children can partially execute before native rejection. This PR records that
behavior; it does not impose a new order-planning policy.

`safe_cex_engine::write_plan` supplies optional indexed placement error facts.
Its passive journal adds no native validity rules, and reporting failures cannot
block execution. A proven signature rejection retains its existing authorized resend
while the same logical row awaits its final outcome. Ambiguous released writes
stay unknown under the existing engine lifecycle. Cancel and compensating flows
keep their existing scheduling and native evidence; the optional placement
journal is omitted for those flows. Removed pre-existing put-back and resend
code is restored. The legacy TS snapshot proves protective cancel/re-place, not a
separate original-stop put-back algorithm.

After failure, normal and algo placement series stop, as TS's serial placement
helpers throw. A cancellation batch whose rows are identity-validated and proven
settles per row in any envelope (`0`, `1` or `2`) and continues to the next
batch; see "Partial bulk cancellation". Unproven rows still stop. Other
nonzero envelopes stop, matching `okx.api.ts:77-82`. WritePlan does not control
dispatch.

Sequence pins require all entry batches before SL/trailing/TP algos. Children
retain the original input amount, so a child refusal leaves the accepted entry
prefix and stops later algos. Per-lot entry/SL/TP interleaving is not TS parity.

The mixed-algo pin asserts trailing priority only. TS `okx.exchange.ts:2203-2208`
sends `closeFraction=1`, omits `sz`, and uses the input price as `callbackSpread`.
Inherited Rust behavior sends native `sz` and a distance from the last price;
this remains a documented deviation, covered separately as a native control.

This PR remains stacked on #3348; re-merge master after that dependency lands.

Stop-after-Unknown is a recorded parity exception (Sean/daxx, 2026-11-08).
When a native response leaves a write unproven, the rest of that action stays
unsent, including signature-looking replies and protective replacements. The
terminal preserves accepted IDs and indexed placement facts and says
`We couldn’t confirm this change. Check your open orders before trying again.`.
The request itself stays out of that text (TEAL-481); the Requests Log records it.
The venue emits one `order.outcome_unknown` event with the command, accepted
count and the unconfirmed request's order identity. Late acknowledgements cannot restart the action
or emit another terminal/event. Proven signature refusals and definite native
cancel-row refusals retain their existing resend/continuation behavior.

The nine path pins live in `tests/support/unknown_exceptions.rs` and
`tests/protective_amend.rs`, covering
split tails, later ordinary batches, TP/SL children, standalone algos, valid
ordinary and conditional runtime writes, normal/algo cancellations,
signature-looking ambiguous replies, and protective cancel/re-place. Their
comments cite the legacy TS continuation each exception overrides. Placement
pins check placed, Unknown and unsent journal elements; cancellations retain
the deliberate optional-placement-journal omission and the engine's call facts.

Engine-sealed Unknowns use the static #3359 hook, including HTTP 408/429/5xx,
streamed replies, frame-fed delivery and released transport failures. The hook
emits one event; replyless failures retain their diagnostic and terminal without
also emitting the venue-decoded companion. Native decoded Unknowns retain their
existing single event and definite refusals emit none.

The hook uses NX #9262's closed field set: decimal `request`, bounded
`command` label, literal `outcome=unknown`, decimal `placedOrderIds`, bounded
`unknownIndices`, and optional HTTP `status` in 100–599. Lists contain at most
16 entries and stay within the engine's string cap. Messages, URLs, endpoints,
queries, bodies, signatures and client IDs never enter this projection.

## Stop-entry brackets (AGT-115)

`plan_place` derives stop-loss/take-profit legs only after a limit/market entry, as
the TS reference does. Any algo entry (`conditional`, `stop_market`,
`take_profit_market`, `trailing_stop_market`) with a non-zero attached leg used to
be placed without it; the whole command now refuses before any write with the
engine's shared `stop_entry_legs_refusal` copy. A zero leg still means "none".

## Attached legs on the wrong side (TEAL-1173)

An entry's stop-loss and take-profit go out after the entry, and OKX judges them at the
price then. A leg past its reference is refused (51304, 51279, …) with the entry already
filled or resting. `plan_place` refuses the whole command before any write, through the
engine's shared `protective_amend::attached_leg_refusal`: against the leg's own trigger
source (mark for a stop, last for a target, unless the order names one) and against a
resting limit's price. So a target between a resting entry and the market is refused too;
OKX does not take it (live, 51279). Without a price seen within 5 s only a limit entry's stop is
judged, against its limit: a marketable limit fills at the market, so its target may be right.
A mark or index counts only once OKX's own channel delivered it: the REST seed fills both with the
last price. Prices are compared as they are sent, rounded to the market's step.
A leg that fails for any other reason is `notSent` or `unknown` under its `role`, with the
entry's ID kept.

## Reduce-only trigger and trailing orders (TEAL-1232)

Every closing algo carries `reduceOnly: true`; without it, one that outlives its position opens a
new one. Read live on 2026-12-26 (XRP-USDT-SWAP):

| Native type | One-way (net) mode | Hedge (long/short) mode |
| --- | --- | --- |
| `trigger` | OKX refuses the flag, `51205` "Reduce Only is not available", so `order_payload` refuses the order before sending | sent with the `posSide` it closes; OKX stores `reduceOnly: true` with or without the flag |
| `move_order_stop` | stored only when sent; unsent reads back `false` and the stop outlives the position | OKX stores `true` by itself |
| `conditional`, `oco` | always sent | always sent |

A hedge `trigger` fired after its position closed ended `order_failed` with `51169` and opened
nothing. `amend-algos` has no `reduceOnly` field and keeps the stored one. A trailing edit cancels
and re-places, so both the replacement and the put-back set it, even when the held stop lacks it.
OKX's docs list `reduceOnly` for TP/SL, chase and trailing algos and not for `trigger`.

A hedge `trigger` must also name the held margin mode. Beside an isolated long (live, 2026-12-29), one sent
as `cross` was accepted and rested, then ended `order_failed` with `51169` when it fired and left the position
open; sent as `isolated` it fired and closed it.

## Entire-position TP/SL (AGT-68, AGT-98)

OKX keeps one entire-position (`closeFraction=1`) TP/SL algo per position and
refuses a second with `51088`. A full SL and TP placed in one command become
one `oco` algo, as OKX documents and ccxt places them.

A lone full SL or TP for a position whose full algo holds only the opposite
leg **joins** that algo: `amend-algos` with the new leg's trigger price,
`-1` (market) order price and trigger type, and `cxlOnFail:false`, so a refusal
keeps the held leg. Verified on a live account (AGT-98, BTC-USDT-SWAP): adding
a TP to an SL-only `conditional` returned sCode 0, the same algoId became an
`oco` carrying both legs, and the added TP fired (`actualSide: tp`); adding an
SL to a TP-only one behaves the same. This answers the ccxt warning that a
two-leg `conditional` applies only its SL: OKX converts the amended algo to
`oco`. The command completes with the held algo's ID, like a placement.

Everything else beside a held full algo is still refused before any write as
not sent, "OKX allows one full-position TP/SL. Edit the existing order or
remove it first.": a leg of the kind already held, a leg when both are held,
both legs in one command while one is held, or two joins onto one algo.

Cancelling one leg of a two-leg algo, while the other leg is open and not also
being cancelled, deletes that leg through `amend-algos` (its trigger and order
price `0`) instead of `cancel-algos`, which would take both legs. The step
settles as a cancellation of the algo, so `51400` (already gone) satisfies it.
OKX leaves a one-leg `conditional`; deleting a one-leg algo's only leg cancels
the algo, so that case still uses `cancel-algos`. The live update that no
longer lists the deleted leg removes its row (`drop_deleted_legs`), with a
version that stops an older census restoring it. Native `trigger` algos carry one
leg whose kind follows the reference price: they never take a leg deletion,
and an update that moves one across the price removes its old-suffix row. Sized `oco` algos (OKX UI)
take the same leg deletion, also verified live. Partial-size placements and
other positions are unaffected.

## Margin mode of a closing order (TEAL-1313)

OKX keys a position by margin mode, and an order that closes one must name that mode in `tdMode`.
This crate opens every position as cross, but a position opened in OKX's own app can be isolated.
A stop sent as cross for it is refused with `51023` ("Position doesn't exist"), so the position had
no stop (TEALSTREET-NEXT-FHT). Stop loss, take profit, trailing stop and reduce-only orders therefore
take `tdMode` from the open position on the side they close (`closing_mode`). With no such position,
and for every opening order, triggers included, it stays `cross`. A new entry's own TP/SL legs stay cross
with it. A reduce-only trigger (hedge mode only, TEAL-1232) closes a position, so it takes the held mode too.

A standalone TP/SL refused with `51023` is counted. The second one repeats the request, since OKX may
not have had the position yet; after that every other one names the other margin mode, so a caller that
keeps retrying never sends the same refused request for good. The count starts over when OKX takes a
TP/SL for the position, and when its side, margin mode, entry price or size changes. Size is OKX's own
contract count, because an inverse row's `contracts` follow the mark price. Each refusal still reaches the caller.

Only TP/SL orders look for the other mode. A trailing stop, a reduce-only trigger and an ordinary close always name the mode the
position shows, and every trailing stop is sent `reduceOnly`: without it, one-way mode could open a
position when it triggers.

The TypeScript reference (`packages/safe-cex/src/__tests__/reference/okx/okx.exchange.ts`) still sends every
order as `cross`. This crate differs from it on purpose; do not restore that parity.

A cross entry placed or cancelled beside an isolated position makes OKX push a size-0 row for the cross one.
Both share our position id, so a size-0 row closes the held position only when its `mgnMode` matches
(`other_mode`). In a full list, a size-0 row never replaces the live row that shares its id. A full list
without the position still ends it.
The TypeScript reference closes on any size-0 row; no parity case covers that.

OKX can hold a cross and an isolated position on one market; those with the same position id (in one-way mode
also a long and a short) share one row: the store lists one, and the other is a
`SecondPosition` (`Store::second_positions`, TEAL-1317). Every stop and close acts on the listed one. Listed is the
one a resting order of ours (our `tag`) closes, else cross, decided when the second position appears and at the first
order list, so a reload agrees. While both are open they never trade places. When the listed one closes, the other is
listed at once under the same id, so a proof that the first is gone must compare `marginType`. Hosts read it from
VENUE_STATE: JSON rows behind `[1, acctLv]`. An empty list (`[]`) says there is none, so it is written only while the
position list is complete and current. Nothing there means "can't tell": the list is being read, or an older engine.
`readPositions` answers from the listed positions only, with their `marginType`. While both are open, the other one is
missing from `open`: its absence there doesn't mean it is flat, and a sum by side counts only the listed one.

## Stop-limits (TEAL-1178)

A sized stop whose `price` differs from its `triggerPrice` goes out as a `conditional` algo
with `slTriggerPx`/`tpTriggerPx` at the trigger and `slOrdPx`/`tpOrdPx` at the limit. An edit
keeps the limit price from the row. `closeFraction` accepts market execution only (51330), so
the engine refuses a whole-position stop-limit unsent.

## Native write refusal diagnostics

One ACK decoder borrows plain messages and owns escaped messages. Owned text
is accepted only for the existing failed-empty-envelope recovery; success and
nonempty-message envelopes retain their original refusal and empty defaults.
When a failed settings envelope has an empty `msg`, a sole failed ACK supplies
the native code and message. Mixed settings rows retain Unknown and include the
failed-row reasons; they never prove the whole call was refused. Nonempty
settings-envelope messages and successful ACK handling are unchanged.

A plain cancel answered `51400` ("filled, already canceled or does not exist") ends as the order's
own row says (TEAL-1262, `src/gone_order.rs`): `GET /trade/order`, or `/trade/order-algo` for an
algo. `canceled` succeeds, `filled` is `ORDER_GONE`, and an `effective` algo stays Unknown, since it
does not say what its order filled. See "A cancel that finds its order already gone" in `sdk-rs/README.md`.

An entry answered `51400` whose own stop-loss or take-profit the same cancel names is read before
any of those (TEAL-1361): it may have filled, and then they protect a position. They are cancelled
only when its row reads cancelled with a fill of exactly zero. Anything else keeps them, each reported
as not sent, and the entry gets the result its row proves. A read that fails in any way (an error
status, an unreadable answer, a timeout, a dropped connection) keeps only that entry's own legs; the
other cancels still go out. The reads go out behind every
plain cancel, which never waits for them, and before the stops. The bound of 120 s that lets the other
cancels go on is taken as a read goes out, and anew after each read that comes back in time. After 20
reads that time out in a row the entries left are not read, and their legs are kept. The same goes
where the engine gives no bound, as when the last plain batch had a refused order.

`51400` stays quiet behind any genuine sibling failure, its row Unknown. On the protective cancel/replace path, which still
stops on a nonzero envelope, an already-absent row supplies the native code/reason
instead of an empty `OKX 1:`. Complete identity-validated cancellation batches
also retain passive per-order outcomes on failure. Dispatch, retry, store and
aggregate outcome rules are unchanged. Missing or unusable row diagnostics are
explicitly unavailable; contradictory acknowledgements remain Unknown.

Settings refusals OKX documents in its Account error range (59001, 59002, 59101, 59102,
59104, 59105, 59107, 59109, 59112, 59128, 59132–59139, 59247, 59668, 59669, 59670; 59000,
59103 and 59108 were listed already) are proven refusals: the setting is unchanged and the
command fails Rejected with OKX's own reason. 59669 ("Cancel cross-margin TP/SL,
trailing, trigger, and chase orders…") answered every leverage change on a symbol
with resting cross algos and read as Unknown (TEALSTREET-NEXT-ECJ); 59247 (the position is
too large for the requested leverage) read the same way until it was listed. An unlisted code
stays Unknown. When OKX's own reply leaves a leverage or position-mode write Unknown
(a busy code, 50004, an unreadable 200), it says "Check your leverage" (or position
mode) rather than open orders, and re-reads that one setting in the background so the
shown value is the venue's. The read does not change the command's Unknown result:
the engine never continues a Plan past an uncertain write. A 408/5xx the engine seals
itself never reaches the venue, so it keeps the engine's generic wording and no re-read.

`tests/write_errors.rs` records the [OKX v5 response shape](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order)
and pins decoded diagnostics, accepted siblings, unchanged settings on failure,
and no extra writes after a failure. The fixture uses the public documentation's
example code/reason, not a private account response.


## Partial bulk cancellation (AGT-69)

OKX answers a partially successful `cancel-batch-orders` or `cancel-algos` with
code `2` ("Bulk operation partially successful") and code `1` when every row
failed, each row carrying its own `sCode`. Stopping on that envelope left every
later batch unsent, so cancel-all kept the algo SL and conditional orders open
whenever one limit row answered `51400`. A cancel job now settles such rows
individually: `0` is cancelled, `51400` waits for its own status (above), and other definitive
codes are refused. Then the next batch goes. Once every batch has run, a job with
refused rows fails with `OKX left N of M orders open: <id>: <reason> (code X); ...`
and per-order `elements` across all batches. Optimistic `Canceling` rows revert
on completion exactly as before; the order stream publishes the final state.
Only `0`/`1`/`2` envelopes settle per row; any other nonzero envelope stops.
With no refused rows the command completes. Rows that are
unproven, identity-mismatched or timed out (`51412`, etc.) still stop as Unknown,
and nothing is retried. Pins: `tests/cancel_partial.rs`.

## Cancelling a dropped row (TEAL-289)

A row a snapshot dropped while it was open (`Store::lost_order`: a reconnect, or
a page engine's later source snapshot) is cancelled from that kept copy by
`CancelOrders`, on its own instrument and by its own kind's route: an ordinary
order through `cancel-batch-orders`, an algo (including a size-0 entire-position
TP/SL) through `cancel-algos` by its algoId (AGT-394). A kept leg whose sibling
leg is held as a row takes the leg deletion above; one whose sibling is known only
from its own kept copy is refused NotSent, since `cancel-algos` could take both
legs. An accepted cancel or a `51400` answer ends the copy; an Unknown answer
keeps it and is never resent. A copy is never marked `Canceling`, so nothing
restores it. An id with no row, kept copy or placement ack is still refused
NotSent and never guessed onto an instrument (TEAL-23): "Open orders are still
loading" while the store's orders are unloaded, otherwise "isn’t among your open
orders". OKX's account-readiness gate still refuses every write first, so a page
engine whose source arrived without orders cancels nothing until they arrive.
`CancelOrdersWithSymbols` stays unplanned and refused (#3850). Pins:
`tests/trading/lost_row_cancel.rs`.

After capacity eviction of any lost or pending row, the engine remembers for one
day that a missing copy may have been evicted (TEAL-307). During that window a
lost TP/SL leg with no live sibling for safe leg deletion is refused NotSent,
unless both sibling IDs are explicitly being cancelled and remain routable.
This also conservatively refuses a standalone lost TP/SL after cache pressure:
absence no longer proves that `cancel-algos` cannot take a hidden sibling.
Ordinary cancels and leg deletion with a live sibling are unchanged.

## Entry-cancel TP/SL cascade (TEAL-19)

After a proven unfilled entry cancel, failed leg cancels continue bounded
independent sibling cleanup, including transport loss and HTTP 503 Unknown
(TEAL-362; `sdk-rs/README.md`). The original Unknown journal row remains and its
cancel is never resent. Unresolved and unchecked legs retain manual-check warnings
at the deadline; confirmed sibling cleanup removes its own warning.

OKX keeps attached TP/SL as standalone `order-algo` writes, so cancelling only
the entry used to leave its legs live.

**The link.** A single-lot bracket shares one client ID stem: the broker code,
random characters, then `LK` and a two-digit write count at a fixed offset
(characters 28–31), 31 in all. Any client recognises the link whatever broker
code it runs with, including a sub-broker override. The count
(base 62, 1–3,843) is how many writes can follow the entry's batch up to its
last leg. A command with more than that is refused before any write, so no
bracket loses its link.
- The entry's `clOrdId` adds one character naming the legs it was placed with:
  `B` (both), `S` (stop-loss) or `T` (take-profit).
- Each leg's `algoClOrdId` adds `s` or `t`.
- A 32-character caller-supplied client ID with `LK` at that offset is refused,
  and new plain generated IDs never carry it there.
- A plain ID placed before this change matches the shape about once in 80,000.
  For such an ID, the leg checks below find no leg, so nothing extra is
  cancelled and the cancel still succeeds.

**The cascade.** A cancel reads back each entry that is linked with no fill
known, and each entry known only from its placement acknowledgement. The same
command then:

1. cancels the entry as before;
2. reads the entry back (`GET /api/v5/trade/order`). A fill above 0 ends the
   cascade there. This entry is known linked, so a row whose `clOrdId` is missing
   or doesn't read as a link, or differs from the `clOrdId` placed (held from the
   store or the placement acknowledgement), names its legs as "may still be open";
3. if that row says `canceled` (or `mmp_canceled`) with `accFillSz` 0, reads
   each leg the entry names, by its linked `algoClOrdId`
   (`GET /api/v5/trade/order-algo`);
4. cancels a leg only if OKX reports it active (`live`, `partially_effective`
   or `pause`), it
   carries the exact linked ID, is reduce-only and is on the entry's opposite
   side, and this command doesn't already cancel it.

The link is kept across incomplete updates: a stream or census row that omits
`clOrdId` keeps the known one, and this client remembers each link it placed
until that order is terminal. The placed link outranks the store's, and only a
terminal stream row drops it, so a conflicting update or read-back can't
redirect a later cancel.

An unfilled entry whose row has no client ID may still be another client's
bracket. When OKX accepts its cancel and the cancel row doesn't itself show a
non-bracket `clOrdId`, the entry is read back once by `ordId`:
- a read-back carrying a link cascades (or warns) as above;
- no client ID (an OKX-UI order) or a plain one: not a bracket, no warning;
- a failed read-back names its possible legs as "may still be open".

Legs come from OKX, not the store, so a cancel sent before the private stream
delivers the rows still finds them. It works the same from any client: web,
mobile/hosted or CLI.

A partly filled entry keeps its legs for the filled part, whether the fill was
already in the store or only shows up in the read-back. Nothing is left open
silently. Each of these ends the command naming what may stay open:
- a refused leg cancel;
- an entry not confirmed cancelled, or a failed read;
- a named leg OKX has no record of (`51603`) on an entry younger than its own
  bound, `(count + 1) × 40 s + 30 s`, since its placement may still be in
  flight. Each write takes at most two 20 s attempts and the extra write covers
  the entry's own call. The 30 s is OKX's request-time tolerance, which bounds
  the cancelling client's clock error. On an older entry the leg was never
  placed. Inside the bound, a leg this client recorded as never created is also
  absent: its own single reply row refused it with a `51xxx` and named no
  order, it was never sent (Not Sent), or its placement command stopped before
  sending it (TEALSTREET-NEXT-ES8: a take-profit ladder whose first leg was
  refused, then cancelled at once). OKX alone can't tell such a leg from one
  still in flight, so a leg placed from another client or session, accepted,
  lost in transit, refused only by the whole reply (no row of its own), or
  answered Unknown is still named. A placement row naming an `ordId` or
  `algoId` makes a failing reply Unknown at any HTTP status, envelope or row
  code, since the order may exist. The client keeps the last 256 such legs;
- a leg row that fails the checks above, or in a state that is neither active
  nor proven terminal (`effective`, `canceled`, `order_failed`,
  `partially_failed`);
- a lost leg cancel, or one the engine seals itself on a 408/5xx reply, which
  also keeps its Unknown outcome.

Every terminal path also carries the earlier unresolved legs and every cascade
call left unsent. When that detail would overflow the roughly 4 KB terminal
text budget, the terminal lists every linked entry the cancel covered instead,
and every unlinked split lot (below), ending in "and N more" if even the list
won't fit.

Entries placed before this change have no link and keep the old behaviour:
their legs stay open after the entry is cancelled.

**Split entries (TEAL-185).** An entry larger than OKX's maximum order size is
placed as several lots with ONE stop-loss and ONE take-profit, each sized to the
whole amount, so the legs protect every lot together.
- Each lot carries the bracket link with its index and the lot total, one
  base-62 digit each, in the two characters before `LK`. The legs carry index
  `0`. A lot ends in `X` (both legs), `Y` (stop-loss) or `Z` (take-profit), so
  any lot's ID gives every sibling's and both legs'. A build that only knows
  `B`/`S`/`T` reads a split lot as unlinked and keeps the old behaviour.
- Every lot carries the first lot's write count, the largest, so each lot's
  bound above stays an upper bound.
- Cancelling any lot reads back each lot the command cancelled, then reads each
  other lot by `clOrdId`, one at a time. The legs are read and cancelled only
  when every lot is `canceled` or `mmp_canceled` with zero fill.
- A lot that is still live, or any lot with a fill, keeps the legs with no
  warning: a live lot still needs them and a fill stays protected. A lot that
  can't be confirmed (failed read, no record, a row that isn't that lot, an
  unexpected state) is named as "may still be open", and no leg is touched.
- OKX keeps a cancelled, unfilled order for about two hours. Cancel the last lot
  later than that and its siblings read as "no record", so the cancel warns
  instead of cascading.
- A lot OKX rejected at placement also reads as "no record", so cancelling the
  rest of that bracket always warns instead of cancelling its legs. This is
  deliberate: "no record" can't be told apart from a placement still in flight,
  so cascading on it could cancel legs a live lot still needs (TEAL-199).
- A lost sibling read is a failed follow-up read, not an unknown write outcome:
  the lot cancels already settled, and the unread sibling is named.
- **Boundary: `MAX_LINKED_LOTS` (20).** A bracket that splits into more lots
  still places, unlinked, with its legs as before (lead ruling). Each of its
  lots carries a marker in the link namespace (count `00`, which no link has,
  and mark `U`). Cancelling an unfilled marked lot ends with a warning that its
  stop-loss and take-profit may still be open; those legs are never cancelled.

**Residual.** A plain order with a 32-character caller ID crafted as
`…LK<count>S|T|B`, placed before this change, reads as linked.
Cancelling it within its bound reports its phantom leg as unconfirmed. If
software outside this SDK also placed a reduce-only algo on the opposite side
with the exact linked `algoClOrdId`, that algo would be cancelled. This SDK
never gives algos caller IDs.

**Live check** (team key, 2026-12-01, DOGE-USDT-SWAP):
- a full bracket and an SL-only bracket each lost every leg when only the entry
  was cancelled;
- a cancel sent before either leg row reached the store also cancelled both;
- each result was confirmed in a fresh process;
- a control run on the unchanged build left both `_sl` and `_tp` open.

## Amend acknowledgements (TEAL-226)

OKX documents an `amend-order` or `amend-algos` ack's `sCode` `0` as accepted;
the final result arrives later in the order frame's `amendResult`. So the ack
answers the command and moves no row. A price, size or trigger edit asks for an
order census 250 ms after the last ack, and one confirming census 2 s after it,
for a replica that lagged past the first. A burst of acks shares both, so it costs
two reads. A census already running when one is due may predate the ack, so the
next one is owed after it. The census and the private order frames move the rows,
under the existing census ordering. A frame-fed engine reads nothing: its data
source reports the edit in its frames.

Trailing edits (cancel and re-place) are cancel and placement jobs, not edits,
and ask for no census.

An edit refused because its target already ended, and which changed nothing
(51503 on `amend-order`, 51291 "The bot doesn't exist or has already stopped" on
`amend-algos`, as a refused row or a whole-envelope refusal), is `Rejected` with
`ErrorCause::OrderGone` and asks for the same census: the ended row's own frame
may never come, so only that read takes it out of the book (TEALSTREET-NEXT-ENQ,
F9N). Its message does not say the stop is unchanged.

A leg join (placement) or leg deletion (cancel) through `amend-algos` is a
placement or cancel job, but its ack is the same accepted-only ack (TEAL-231).
It answers the command and moves no row: the deleted leg stays and the joined leg
is absent until a frame or census shows them. An accepted ack asks for the same
250 ms census and 2 s confirming census, sharing a burst's timers with edits. A
`51xxx` refusal asks for none, and an unclear answer is Unknown and never resent.
A lagging census can still briefly put back a leg a newer frame removed, within
the same 2 s residual as edits. The `okx-legs` private tape replays both paths
with a silent private socket, Rust only, since the TS reference had neither
(`private-tape-okx.mjs --legs-only`).

## Reserved order margin (TEAL-271)

The balance reserves `remaining × price / leverage × 1.1` for each open,
non-reduce-only limit. It is recomputed whenever an order frame applies a row,
as well as on a census, an account or position read and the 2 s tick. So a
partial fill, cancel or amend frees or moves the reserve at once.

## EEA private startup

Private EEA startup authenticates the existing signed account-config read before
signed account-instrument discovery, including when public markets are warm.
Its parsed settings retain the original read authority and apply only after the
catalogue settles; config alone proves no balance, orders or positions readiness.
Both EEA aliases retain the EEA origin and demo headers where applicable.

Config and keyed catalogue reads share the native authentication-code policy:
one freshly signed retry after `50113`, then a permanent typed refusal on a
second consecutive answer for that read and credential. Transport, rate and
other replies reset the streak; retry floors and admission deadlines do not grow.
Pending EEA config reads retain the HTTP rate/transport diagnosis on unproven
responses, even when their body contains an authentication code. Such a reply
cannot become a permanent credential refusal in the shared hosted probe.
Complete JSON catalogue replies without a data list use the same signature
assessment as list-bearing replies: non-authentication errors reset the streak;
genuine signature answers still receive only one retry before permanent refusal.
Public/frame-fed, non-EEA and already-configured refresh paths retain their
existing behavior. No startup step places or replays a trading write.

OKX answers a price read with every market of that kind, listed for the account or not. An account
with no market of a kind (an EU account that lists only X-Perps, asked for perpetual swaps) matches no
row, and that part still counts as read (TEAL-1349). It is read again when a row cannot be read, or when the
account does list such markets and none of them got a row.

## Ordinary-order history coverage

An explicit range older than seven days reads ordinary recent history first,
then the three-month archive under the same read root, deadline and 100 ms
continuation pacing. Merge identity is native `ordId`; recent rows win duplicate
archive deliveries. Recent-only requests retain their existing request count.

OKX retains unfilled canceled orders for only two hours, and the archive omits
that population. Queries whose lower bound reaches the two-hour boundary by completion, or has
no lower bound, emit the existing owned `retentionLimit` marker, including empty
results. The check includes time spent fetching pages. A later
page failure retains its more specific incomplete reason and accepted prefix.
See the [recent](https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order-history-last-7-days)
and [archive](https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order-history-last-3-months)
source contracts. `tests/history_order_retention.rs` exercises their combined read.

The scope remains ordinary orders. Algo/protective history is a separate source;
position-scoped rows with no native size need an explicit nullable-size model
before they can be included. No size is fabricated and no archive is represented
as a complete census of all order populations.

## Unresolved historical order markets

An order can outlive its instrument's current catalogue entry. An in-window row
that cannot be normalized marks the owning history command `coverageGap`, even
when no orders can be mapped; it cannot prove completed coverage. Available
mapped orders retain their sizing and identity. An unrelated instrument or a row
outside the requested time window does not mark that window incomplete.
Symbol-scoped order history with no market metadata refuses locally rather than
returning a successful empty result. No symbol or contract size is guessed.

## Order-history financial projection

Ordinary derivative order history retains the native `pnl`, `fee` and `feeCcy`
from [OKX orders-history](https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order-history-last-7-days).
`realizedPnl` is the venue's gross order close PnL, excluding its fee. It is not
the position-history net `realizedPnl`; no fee or funding is added to it.

For SWAP and supported EEA FUTURES, native `fee` is an accumulated signed
fee/rebate total: a negative charge becomes positive-cost `fees`, and a positive
credit becomes separate positive `rebate`. `feeAsset` preserves `feeCcy`; a
credit also carries that currency in `rebateAsset`. The reported aggregate
cannot reconstruct separate gross fees and rebates across the order's fills,
so the projection does not invent the unreported counterpart. No monetary
amount is converted with contract size or price, including BTC-settled orders.

Missing, null, blank, malformed and non-finite monetary strings remain absent;
a reported zero remains zero. Non-financial order fields, query scope, paging
and write behavior are unchanged. Adding these fields does not promote the
orders axis from unmeasured: an independent financial check is still required.

## Hedge leg on order rows (TEAL-487)

OKX documents `reduceOnly` for net mode only, and ignores it in long/short mode. Every ordinary
and algo row therefore carries its own `posSide` as `Order.positionSide`: `long` or `short` only,
so `net` and rows without one leave it unset. Contract and
frame bits: `sdk-rs/venues/binance/README.md` "Hedge leg on order rows".

## Global cash Spot

`okxspot` and `okxdemospot` load the SPOT catalogue and use the same
signer and broker tag as the corresponding Global swaps venue. Demo uses
`openapi.okx.com`, `wspap.okx.com`, and `x-simulated-trading: 1`.
Balances use trading-account cash and available amounts for each currency.
An account push received during the balance read takes precedence for the
currencies it contains. A refresh requested during a read, such as after a
reconnect, is followed by another read. The USD total starts with the first
full read, because OKX may split its first account push. It waits for a price
only when OKX gives no valuation. A listed coin that OKX values at zero counts
as zero until its first public price. The Spot position section is empty.

Amounts are in base units. Regular market orders use `tgtCcy=base_ccy` and
disable OKX's automatic size reduction for insufficient funds. Use a sized
stop-loss or take-profit for a native `conditional` order. To send a
standalone OCO, submit a sell `conditional` with a base amount, both
`stopLoss` and `takeProfit`, and no separate `price` or `triggerPrice`.
Both legs trigger on the last trade and execute at market. `linkedSellExits` says
so to hosts (TEAL-1285); `reduceOnly` and `close` are accepted on it and not sent. A
buy pair, or a sell whose take profit is not above its stop loss, is refused before
sending, never split into two orders. Moving one leg goes
through amend-algos and keeps the other. OKX can't remove one: on Spot it answers
`51543`, "you can only adjust the price and quantity", so cancelling one leg alone is
refused before sending and both are cancelled together. Checked live 2026-12-27, with a
minimum-size pair: it reserves the coins once, each side moves in place under the same
algoId, and when one side fires the algo reads `effective` and the other is gone.

`linksRestingExits`: that pair may name a resting stop-loss or take-profit in
`replacesOrderId`, repeating its price and size, and takes that order's place. OKX Spot
adds no second side to an open algo (`51543`, checked live in both directions; the order
stays as it was), and that order reserves the coins, so a pair placed beside it is
refused (`51008`). Futures positions do allow the join above. So the open order is
cancelled first, then the pair is placed: about 0.4 s without either, measured from the
cancel's send through a proxy. This shares the trailing stop's cancel, place and restore
steps:

- Refused before the cancel: the order changed, already has two sides, executes at a
  limit price, or the last price is stale or not between the two prices.
- A cancel that is refused, unconfirmed or finds the order gone (`51400`, it may just have
  fired) places nothing. A gone order is read again at once, so its
  row does not stay open; a trailing stop's edit does the same.
- A pair that is refused, or that never left, puts the old order back once, under a new algo
  ID, and the command still fails. A moved trailing stop does the same.
- The put-back keeps the old order's `algoClOrdId`. OKX refuses it only while the first order
  is live (`51068`) and takes it again right after the cancel (checked live on Spot,
  2026-12-29, for a stop and a take profit). If OKX still answers `51068`, the put-back goes
  out once more under a fresh ID and the orders are read again. A bracket's stop stays tied to
  its entry through that, however often it is put back. Under a fresh ID only this client's
  memory holds the tie: a restart, or a put-back whose reply never came, loses it.
- An unconfirmed pair or restore sends nothing more and says which of the two is in doubt.
- A pair or put-back that never left is not called refused. A plan the engine has ended
  refuses the put-back as well as the pair; the trader is then told there is no protection.

`tests/fixtures/spot-linked-pair.json` holds the recorded replies.

A generic buy
trigger requires an execution limit because OKX documents base-currency
market buy sizing for `conditional` and regular market orders only.
A sell with `reduceOnly` or `close` is sent as a plain cash sell: it can only
spend held coins, and OKX refuses more. A buy with either is refused before
sending, whatever its kind, because Spot has no short to reduce. The engine
refuses it for every Spot venue, and a batch holding one is refused whole.
A stop needs a size, so `supportsInfinityStops` is false, and a resting sell
stop holds its coins.
See [OKX place order](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order)
and [OKX algo orders](https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-place-algo-order).

Fills can be read for the whole account, unlike the swap venues: Spot has no
income ledger to name the traded symbols. OKX trade IDs are unique per
instrument only, so rows are keyed by instrument and trade ID. Fills of a pair
OKX no longer lists are kept, since their sizes are already in base units.

From the repository root, build the family's WASM with
`bash sdk-rs/harness/build.sh --venue okx`. Generate a lifecycle tape with
`node sdk-rs/harness/private-tape-okx-spot.mjs --venue okxspot --out /tmp/okxspot.jsonl`
and run `node sdk-rs/harness/gate.mjs --venue okxspot --tape /tmp/okxspot.jsonl --books '' --correctness-only`.
Use `okxdemospot` to replay demo. The gate compares signed requests and
the expected account and command results. It reports its missing TypeScript
oracle marker for both Spot variants.
