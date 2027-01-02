# KuCoin socket recovery

Every detail, snapshot-shard, and private feed has its own engine `Supervisor`.
Reconnects back off exponentially with deterministic jitter and POST a fresh
role-specific bullet token. A 10-second acquisition/connect deadline retires
hung requests; per-feed generations reject late token replies. Failed token
requests no longer burst immediate retries.

The bullet response still selects the endpoint and heartbeat timings. Native
welcome and mandatory-pong deadlines remain independent of general data traffic:
an early pong cannot replace welcome, and ordinary data cannot satisfy an
outstanding ping. The Supervisor supplies the negotiated ping cadence; only
welcome marks a session authenticated and starts subscriptions. Futures REST
account reconciliation starts at launch and does not wait for the private socket.

KuCoin Spot HF uses the same supervision policy for its public and private
feeds. Each retry POSTs a fresh role-specific bullet token under a single-flight
acquisition with a generation fence. Token acquisition and transport opening
have separate ten-second deadlines; only a native welcome after opening marks
readiness. The bullet server's validated heartbeat timings drive the welcome
and mandatory-pong deadlines. Ordinary data and early pongs cannot satisfy
those deadlines. Late retired token responses/failures and socket frames are
inert, and welcome restores current ticker/book/candle or private account topics.

Private GET reads in both markets recover once from the native `400002`
timestamp refusal. They fetch public `/api/v1/timestamp` from their own REST
origin, calibrate the engine's protocol clock at receipt, then sign the exact
same path and query with the original selected identity. Normal startup adds no
clock request. The probe has a twenty-second cap; it and the resend remain under
the original read root and caller deadline. Invalid time, expiry, transport
failure, an HTTP failure on the resend, or a second timestamp refusal ends that
attempt without reopening outer retries. Existing periodic
account reconciliation can still start a new read on its normal schedule.

History and spot lookup continuations retain their original command root across
pages and retries. Background snapshots use a bounded root for each physical
page. Public reads stay unsigned when no identity was selected. Trading jobs
and POST socket-token requests do not enter this recovery path; writes are
never replayed on `400002`.

Ordinary Futures and Spot writes treat dispatched HTTP 408, 429, and 5xx replies,
and native `429000` rate limits, as `Outcome::Unknown`. Futures also recognizes
its [documented business-layer `200002` rate limit](https://www.kucoin.com/docs-new/error-code/futures)
before classification or cancel-family fallback; Spot retains its distinct native
code meanings. The write-only classifier weakens these failures before job
settlement, including after an accepted cancel or placement. User text directs reconciliation through Open Orders; these replies
cannot authorize a resend or a protective put-back. The ordinary Futures `400005`
signature retry excludes these ambiguous write statuses. KuCoin's docs never say
`400005` precedes order acceptance, so when that one resend never leaves (the
signer refuses it, or newer fills void its cancellation proof) the command ends
`Outcome::Unknown`, not NotSent. KuCoin then reports one `order.outcome_unknown`
event naming the released write and its reply status. A native rate limit on
HTTP 404 cannot authorize the ordinary cancel's order-family fallback. Protective
replacement text states uncertainty without claiming the position has no stop.
Managed protective writes retain the engine's unproven-fact boundary. Private
reads and documented definitive refusals on non-ambiguous responses keep their
existing classification.

When a later ordinary cancel leg is unknown, its uncertainty text and diagnostics
replace any earlier refusal in the terminal error. Ordinary Futures and Spot
write warnings use the normalized write error before command completion, so both
warning and terminal text direct ambiguous outcomes to Check Open Orders.

Ordinary Futures cancel-family fallback requires HTTP 404 with explicit native
`404` or `404000` not-found evidence. Native server errors, unlisted codes, and
malformed replies cannot release a second DELETE. Unknown write warnings and
terminals, including native `500000` and transport failures, direct callers to
Check Open Orders while retaining native diagnostics. An exhausted cancellation
confirmation read emits its warning after adding the same uncertainty guidance.

## Unknown outcome telemetry

Classic Futures opts into the engine's sealed-Unknown hook. A legacy job keeps
its first Unknown source, native-decoded or a signer-refused 400005 resend, and
its terminal emits that one event; engine-sealed replies use only the engine
hook. The event does not change dispatch or retry behavior.

`order.outcome_unknown` emits only `command` (`kucoinWrite.<command ID>`), literal
`unknown` outcome, decimal `request`, `placedOrderIds`, `unknownIndices` and an
optional HTTP `status` in 100–599. Both lists stop at 16 entries; order IDs also
stop before the 512-byte log field limit so IDs stay whole. Only decimal native
IDs of 1–32 digits and indices in 0–65535 enter the lists. Payloads, URLs and
native error text never enter these fields. NX FIELD_RULES #9262 must be merged
and shipped before this adoption is published.

## Futures order size

Futures placement follows the legacy `kucoin.exchange.ts:881-925` formatter:
normalize the native contract count and send one payload, including above-max
sizes. The venue enforces the maximum and its refusal reaches the caller.
Minimum-size and positive-quantity checks retain their existing behavior.
Recording tests in `tests/trading/allocation.rs` pin the single payload, its
size and sum, and the surfaced native refusal.

## Orders KuCoin cancels instead of refusing (TEAL-1092, TEAL-1184)

KuCoin accepts a reduce-only market order larger than the open position, then cancels all of it.
Nothing fills and the position stays open. The placement reply is a plain success, and the
`tradeOrders` event says `canceled` with `filledSize` 0 but no reason and no reduce-only flag
(captured live 2026-12-23; it arrived before the HTTP reply). The app sends such an order when its
position is stale or shrank meanwhile.

A reduce-only limit larger than the position and a post-only order that would trade end the same way
(captured live 2026-12-24): `canceled` is their only event, while an accepted order starts with
`open` or `match`.

So the engine remembers the client order ID of each placement until its first event. An unfilled
cancel as that first event is reported once as `ORDER_REJECTED`; any other is the acceptance. So is the
order list showing it open: an order placed before the private stream is subscribed never gets its `open`
event, and a later cancel of it is not a refusal. Later
cancels and orders placed elsewhere stay silent. The size is not trimmed: KuCoin decides against the live
position, which the engine's copy may trail. A cancel missed while the private socket is down is
not reported. A repeated client order ID or a replayed event does not repeat the message. The web
shows it as a yellow warning (`packages/safe-cex/src/health/errorPatterns.ts`).

This relies on one engine both placing the close and receiving KuCoin's order events: the account
worker in LOCAL, the hosted server in COSIGNED and DELEGATED. KuCoin is not in `FRAME_FED_VENUES`, so
the page never places. Adding it there would silence the message; `tests/private.rs` pins this.
The TypeScript reference has no such message.

## Stops and take profits for the whole position (TEAL-1543)

KuCoin also cancels a fired stop or take profit that is larger than what is left of the position. Nothing fills, the
position stays open and the stop is gone. An order sent with `closeOrder: true` and no `size` has no size to be wrong:
it closes what is open when it fires. Measured live 2027-01-01, in one-way and in hedge mode:

| Order, when it fires                      | Result                          |
| ----------------------------------------- | ------------------------------- |
| `closeOrder`, after a partial close       | closes the rest                 |
| `closeOrder`, after the position grew     | closes all of it                |
| `closeOrder`, the position closed by hand | KuCoin cancels the order itself |
| Sized, larger than the position           | cancelled whole, position stays |

A `closeOrder` stop that fires while its position is gone never opens anything. In hedge mode and on a flat coin KuCoin
cancels it. In one-way mode it closes an opposite position if one is open.

KuCoin accepts a `closeOrder` stop while no position is open yet. When one of two fires, it cancels the other.

- A reduce-only stop or take profit at least as large as the position is sent as `closeOrder`. The rule is shared with
  Hyperliquid (`engine/src/whole_stop.rs`): market orders of the same command count as filled, a stop with
  `attachedStopScope: "order"` keeps its size, and so does a smaller one.
- A size edit decides again; one of a whole-position stop with its own limit price is refused. A price edit keeps what
  the stop was, and so does putting the old stop back.
- An edit of a stop or take profit that can only close places the new one first and then cancels the old one by its ID,
  so the position is never without one. If KuCoin refuses the new one, the old one stays. If the new one is not
  confirmed, the old one is kept and nothing is cancelled. If the cancel is not confirmed, or could not be sent, the
  error names the new order and says that the old one may still be open; two sized ones can then close up to the sum of
  their sizes. If the old one fired before its cancel, the edit fails with a message that names the new one, which still
  rests.
- Two edits of one stop at the same moment, from two pages or a page and a server, both place a new one. The edit whose
  cancel KuCoin refuses because the old one is already cancelled reads the open stops (at least four looks, 100 ms
  apart). If another stop of the same side and kind was placed less than 10 s before its own and covers the whole
  position, it cancels its own new one by ID and says that the stop was changed elsewhere. The first of several never
  goes, so they cannot all be taken back. Beside a whole-position stop only another whole-position one covers
  everything, because a stop with a size does not grow with the position. If the other one came later, may not cover
  everything, or the list or the positions cannot be read, both stay and the trader is told after eleven looks. An older
  stop plays no part.
- Measured 2027-01-02, two reduce-only stops with a size on one position, in both modes: when the first closes the
  position, KuCoin cancels the second and nothing opens. Two that each cover only a part both fill when both are
  reached, so they close the sum of their sizes; if the second is larger than the rest, it is cancelled whole.
- Right after a cancel KuCoin may answer `orderNotExist` for the cancelled order, seen for up to about 0.9 s. That
  answer is read again like an order that still rests (30 reads, 100 ms apart); only other failed reads give up after
  three. If KuCoin accepted the cancel by naming the old order and then denies it on every read, a place-first edit has
  worked.
- Two `closeOrder` stops, two sized ones, and one of each were measured to rest beside each other. A leg of an entry, one
  of a pair, and an edit whose new order would not be reduce-only (also a whole-position stop given a size) are still
  cancelled before they are replaced.
- A stop placed while the position list is marked outdated keeps its size (`mark_whole`). One sent with size 0 has no
  size to keep and still goes out as `closeOrder`: refusing it could leave an open position without a stop.
- KuCoin cancels a resting `closeOrder` stop when its position closes or turns around, but not one that arrives after
  that. In one-way mode `src/trading/side_stop.rs` therefore cancels such a stop when a complete list, asked at least 2 s
  after the stop was first listed or last had its position, shows that position gone. It reports `STOP_WITHOUT_POSITION`.
  A cancel KuCoin does not confirm is told once and sent again by a later such list, after 2 s at first and then twice
  as long each time, up to 64 s: it names one order ID, so it can be repeated. Only stops this engine sent are cancelled: one from KuCoin's site, or from before a reload, stays. So does
  one placed before any position, until a position was seen. An account with a position on an unlisted market has no
  complete list, so nothing is cancelled. Until the cancel, a stop left resting can still fire against a position opened
  the other way.
- Measured in one-way mode: a `closeOrder` sell stop placed with no position stays when a long or a short is opened, and
  KuCoin cancels it within 0.2 s of that position being closed, for the short too.
- `GET /api/v1/stopOrders` lists a resting `closeOrder` stop with `status: "done"` and size 0. Only `cancelExist` and
  `stopTriggered` say it has ended.
- KuCoin reports the cancel of a fired stop as `triggered` on `advancedOrders`, then `canceled` with `filledSize` 0 on
  `tradeOrders`, without a reason. While the position is shown open that is reported as `STOP_CANCELLED_ON_FIRING`,
  with the size still open when the list is complete and up to date. A stop cancelled before it fires is called
  `cancel`, on `advancedOrders`, and stays silent.
- The stops KuCoin makes for an entry sent through `st-orders` carry the entry's size. One larger than what is left is
  cancelled the same way; the message covers it. One smaller than a position that has grown closes only its own size,
  and KuCoin cancels its sibling; `src/trading/entry_stops.rs` then reports `ENTRY_STOP` if no stop is left.

## Stops and take profits of a market entry (TEAL-1543)

A market entry that opens a position does not use `st-orders` (`src/trading/entry_stops.rs`). Its stop and take profit
are `closeOrder` orders of their own, so they close whatever is open when they fire.

- With no position open, both go out before the entry; KuCoin lets them rest without a position. If one is refused or not
  confirmed, the entry is not sent. If the entry is refused, or cancelled without a fill, the two just placed are
  cancelled by ID. When no failed command says so, a notice does, once KuCoin has answered both cancels: it names only
  what was cancelled. If the entry is not confirmed, they stay at first.
- The stream can miss how an entry ended. When a list asked for at least 3 s after the entry shows nothing open on its
  side, the entry is read by its order ID, or by `GET /api/v1/orders/byClientOid?clientOid=…` when KuCoin never
  answered (8 s, since KuCoin refuses a request signed more than 5 s ago). One that ended unfilled, or that KuCoin does
  not know, takes exactly its two legs along, if a current list still shows the side flat. One that filled keeps them,
  since KuCoin removes them with the position; any other answer is asked for again after a later list. In hedge mode
  only the entry's own side counts. Measured: both reads answer `100001 error.getOrder.orderNotExist` for an unknown
  order, and the one by client order ID also finds a filled order and one that was cancelled unfilled.
- A leg whose placement or cancel was not confirmed is cancelled by ID once a list shows it with its side flat. With a
  position open on that side it stays.
- A trigger the price has already passed would be accepted and then cancelled without a position, so it is refused
  against a price at most 5 s old before anything is sent.
- In one-way mode, an entry that turns the position around gets them right after it has filled, because KuCoin cancels
  a `closeOrder` stop on the old side at the turn. A notice says so first, and a stop that could not be placed fails the
  command with "went through, but its stop loss was not placed".
- The entry keeps `st-orders` when it adds to a position, when it rests (limit), when it asks for a stop of its own size
  (`attachedStopScope: 'order'`), when it is one of several orders for the coin, and when the mode, the position list or
  the price is not known or not current. A stop for everything would loosen or double what a position already has.
- KuCoin shows neither leg of a resting `st-orders` entry; it only marks the entry with a `stopPriceType` and no `stop`
  (TEAL-1560). An edit replaces the order, so an entry this engine did not place itself is refused `NotSent` when it
  carries the mark. One it placed is replaced together with its legs.

## Stops that became larger than the position (TEAL-1543)

A stop for part of the position, and the stop KuCoin makes for an entry sent through `st-orders`, keep their own size.
When the position shrinks below that size, KuCoin would cancel the stop whole as it fires. `src/trading/fit_stops.rs`
therefore makes it smaller. Measured with real orders, 2027-01-01:

| What was done                                                  | Result                                         |
| -------------------------------------------------------------- | ---------------------------------------------- |
| Attached stop of 2 lots fires with 1 lot open                  | cancelled whole, position stays                |
| Attached stop of 1 lot fires with 2 lots open                  | closes 1, its take profit is cancelled, 1 left |
| Attached stop cancelled by its ID                              | its take profit stays, and the other way round |
| New sized stop placed, then the attached one cancelled by ID   | the new stop and the take profit both stay     |
| Attached stop made smaller by this SDK, then fires             | closes the position, its take profit ends too  |
| A filled limit entry's attached legs in the list               | 30 to 40 ms later, own IDs, no `clientOid`     |

- The capability `resizesOversizedStops` says so. `filledPartsDue` names the stops that are due, and the host sends
  `coverFilledPart` for each, one at a time. Two devices may do so for the same stop.
- Right before the smaller stop goes out, KuCoin's open stops for the coin are read. Nothing is placed if the old stop is
  no longer listed, if a stop is listed that our own list does not have yet, or if the list cannot be read whole. In the
  last case the trader gets an `ENTRY_STOP` notice, and no second one until a list could be read again. Two devices
  within about 0.1 s of each other can still both place one. The one that came second then takes its stop back if its
  cancel of the old one was refused, as with two edits at the same moment. If the first one's cancel was refused, both
  stay and the trader is told. Each has the position's size, so the first to fire ends the other.
- A stop is due once the position has not changed for 3 s, or 30 s after the stop became too large if it keeps changing.
  The position list must be current and asked at least 3 s after the last fill, however long that takes: on an older
  one the old stop is never cancelled. A stop first seen or edited in the last 10 s is left alone.
- The new stop has the position's size and the old one's trigger and price. It goes out first; the old one is cancelled
  by its ID once the new one is accepted. The trader gets one `ENTRY_STOP` notice with both sizes.
  Because the trigger stays and the new stop goes first, a missing or old price does not hold it up, as it does an edit
  by the trader: KuCoin can send none for a quiet coin for more than 5 s. A current price past the trigger does.
- Right before that cancel the position is checked again. If it grew, or an order was filled in the last 3 s, the old
  stop stays and the new one is cancelled instead: KuCoin could cancel either of the two as larger than what the other
  left. The old one is due again once things are quiet, if it is still too large.
- If KuCoin refuses the new stop, the old one stays, the trader is told, and the next try is 5 s later, then doubling.
  If the new one is not confirmed, the old one stays. A complete list of stops asked for 10 s later shows whether the
  new one arrived: KuCoin takes no request signed more than 5 s ago. If it rests, it covers the position and nothing
  more is sent. Only if it does not, another one is.
- Only stops this SDK sent are changed. Their generated client IDs start with `ts-`, and with `ts-fit-` once made
  smaller; a caller's own `clientOrderId` may not start with `ts-`. A stop from KuCoin's site, a `closeOrder` stop, a take profit, and a stop beside another one that closes the
  whole position first are left alone.
- KuCoin gives an attached stop no client ID. It counts as ours when it has the side and size of an entry of ours whose
  fill was just seen, at about the same KuCoin time. After a reload that is no longer known, nor is a fill that came while
  the account's stream was down, so such an attached stop keeps its size. So does one whose entry still rests with a part unfilled.
- A stop is never made larger again. If the position grows and the smaller stop then fires, the part left open is
  reported like that of an attached stop.

## Futures account reads refusing the key

A private account read KuCoin refuses for the key itself is the account's auth failure, reported
as `auth.rejected` with its kind, not as a failed read: 400003 (no such key) and 400004 (wrong
passphrase) are `authInvalid`, 400007 `authPermission`, and 400006 keeps its IP-whitelist path.
Before this, a wrong passphrase at account add also surfaced as an unclassified `request.failed`
error (TEALSTREET-NEXT-EVW). 400001 and 400005 can be our own request and stay failed reads;
400002 resyncs the clock and replays first (`clock.rs`). Spot's failed reads carry no venue code
and are not covered.

## Futures limit amends (TEAL-242)

KuCoin Classic Futures has no order modify (the UTA amend needs a Unified account), so a limit
amend cancels the order and then places a replacement. That holds for plain limits, resizes, and
bracketed limits, whose amend and leg edits re-place the entry. Stops and take-profits read no band.

**Just before the cancel, the amend reads the live band** from public
`GET /api/v1/contracts/{symbol}`: `buyLimit` for a buy, `sellLimit` for a sell. The band is
one-sided: a buy is capped above and a sell is floored below. A tick-rounded replacement price past
the edge is refused `NotSent` and the order stays untouched. A band that can't be read is also
refused `NotSent`, with "Try again". That covers a failed request, a non-`200000` code, a missing or
zero edge, or another contract's row. The price is compared to the edge within half a tick. A plain
limit reads the band as a trading step. A bracketed limit reads it as a public preflight read, then
validates again and admits its plan.

Why the published row: on 2026-12-03 (team row 78, NEARUSDTM), a buy at 3.61 drew `300011
"Order price cannot be higher than 3.6."` with `buyLimit` 3.6. A sell at 2.936 drew `300012 "...
lower than 2.946."` with `sellLimit` 2.946. Both are captured in `tests/fixtures/price-band.json`.
The edge tracks mark × (1 ± `orderPriceRange`) and moves with it. In the same capture, `buyLimit`
read 3.611 and a buy at 3.612 was refused at 3.61 about 150 ms later. So a replacement within a tick
or two of the edge can still be refused after the cancel. That refusal still reads "was cancelled
and its replacement was declined", never Unknown, and nothing is resent.

## Hosted signing for Spot

KuCoin Spot shares Futures' dispatch-time HMAC-SHA256 recipe: timestamp, method,
path/query and exact body bytes, plus a separate passphrase MAC and optional
broker MAC. RemoteSigner resolves the whole `kucoin-batch` atomically on the
device, using the selected primary or secondary API-key slot. The origin keeps
only public identity and opaque refs. Private WebSocket authentication uses the
signed `POST /api/v1/bullet-private` request and the returned socket token.

Private `PayloadSigner` is unsupported (`unsupported` / `notSent`): signing one request
payload cannot produce the separate device-owned passphrase and broker MACs.
There is no agent/API-wallet signing mode in this integration. See
[`kucoinspot-hosted-signing.md`](../../../docs/plans/callers/kucoinspot-hosted-signing.md)
for caller impact and deterministic parity coverage. Explicit public-only accounts
ignore unused signing configuration and install no signing authority.
