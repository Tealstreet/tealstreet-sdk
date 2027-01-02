# Candle query time bounds

Kline `startTime` and `endTime` are serialized as integer milliseconds, including
trailing windows computed from a fractional synchronized clock (ESW). Finite
fractional bounds are truncated only after time validation; calendar-month
subtraction and each profile's trailing-limit policy remain unchanged.

# Binance portfolio-margin best quotes

PM uses USD-M public market data. Its store ticker's bid and ask come from the
all-market `!bookTicker` stream on the public socket, as on USD-M. Every symbol
with an open order book also streams `<symbol>@bookTicker`. These subscriptions
work without private credentials, replay after reconnects, and follow the book's
subscribe and unsubscribe.

Binance documents the all-market `!bookTicker` stream at a five-second cadence
and individual symbol book tickers as real time. An open book's ticker therefore
stays level with its independently streamed depth book during a price move. Both
streams deliver that symbol, so a quote older than the last applied update id
(`u`) is ignored. That id is kept per symbol across book unsubscribe and
resubscribe and resets when the public socket reopens, in case the new
connection restarts the sequence. A REST seed carries the same id as `lastUpdateId`: a seed older than
the applied stream quote keeps that quote, and a newer one moves the id with it. See [Binance's public stream documentation](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/public).

PM streamed every market's own book ticker until AGT-175. That came to about 950
subscriptions and over 10,000 frames a second for each account. Each quiet market
was then a separate topic, and its silence passed the client's staleness
thresholds. A measured three-minute window had 90 such topics, so a perfectly
connected account showed delayed or disconnected. Message statistics now record
`!bookTicker`, plus one topic for each open book.

REST `ticker/bookTicker` still seeds startup prices. Daily ticker and mark-price
frames update their own fields without overwriting PM bid/ask. The fixtures in
`tests/pm_ticker_bidask.rs` model a 0.1% move between all-market samples and
assert that an open book's ticker and depth book agree on the venue's best prices.

The PM replay adapter in `sdk-rs/harness/binance-protocol.mjs` pairs each depth
subscription the TypeScript reference sends with that symbol's `@bookTicker`.
The replay gate already excludes `!bookTicker` from strict comparison.

# Legacy TypeScript placement policy

Placement retains the existing venue behavior. Formatting a batch before I/O
does not validate every lot against native minimum quantities or notionals.
A venue refusal can therefore follow an accepted order. USD-M/PM attached algo
orders retain their whole intent quantity, and derivatives can continue later batches
after a definite per-row refusal. These are known legacy partial-placement paths.
One former path is closed: a USD-M/PM `conditional` or trailing entry with an attached
stop-loss/take-profit used to be placed without its legs, and now refuses before any
write with the engine's shared `stop_entry_legs_refusal` copy (AGT-115).

| Audit path | Legacy reference evidence | Verdict |
| --- | --- | --- |
| Maximum-quantity splitting | `binancespot.exchange.ts:535`, `binance.exchange.ts:1830`, `binanceinverse.exchange.ts:915`, `binancepm.exchange.ts:902` | TS-partial |
| Batch chunks | `binance.exchange.ts:1970`, `binanceinverse.exchange.ts:928`, `binancespot.exchange.ts:576`, `binancepm.exchange.ts:1005` | TS-partial |
| Separate TP/SL children | `binance.exchange.ts:1851`, `binanceinverse.exchange.ts:887`, `binancespot.exchange.ts:550`, `binancepm.exchange.ts:916` | TS-partial |
| Cancel-replace | `binance.exchange.ts:1597`, `binanceinverse.exchange.ts:794`, `binancespot.exchange.ts:445`, `binancepm.exchange.ts:817` | TS-partial; USD-M/COIN-M limits now modify, PM/Spot limits check PERCENT_PRICE first (see Limit amends) |

Reference files live under `packages/safe-cex/src/__tests__/reference/binance/`.
The PM Algo Service migration at `274a20d5e` changes its conditional route while
preserving its allocation and regular-before-conditional dispatch policy.
Native lot rebalancing, whole-plan filter refusals and new fail-stop rules are
outside this parity change. Engine-owned transport classification remains in
place. Binance does not adopt `WritePlan` as a dispatch gate.

An order above the maximum is split by the shared `num::split_lots` (TEAL-1400), so its lots add up to exactly the
order. `legacy_lot_allocation` records all four profiles' wire quantities for 26/5/1 (`5,4,4,4,4,4,1`), 22/10/2
(`8,6,6,2`), and 12/5/1 (`4,3,3,2`), where the inputs are amount/maximum/step. A remainder below the native minimum
is still sent as its own lot.

Attached Spot and COIN-M SL/TP children each keep the whole adjusted intent
quantity. For amount 11/max 5/step 1, the primary entry is `[4,3,3,1]`, while SL and TP are each `[11]`; standalone stops retain the primary split policy.

A Spot limit order, IOC and FOK included, refuses attached SL/TP before anything is sent
(`refusesRestingEntryLegs`, TEAL-1285): the children are orders of their own, sent without
waiting for the fill, so one could fill although the entry never did. Market orders keep them.

After a definite native batch item refusal in a successful HTTP response, USD-M
and COIN-M continue later chunks and attached children, matching the reference's
per-item logging loop. Returned signature-error rows also continue without
resending the batch; whole-request signature handling retains its existing policy.
A genuine Unknown row instead stops all later writes for the action, including
later lots, chunks and attached children, and is never retried. This is the
recorded stop-after-UNKNOWN parity exception (Sean/daxx, 2026-11-08): the TypeScript
batch loop continues even for a native item timeout or uncertain rate response.
An HTTP request failure stops the serial placement path, including later algo
children. The putback-3356 brief preserves master's existing Rust protective
fallback: after a proven cancellation and a definitely refused stop replacement,
it attempts the captured original once, including its native trailing callback
rate and activation price. Unknown replacement outcomes never add a put-back.
The reference's `updateOrder` only cancels then places and propagates failure
(`binance.exchange.ts:1597-1618`); the retained fallback is explicitly master Rust
behavior, not a claim of TypeScript parity. Successful, refused and ambiguous
put-backs retain master's protection reporting and no-resend rules.

| Failure path | Legacy behavior | Reference evidence |
| --- | --- | --- |
| Split lots / chunks: USD-M, COIN-M definite native batch row refusal | Continue later writes | `binance.exchange.ts:1997`, `binanceinverse.exchange.ts:937` |
| Split lots / chunks: HTTP failure, including Spot and PM serial placement | Stop | `binance.exchange.ts:2012`, `binancespot.exchange.ts:586`, `binancepm.exchange.ts:1035` |
| Attached TP/SL: HTTP failure | Stop later children | `binance.exchange.ts:2029`, `binancepm.exchange.ts:1068` |
| Whole-position stop or take profit placed over an open one (USD-M, COIN-M): new one definitely refused after the old one's cancel landed | Put the old one back once, with its own price, trigger source and hedge side; never after Unknown, or when the cancel found it already gone | TS cancels, then places, with no put-back; Rust only (TEAL-1346) |
| Cancel-replace: replacement definitely refused after a proven protective cancel | Preserve master Rust's one exact original-stop put-back; no put-back after Unknown | TS cancel/place: `binance.exchange.ts:1617`, `binanceinverse.exchange.ts:808`, `binancespot.exchange.ts:459`, `binancepm.exchange.ts:834`; retained Rust: master `6890877e6`, `trading.rs:1388-1438` |

Binance allows one closePosition stop and one closePosition take profit per direction
and answers a second one with -4130, keeping the first; it never replaces. So on USD-M
and COIN-M **we** cancel the old one, right before its own replacement, never earlier in
the command. A price that would fire at once is refused before that cancel. -4130 is
checked before -2021, so sending the new one first can't test it. PM never cancels: the
refusal names the stop still open. -4509 (no open position) and -4130 end the put-back
only when the old stop gets them too. The put-back has no journal row; the refused
stop's row carries the final words.

Placement failures include the reporting-only `WritePlan` journal. Its indexes
follow prepared step order, with one row per native batch element; a conflicting
cancel is an Applied effect. The accepted rows retain their native IDs, uncertain
rows remain Unknown and an unissued suffix remains notSent. Native batch row
attribution is kept separately from the engine's aggregate physical classification.
The journal adds no filter validation, reallocation, retries or dispatch decisions.
It also reaches engine-owned unproven HTTP seals through the existing read-only
capture hook. Venue-authored Unknown failures and warnings include exactly
`We couldn’t confirm this change. Check your open orders before trying again.`; engine-owned seals retain their
existing canonical wording. A setting command (leverage, margin type, position or STP mode) ends with
`Check the setting before trying again.` instead, rewritten by the engine where the command finishes. Existing cancellation and amendment paths continue
to use their physical lifecycle journal.

| Pinned audit path | Recording-transport tests | Reference evidence |
| --- | --- | --- |
| Maximum-quantity splitting | `legacy_partial_placement::spot_split_lots_keep_the_legacy_partial_write_sequence`; `after_failure::split_lots_continue_after_a_definite_batch_item_refusal` | `binancespot.exchange.ts:535-547,576-594`; `binance.exchange.ts:1830-1844,1997-2011` |
| Batch chunks / below-minimum later order | `legacy_partial_placement::spot_native_minimum_is_not_a_new_whole_plan_gate`; `after_failure::later_batch_chunks_continue_after_a_definite_item_refusal` | `binancespot.exchange.ts:467-470,576-594`; `binanceinverse.exchange.ts:928-943` |
| Separate TP/SL children | `legacy_partial_placement::attached_algo_keeps_legacy_whole_quantity_after_split_parent`; `after_failure::children_follow_a_parent_batch_item_refusal_but_stop_after_a_child_refusal` | `binance.exchange.ts:1685-1714,1783-1816,1851-1905,2025-2040` |
| Cancel-replace | `after_failure::a_refused_stop_replacement_preserves_masters_protective_put_back`; restored `trailing_amend`, `coinm_algo`, `portfolio_margin` put-back controls; existing fill-race controls | TS cancel/place: `binance.exchange.ts:1597-1618`, `binancespot.exchange.ts:445-460`; fallback preserved from master Rust per putback-3356 |
| Unknown parity exception: split lots, chunks, children | Three `after_failure::a_native_item_timeout_stops_*` pins for USD-M and COIN-M; `request_context::a_native_batch_item_rate_limit_stops_lots_while_definite_refusals_continue` | TS continues at `binance.exchange.ts:1997-2011,1685-1714`; `binanceinverse.exchange.ts:937-941`; Rust stops by the recorded exception |

`after_failure::a_later_gateway_failure_keeps_accepted_refused_unknown_and_unissued_rows`
also pins an accepted batch followed by a mixed refused/accepted batch, then HTTP
503. The caller retains the complete 16-row journal and native accepted IDs,
including five Unknown dispatched rows and the final unissued row. The engine's
canonical unknown-after-refusal message remains unchanged.

## Entry-cancel TP/SL cascade (TEAL-19)

USD-M, COIN-M and PM place attached TP/SL as standalone algo orders, so
cancelling only the entry used to leave its legs live. Since TEAL-19 (option c),
cancelling an entry with zero fill also cancels its legs. A partly filled entry
keeps them. The link and budget helpers live in `safe_cex_engine::bracket_link`.
OKX keeps its own link code, which also links split lots (TEAL-185).

**The link.** A single-lot bracket shares one client ID stem: the broker prefix,
random characters, then `LK` and a two-digit write count. The count sits at a
fixed offset, the last five characters of the ID, so any client recognises the
link. IDs are 36 characters on USD-M and COIN-M and 32 on PM. The count
(base 62, 1–3,843) is how many writes can follow the entry's batch up to its
last leg. A placement with more is refused before any write. The
256-request command cap already keeps every placement under that limit.
- The entry's `newClientOrderId` adds `B`, `S` or `T`: the legs it was placed with.
- Each leg's `clientAlgoId` adds `s` or `t`.
- A caller client ID of the full length with `LK` at that offset is refused.
  Plain generated IDs are at most 31 characters, so they never carry it.

**The cascade.** For each entry with a link and no fill in the store, the
same `CancelOrders`/`CancelOrdersWithSymbols` command:

1. cancels the entry as before;
2. reads it back (`GET order`, by `orderId`, or by `origClientOrderId` on PM).
   An unlinked client ID ends the cascade there;
3. if Binance reports `CANCELED` with `executedQty` exactly 0, reads each leg the entry
   names by its `clientAlgoId` (`GET algoOrder`);
4. cancels a leg only if it is `NEW`, carries the exact linked ID and symbol, is
   on the entry's opposite side, and is reduce-only or on the entry's hedge
   position side. A leg this command already cancels is skipped. A matching leg
   that is `CANCELED`, `EXPIRED`, `REJECTED` or `FINISHED` has nothing left to
   cancel. Its held row ends as a confirmed cancel would end it, only when bound to
   that leg's Binance ID: `FINISHED` as closed, the others as cancelled. A leg
   Binance no longer finds carries no ID, so its held row is left to the orders
   snapshot, which that answer asks for. `TRIGGERING`, `TRIGGERED` or any other status may have a live child
   order, so it is named, never counted as resolved. A cascaded PM
   leg's cancel is proven like any PM algo cancel (see PM algo cancel read-back).

USD-M places conditional orders with `POST /fapi/v1/algoOrder`; single and
cascaded leg cancels use `DELETE /fapi/v1/algoOrder` with `algoId` (reads can use
`clientAlgoId`). Regular entry cancels use `/fapi/v1/order` with `orderId`. Symbol cancel-all sends
both `DELETE /fapi/v1/allOpenOrders` and `DELETE /fapi/v1/algoOpenOrders`.
These routes follow [Binance's USD-M trade API](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade).
An algo cancel's `-2011` or `-2013` on its owning endpoint settles that leg:
it ended between the read and cancel. A native refusal or ambiguous 2xx reply to
a cascade leg cancel keeps its original failure in the command journal and names
that leg as possibly open, but the independent remaining legs are still checked
and cancelled. Unknown cancels are never resent. Transport failures and HTTP 503
also continue bounded sibling cleanup through the engine-owned independent plan
(TEAL-362; `sdk-rs/README.md`). The original Unknown journal row remains. At the
deadline, unresolved or unchecked legs still ask the user to check open orders
and cancel them if still there. PM retains its separate targeted read-back requirement.
If the one allowed signature resend is refused before submission, its in-flight
leg is named as possibly open alongside queued legs. A successful resend leaves
no warning about that leg.

**A gone entry whose stop the same command names** (TEAL-1361). `-2011` on an entry
says it is not open, never that nothing of it filled. Its read-back then goes out
before any stop is cancelled, and its named legs are cancelled only when the row shows
it cancelled with `executedQty` 0. With a fill from any source, another status or no
answer they are kept, and each one's result is "not sent". The entry's own result
follows its row. A USD-M or COIN-M stop's row lacks its client ID, so `algo_clients`
keeps it from the open-algo list and `ALGO_UPDATE`; where neither gave one (a frame-fed
engine), a stop of the same symbol on the opposite side counts as the entry's.
The same goes for an entry whose own cancel Binance refuses: it is still open, so its named
stops, and those that count as its own, are kept.

**A possible fill always wins** (TEAL-178). Every source that can report an
order's fill calls one intake (`report_execution`) before its own acceptance
checks run: order updates and `TRADE_LITE` trades, open-orders rows, cancel,
batch-cancel and modify answers, read-backs, client-ID lookups, and order and
fill history rows. So a row those checks reject, such as an open-orders census
refused because the cancel already ended the entry, still counts.
- Each report reads as a fill, as zero, or as doubt. A figure that is missing,
  unreadable or negative is doubt. So are contradicting figures: a last fill
  above the cumulative fill, a fill above the order's size, a `FILLED` or
  `PARTIALLY_FILLED` status with no fill, or a trade that fills nothing.
- A report that fails its full decode is read again for its order and fill
  figures alone, so a readable fill in it still counts. One that names no order
  (or a private message that is not JSON, or an open-orders page that can't be
  read) is doubt for every running cascade.
- History pages decode row by row, so a row that can't be read never hides the
  rows after it; the page still fails. Such a row is read for its order and fill
  figures alone. One naming no order is doubt for its symbol (the page's, when
  even that can't be read): for each running cascade there, and, kept past the
  command, for each held order there that may be a linked entry. A page that
  is not an array at all is doubt for every running cascade too.
- The intake keeps every fill or doubt reported for an order that may be a
  linked entry, by symbol and Binance ID, across commands. A report's own
  client ID decides: linked is kept, plain is not. Fill-history rows carry no
  client ID, so such a fill is kept only when the order's held row (open or
  lost copy) carries a linked client ID or none, or a running cascade's entry
  has its Binance ID. NX's historical fill ingestion therefore never fills the
  record with other orders. Doubt with no client ID is kept unless a held row
  shows the order plain.
- The record holds up to 4,096 orders. When it is full, it first lets go of
  orders no held row or running cascade names any more, since no cascade can
  act on them. If it is still full, it lets the lowest Binance ID of its fullest
  symbol go, and that order alone (by its Binance and client IDs) is doubt from
  then on, never proof of no fill. Nothing else is. That doubt ends when a
  report names the order again, or once nothing holds it: the doubt set is
  pruned to held orders once past 4,096 and twice its size after each prune, so
  it is bounded by the orders the store holds. There is no per-symbol floor.
- Residual: a report for an order the store does not yet hold, and no cascade
  names, is kept only until the record next fills.
- While a command runs, each cascading entry also has its own fill record. It is
  dropped when the command ends.
- A report counts as the entry's fill only when its symbol and Binance ID are the
  entry's. Another Binance order that reused the entry's client ID (PM) is not
  the entry. When the entry's Binance ID is not yet known, a report matching only
  its client ID is doubt.

The check also reads the entry's store row or lost copy, and Binance's per-order
fill evidence. The cascade keeps each entry's Binance ID itself, from planning
or its read-back.

The entry also counts as possibly filled when the private stream is down as the
command plans, or drops while it runs. This includes a close, an idle timeout and
`listenKeyExpired`. A frame-fed engine owns no stream; its frames reach the store
directly. A REST-only engine (a payload signer) has no private stream either, so
its cascade rests on Binance's read-back, as before TEAL-178.

The check runs at the read-back, at each leg read, before each leg cancel is sent,
and once more as the command ends. A possible fill keeps every leg not yet
cancelled. Each leg already cancelled is named as possibly leaving the position
unprotected, to be placed again. That command then fails with outcome None, even
when every cancel was acknowledged. A fill Binance reports only after the command
has ended cannot change its result.

An unprotected note opens with "We couldn’t confirm this order. Check Open Orders
and Positions before trying again." This is NX's `UNKNOWN_ORDER_OUTCOME_MESSAGE`,
which keeps the notice on screen. The phrase is true here: Binance read the
entry back as cancelled unfilled, yet it may have filled. A doubt note that kept
every leg opens with it too, for the same reason. Only a reported fill that kept
the legs is informational. Unprotected notes come first in the detail.

A rowless own order's stand-in (see Lost-row cancels) is read back too on
USD-M and COIN-M, since only Binance's row shows its link; on PM its client ID
shows it. Until its row is read it is named as an order, not an entry. Legs come
from Binance, not the store, so a cancel sent before the private stream delivers
them still finds them. Each of these ends the command by naming what `may still be
open`:
- a refused, lost or engine-sealed leg cancel, other than an algo cancel whose
  owning endpoint reports it already gone;
- in a command that covers a linked entry, the user's own algo cancel that fails,
  by its kind and ID (as that entry's leg when its client ID shows it);
- an entry read-back that fails, belongs to another order, or is not `CANCELED`;
- a named leg Binance has no record of (`-2013`/`-2011`) on an entry younger than
  `(count + 1) × 40 s + 5 s`, since its placement may still be in flight. Each
  write is at most two 20 s attempts. Binance refuses a request stamped more than
  1 s ahead of its clock, which bounds the reader's clock error; the rest is
  margin. On an older entry the leg was never placed;
- a leg row that fails the checks above, or a matching leg in any status other
  than `NEW` or the four ended ones;
- an entry the read-back shows ended with a fill. Its legs stay for the filled
  part, and the command says so. The fill reaches the stored row with the cancel
  reply's own rules, so a `-2011` cancel that marked it cancelled unfilled is
  corrected;
- an entry the read-back shows still open with a fill (`PARTIALLY_FILLED` after a
  `-2011` cancel). Its fill is kept in the store and with Binance's fill evidence,
  open orders are read again, and the entry is named as possibly still open with
  its legs kept.

Every terminal path also names unsent cascade calls, including one a failure
stops just before sending, such as a PM leg still settling at the command bound. When the detail would
overflow the roughly 4 KB terminal text budget, each warning present keeps its
own sentence and lists its entries compactly, ending in "and N more": first the
entries that filled after the cascade cancelled a leg ("may be unprotected.
Place them again"), then, when any order may still be open, every linked entry
the cancel covered. The text opens with whichever of those it carries.

Entries placed before this change and split entries (above the maximum
quantity) have no link. Their legs stay open after the entry is cancelled, as
before. Symbol cancel-all is unchanged. On USD-M and PM it already cancels every
algo order of the symbol. COIN-M cancels the algo rows its store holds.

**Residual.** A plain USD-M or PM order with a full-length caller ID crafted as
`…LK<count>S|T|B`, placed before this change, reads as linked. If software
outside this SDK also placed a matching reduce-only algo on the opposite side
with the exact linked `clientAlgoId`, that algo would be cancelled. This SDK
never gives algos caller IDs, and COIN-M accepts no caller IDs. This is the
same residual OKX accepted.

**Live check** (team PM key, 2026-12-01, DOGEUSDT, this build's engine through
the Tealstreet proxy):
- control: cancelling only the entry left both legs `NEW`;
- a full bracket placed by one engine and cancelled from a fresh one: both legs
  were cancelled;
- an SL-only bracket: its leg was cancelled;
- each was confirmed by separate open-order reads.
USD-M and COIN-M were not live-checked: the team has no key for those accounts
yet.


## Reading the order list

The open orders are read at startup and again as soon as the account stream opens, the first
time as after a reconnect: an order placed before the stream opens is pushed to no one. A
startup list still in flight is followed by that second one. A normal start therefore makes
two reads (`openOrders` and the open stop orders each time; Spot reads `openOrders` alone),
as before; the second used to wait 10 s.

Each order event also asks for a read 10 s after the last event of a burst. Events less than
10 s apart postpone it to at most 30 s after the first, so they cause at most two reads a
minute. Events further apart than that each get their own read. One that falls due while
another read is out goes out when that one ends. A cascade's leg that Binance no longer finds
also asks for a read, so its row does not stay open on a quiet account.

## User data stream outages

A failed listenKey create retries from 5 s up to every 60 s, a failed keepalive every 60 s. Each failure
is a `stream.unavailable` warning. The fourth in one outage is the only error, and from there the text
says how long the outage has lasted; only an open stream (or an accepted keepalive) ends it. A refusal,
such as a bad key or an inactive account, is an error at once, because no retry ends it.

## Limit amends

A USD-M or COIN-M LIMIT amend is one native modify, `PUT /fapi/v1/order` or
`PUT /dapi/v1/order` (symbol, orderId, side, the order's whole quantity and
price). This deliberately departs from the TypeScript reference's cancel-replace
(TEAL-30). Binance documents that a modify failing PRICE_FILTER, PERCENT_FILTER or
LOT_SIZE "will be rejected and the order will stay as it is". A cancel-replace
there loses the order whenever the venue refuses the replacement, as AsterDEX
did in Sentry TEALSTREET-NEXT-ENF.

- A refusal reports `Your <symbol> order was not changed: <venue text>`
  (Rejected), and nothing else is sent. The modify-count limit (-5026 USD-M,
  -4198 COIN-M; "less than 10000" per order) says so plainly, and so does an
  order Binance no longer has (-2011/-2013). Neither falls back to cancel-replace.
  -2011, -2013 and -4000 (INVALID_ORDER_STATUS) also refresh open orders, since
  the row may have filled or been cancelled. USD-M -5043 (a modification already
  pending) says another change is still pending and asks the user to check first.
  A reduce-only refusal (-2022) carries the engine's one reduce-only reason.
  Every other modify code in Binance's futures error tables is a refusal that
  keeps the order: -5024/-4199 (symbol not trading), -5025/-4196 (LIMIT only),
  -5028/-4188 (outside the matching engine's recvWindow), -5029 (modified
  notional), -5047 (reduceOnly inconsistent with the order), and the filter codes.
  -1000, -1006 and -1007 stay Unknown. Codes come from the documentation; no live
  capture was taken.
- SAME_ORDER (-5027 USD-M, -4197 COIN-M) completes the amend: the order already
  has that price and size.
- A 200 whose row names this order is applied to it. NEW, PARTIALLY_FILLED and
  FILLED moved it; CANCELED, EXPIRED, EXPIRED_IN_MATCH and REJECTED report that
  it ended instead of moving and mark the row. Anything else, a row for another
  order or symbol, a 408/5xx, a 429 or no answer stays Unknown and is never resent.
- Binance cancels the order instead of modifying it in two cases. A size at or
  below the filled amount is refused locally before any request. For a post-only
  (GTX) order, Binance cancels it if the new price would execute immediately, and
  answers 200 `CANCELED` (Sentry TEALSTREET-NEXT-DZG). The
  `!bookTicker` stream is sampled every 5s, so the modify first reads the symbol's
  live `ticker/bookTicker`, unsigned. A buy at or above the ask, or a sell at or
  below the bid, is refused NotSent (`Your <symbol> order was not changed: as
  post-only, …`), and so is a quote that cannot be read. The order keeps resting.
  If the book moves between that read and the modify, a 200 `CANCELED` or -5022
  says `Your <symbol> post-only order was cancelled: its new price would have
  filled immediately`, kind `rejected`, with `venueCode` `-5022` only when Binance
  sent that code (TEAL-502). The outcome stays the engine's: the modify is journaled
  as accepted with the cancel as its effect, so it is neither `rejected` nor
  `unknown`. The modify is never resent.
- A reduce-only USD-M limit sends `reduceOnly=true`, so Binance skips the notional
  minimum as it does at placement. COIN-M documents no such parameter, and hedge
  mode refuses it (Binance marks hedge-mode closes reduce-only), so neither sends
  it. No local notional or lot check is added: Binance validates the modify and
  keeps the order.
- An `AMENDMENT` push moves the row's price and size, including on a partly filled
  order, so a lost modify answer still leaves the row right.

### Lost native modify answers (TEALSTREET-NEXT-EZ4)

An Unknown USD-M/COIN-M native limit modify still fails the original command as
Unknown and is never resent. Previously, the private stream and fenced
open-orders refresh repaired the order row without resolving the user's amend
outcome. The venue now also makes one signed, read-only `GET /fapi/v1/order` or
`GET /dapi/v1/order`, by the original symbol and native order ID. It has its own
20-second bound and no retry, including in a frame-fed page writer. It uses the
page's read credentials and original command ID; source-host events cannot settle
that command. The venue's existing request-weight/418/429 background-read pause
skips the query and leaves Unknown, with no deferred retry. Existing account
reconciliation is unchanged.

A valid native row with the requested price and whole quantity, in NEW,
PARTIALLY_FILLED or FILLED state, confirms the requested state and updates the
row. A later local mutation or any intervening Store order revision invalidates
that read's evidence, so it cannot overwrite a newer stream update or settle an
older intent. Unreadable, foreign, missing, terminally cancelled or mismatching
rows, read failures and timeouts leave Unknown. A mismatching immediate query
cannot prove that the original request will never apply. A newer source frame
also invalidates an in-flight page query. PM and stop cancel-replace are outside
this path. No other `FRAME_FED_VENUES` currently has this amend-reconciliation
event or an equivalent frame-fed skip of its confirming one-order read.

The result travels on the existing `engine-event` channel as
`order.amend_reconciled` at info level, with numeric original `command`, `orderId`,
`symbol`, `phase: "reconciliation"` and `outcome: "applied" | "unknown"`. The
original command terminal, journal and audit remain Unknown. Hosts forward the
follow-up after the original command observer retires. Consumers must match its
command to the original intent and preserve their account/wake/visibility fences;
the SDK's generic info log alone does not settle an amend toast.

For TEALSTREET-NEXT-EZJ, a proven readback also lifts the original command's
exclusive symbol admission fence, so a fresh user command can proceed. The
original Unknown is never rewritten or resent. A fence shared with another
uncertain write, an unattributed/account fence or a newer fence still requires
the existing complete order reconciliation; a single-order proof cannot clear it.

The tunnel checks readiness before claim: a known disconnected socket sends
nothing and follows preparation failure/repreparation. Once dispatched, a lost
tunnel connection cannot prove whether Binance received the write and remains
Network/Unknown. No exception text grants a resend after handoff.

PM keeps cancel-replace for limits, although Binance publishes `PUT /papi/v1/um/order`.
Spot and Options have no modify. Every stop, take-profit and trailing stop is an algo
order, which the modify endpoint does not accept.

### Linked Spot orders (TEAL-1285)

Orders placed as a Binance order list (OCO, OTO, OTOCO, OPO, OPOCO), for example on
Binance's own site, share an `orderListId`. Binance: "Canceling an individual order from an order
list will cancel the entire order list" (`DELETE /api/v3/orderList` notes). A Spot amend cancels
first, so it would lose the other side with nothing placed for it. An amend, of price or
size, of any order in a list is therefore refused NotSent, and both orders keep resting.
Membership comes from `orderListId` in `openOrders` and `g` in `executionReport`; -1 or an
absent field means no list. The last order left of an OTO is still refused, because the row
does not say whether its partner has finished.

A frame-fed engine learns the membership from `VENUE_STATE` (the kind byte of the Spot rows,
TEAL-1561). When a source does not say, an edit first reads the order (`GET /api/v3/order`,
2 s at most, beside the price band's read) and is refused NotSent if that fails. Every other
Spot edit sends what it always did. Orders with our own client-ID prefix need no read: we place no lists.

A cancel that names one linked order but not its open partner is refused NotSent and names the
partner. Both named together, and Cancel all, go out as before. With the membership unknown the
cancel goes out at once. The answer is either that order, whose `orderListId` is then read
(`GET /api/v3/orderList`) for the partners our store still shows open, or the whole list with
its `orderReports`. Either way the trader is warned of every other order that ended. That read
only names them: the cancel's own result never depends on it.

### Price band before a cancel-replace

A PM or Spot LIMIT amend checks the replacement's price against the symbol's
PERCENT_PRICE band before the cancel. A replacement that would break it is refused
NotSent with `Your <symbol> order was not changed: Binance accepts a <side> limit at
most|least <limit> right now (<source> <reference> × <multiplier>), so its replacement
at <price> would be refused after the cancel`. `<source>` is the mark price, the
reference price, the N-minute average price or the last price, and `<limit>` is the
furthest tick inside the band, computed exactly in decimal. Nothing is cancelled (Spot
sends only its unsigned reference read), and the order keeps resting. The legacy
TypeScript reference has no such check; it cancels and lets the replacement fail.

- **PM (USD-M filter):** `PERCENT_PRICE`. A buy may be at most mark × `multiplierUp`, a
  sell at least mark × `multiplierDown`. The other side is open, as Binance documents.
  The reference is the store's mark price, which is also Binance's reference.
- **Spot:** `PERCENT_PRICE_BY_SIDE` (every symbol carries it): a buy must fall within
  `bidMultiplierDown`..`bidMultiplierUp`, a sell within `askMultiplierDown`..`askMultiplierUp`.
  A plain `PERCENT_PRICE` bounds both sides, and is used only when BY_SIDE is absent.
  Binance measures against its own reference price, or, when that is null, the average
  over the filter's `avgPriceMins` (the last price when it is 0). The store holds none of
  these, so the amend first sends an unsigned `GET /api/v3/referencePrice`, and the
  cancel waits for the answer. A null reference or a 400 `-2043` (no reference ever set)
  then reads `/api/v3/avgPrice`, whose `mins` must equal `avgPriceMins`, or
  `/api/v3/ticker/price` for a window of 0. Spot refuses signed parameters on these
  endpoints (`-1101`). An unreadable answer, a foreign symbol, a non-positive price, a
  mismatched window or an unknown `avgPriceMins` refuses the amend NotSent: a blind
  cancel is what this check exists to prevent. The reference can still move between
  the read and the replacement. The replacement carries the price the band approved
  and the reference that approved it. If a tick-size refresh in between re-rounds it
  past an edge, it takes the furthest tick inside the band instead (PM likewise). When
  the new tick leaves no price inside the band, the readback refuses before the cancel;
  after the cancel, the amend fails as cancelled-not-replaced rather than send one.
- Bands are parsed with the exchangeInfo rows and applied only when that catalogue
  publishes, so a failed refresh leaves the previous band with the previous market.
- **No check:** an amend proceeds unchanged when the symbol has no band, or when a PM
  mark price is unknown (Spot refuses instead, as above). The check also never applies
  to Options (its exchangeInfo publishes no PERCENT_PRICE), to stops, take-profits or
  trailing stops (a stop's trigger sits outside the band by design), or to USD-M/COIN-M
  (the native modify keeps the order when it is refused).
- PM uses the store's mark as it stands. After a market-socket outage a stale mark can
  refuse an amend Binance would accept (the order keeps resting), or pass one it refuses
  (as before this check).
- The size-only amend is checked too: its replacement carries the resting price, which
  a moved reference can have left outside the band.

## A close beside resting closing limits

In one-way mode Binance refuses a reduce-only order with `-4118` when it and an open order on the
same side would together be larger than the position ([USD-M error
codes](https://developers.binance.com/docs/derivatives/usds-margined-futures/error-code): it
"would create an opposite-side position and lead to insufficient margin").

Measured on Portfolio Margin USD-M on 2027-01-01, each resting order for the whole size: only a
resting limit causes the refusal, for a close of all or half of the position. Beside a stop alone
or a take profit alone the close fills, and that order stays open. With all three resting, the
close fills once the limit alone is cancelled. In hedge mode the close is not refused. Plain
USD-M and COIN-M take the same code path but are not measured.

- **A market close of the whole position** (sent alone, as every close button, hotkey, script,
  CLI `close` and nuke does): the closing limits of the same symbol and side are cancelled,
  never a stop or take profit, and the close is sent once more with the same client order ID.
  The refusal is classified `RefusedResend`, so the engine's journal permits that one resend
  and no other. An `orders.replaced` notice says how many limits went.
- A cancel that is refused or unanswered ends the command: the close is not sent again and the
  error says that the position is still open (on a 5xx the engine's `UNKNOWN_AFTER_REFUSAL`
  stands, and the caller reads the position). So does a second refusal. An unanswered close,
  first or second, is never repeated; after the second the error says that the position may
  still be open. A limit that is already gone does not hold the close.
- **A limit on that side that is not reduce-only** may be there to open the other way. It is
  never cancelled; the error names it.
- **Any other reduce-only order** is refused, never cut, and the error names the limits.
- Without a limit on that side in the store, and for a close split over the market's maximum size or
  sent in a batch, Binance's own refusal stands.

## Bounded fill and order history

Bounded userTrades and allOrders reads treat limit as a physical page size.
A full page subdivides its current range into disjoint inclusive millisecond
windows and drains both before completing. Parent rows remain available on a
later failure; native IDs deduplicate parent/child overlap. All requests stay
under the caller's original read root and deadline. Unbounded requests and an
indivisible saturated millisecond retain explicit incomplete markers; the
latter needs an ID-cursor strategy before it can ever be called complete.

The TypeScript Binance positions fold sends its whole 14-day straddle lookback
through one native fill-range request per symbol. Existing seven-day windows
are preserved, and additional reads occur only when a physical page saturates.
All pages retain that request's original read root and deadline. The fold
reconstructs intervals after native draining and refuses an incomplete source.
Other venues retain their existing fill-read windows.

## Hedge leg on order rows (TEAL-487)

A hedge-mode order closes through its position side, and Binance reports it with
`reduceOnly: false`. Every USD-M, COIN-M and Portfolio Margin order row, from REST
lists and private streams, ordinary, conditional and algo alike, therefore keeps the
venue's own `positionSide` / `ps`: `LONG` or `SHORT` becomes `Order.positionSide`,
and `BOTH`, a missing or an unknown value leaves it unset. `reduceOnly` still says only
what Binance said. Spot and Options have no leg.

In the engine it is `OrderExtra::position_side`. It crosses hosts in bits 20-21 of the
ORDERS trigger word (`order_trigger_word`), which older readers mask off and older
writers leave zero, so either side of a mixed release reads "no leg", as before.

## Lost-row cancels

`CancelOrdersWithSymbols` plans from the store's row or kept lost copy
(`Store::lost_order`). For an id with neither (AGT-394), it plans a limit stand-in
on the named symbol, but only for a command carrying `own_orders`: the chaser or a
TWAP naming an order it placed, so the symbol is proven. Any other caller's rowless
id is refused NotSent (TEAL-23): -2011 on a wrong symbol would read as cancelled
while the order rests on its real one. The wire never sets `own_orders`.

The stand-in cancels on the order endpoint by our client id on Spot and PM, or by
Binance's numeric order id (a positive integer) on USD-M, COIN-M and Options. An
unknown market, or an id in the wrong form, is refused NotSent. `placement_acks`
holds only `CancelOrders` and `AmendOrder`, so a stand-in for an acknowledged
placement whose row has not arrived goes at once, planned as the row would plan it.

A validated cancel ack proves the stand-in cancelled. A -2011 answer means no such
order is open, filled or cancelled. It is answered as it is for a listed row (below), and no
store row is invented. On USD-M and COIN-M the stand-in carries the numeric id, so
-2011 records the same native evidence as for a listed row (`note_unknown_cancels`:
the id counts as gone until later snapshots keep listing it); Spot and PM record
none. The chaser then reads the venue's fills.

**Already gone.** A plain cancel answered `-2011` (or `-2013` on an algo order) ends as the order's own
row says (TEAL-1262, `src/gone_order.rs`): the variant's order read by native id, or by client id where
it has none, and the algo read for a conditional. The entry read a linked bracket already makes serves as
that row. An accepted cancel whose own row says `FILLED` is "already filled" with no read. See "A cancel that finds its order already gone" in `sdk-rs/README.md`.

## PM algo cancel read-back

PM answers `DELETE /papi/v1/um/algo/order` with `{"complete":true}` and applies the
cancel about 1.1 s later (seen live, TEAL-187), so the cancel is proven only by a
targeted `um/algo/algoOrder` read showing `CANCELED` with no triggered child. A
read that still shows our order `NEW`, or answers `-2013` (seen live in the same
window, before `CANCELED`), is read again every 500 ms, up to eight more times
(about 4 s), before the cancel ends Unknown ("could not be confirmed"). `-2013`
alone is never success. Only the read repeats: the cancel is never resent. Any
other read error, a foreign or triggered proof, or a target the store shows
filled or rebound ends Unknown at once. Each read still needs 20 s left in the
command's bound. Every such Unknown emits one `order.outcome_unknown` event naming
the acknowledged DELETE's request and status; a proven cancel emits none.

## Options causal open-orders read (TEAL-1006)

Options `refreshes_orders` is true, like the other variants. Binance's own connector describes
[GET /eapi/v1/openOrders](https://github.com/binance/binance-connector-python/blob/master/clients/derivatives_trading_options/src/binance_sdk_derivatives_trading_options/rest_api/api/trade_api.py)
as "all open orders" (weight 40 without a symbol) with no limit parameter; options have no
trigger orders. An order on a contract the client does not carry is skipped, does not block the
cover and is never claimed as absent; a carried row that does not map, or a row naming no
contract, fails the whole read. Options have no order stream
here, so a placement answered while a read is out fences that read.
