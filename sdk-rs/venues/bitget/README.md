# Bitget futures engine

Sans-I/O Classic v2 public data for USDT-M and USDC-M perpetuals, with native
wire records, streamed REST lists, and frame output through `safe-cex-engine`.

Books require a snapshot before updates. Modern `seq`/`pseq` are parsed as exact
integers whether JSON numbers or decimal strings. The first delta may overlap
the snapshot sequence; later deltas must name the previous sequence. Gaps,
malformed payloads and legacy checksum failures discard synchronization and
resubscribe. A reconnect drops book state and restores active subscriptions.
Each socket sends literal `ping` every five seconds and expires after twenty
seconds without traffic. Private sockets use `engine::socket::Supervisor`: ten
seconds to connect, ten seconds to authenticate independently of heartbeat
traffic, and capped exponential retry with jitter. Rejected login closes and
retires the socket immediately. Repeated login failures retain their backoff;
only stable authenticated traffic resets it. A delayed post-write recovery
retains its recovery hint and waits for any pending authentication retry.

An exact pre-login `30014` samples the unsigned `/api/v2/public/time` clock once
per in-flight recovery. A reconnect waits at most five seconds for that sample;
only a live successful reply with a valid integer timestamp calibrates protocol
time. Failed or invalid samples retain the previous clock and existing backoff.
A REST `40008` ("Request timestamp expired") on any reply starts the same
sample when none is in flight, so a drifted clock is corrected before the next
login rather than failing every signed read until the socket drops
(TEALSTREET-NEXT-F6P). The refused request itself is not resent here; its
caller's existing retry or poll signs again on the corrected clock.
Login is signed at dispatch, including after delayed reconnects; retired sockets
receive no deferred login. Account refreshes, scheduling time and write retries
are unchanged.

A `30014` is `stream.unavailable` at warn while that sample and the reconnect
re-sign the login: one signed before a sleep or a frozen page lapses, and is
no evidence against the key (TEALSTREET-NEXT-ES0). It becomes `auth.rejected`
when that login was sent after a sample answered with Bitget's time (a sample a
REST `40008` started while the login was in flight does not count), or on the
third in a row whatever the samples did, so a private stream never goes
silent; an accepted login resets both. Every other login refusal is
`auth.rejected` at once and carries its `venueCode`.

Public subscribe and unsubscribe envelopes are packed by their actual serialized
UTF-8 size, including JSON escaping and envelope overhead, within Classic V2's
4096-byte limit. Catalogue order and the legacy three-socket ticker partition
remain unchanged; stock-style instrument names are not excluded by spelling.
A single topic that cannot fit both subscription and later unsubscription is
refused locally with a bounded `subscription.rejected` event, while other topics
continue. Reconnects and book/candle repair use the same bounded formatter.

A native `30001` ticker refusal naming the exact known REST market and product
as nonexistent retires only that ticker topic for the engine lifetime, including
the venue's `,precision:null` spelling. It cancels an existing topic retry and
skips future retry/reconnect subscription sends, with one fixed-title Warn.
A fresh engine starts from its own catalogue again. REST rows and book/candle
subscriptions remain available; unrelated refusals retain Errors and the existing
1/2/4-second retries. Initial catalogue selection retains the legacy partition
without inferring WS availability from a symbol's spelling or trading status.

Protocol sources for the scripted tests:

- [Classic changelog: sequence metadata replaces checksums](https://www.bitget.com/zh-CN/legacy-docs/classic/changelog)
- [Classic futures market API](https://www.bitget.com/docs/catalog/classic-contract-market/classic-contract-market)
- [Classic websocket introduction](https://www.bitget.com/docs/classic/websocket/intro)
- The checked-in Bitget `CLAUDE.md` documents SDK mapping, candle quote volume,
  product variants, and client-order-ID contracts.

Private data supports Classic v2 and livenet linear UTA v3. Startup probes
account settings; a later Classic `40085` response promotes the account, closes
the old socket and invalidates older HTTP generations. REST snapshots preserve
newer WebSocket state, terminal orders and recently opened orders. Failed reads
never commit empty account state.

A leverage read for a fresh, flat UTA symbol may return JSON `null` when a valid
settings response omits its product/symbol and neither a prior numeric setting
nor an open position exists. This means unavailable leverage, never a default.
Known-setting omissions, malformed settings and venue/HTTP failures still refuse;
metadata reads never set leverage to discover it.

Classic and UTA normal orders use the legacy TS allocation: round the requested amount,
repeat the rounded equal lot `ceil(amount / max)` times, then append the rounded
remainder. Per-lot rounding can change the submitted total. Batch chunks retain
their 50-row limit and the existing partial-failure reporting.

DELEGATED intent UUIDs use the server's lossless 32-character hexadecimal
`clientOid` encoding (85b32c27469), while the router retains the original intent
UUID. This fits the [UTA REST client-ID contract](https://www.bitget.com/docs/catalog/trading/order-management)
and the shared native adapter's 32-character limit. A raw UUID has 36 characters
and is refused before a write. Caller IDs also require one physical order: split
amounts, brackets and algorithmic orders retain their existing refusal.
`tests/trading.rs::delegated_uuid_encoding_preserves_one_plain_limit_order`
pins the 0.001 BTCUSDT at 55000 case on Classic and UTA without venue I/O.

UTA fills use the dedicated execution channel. UTA account topics cover multiple
products, so orders are filtered by category and positions by margin coin and
known market. Combined standalone TP/SL strategies use separate leg identities
which resolve to their shared native strategy ID.

UTA order WebSocket pushes spell preset prices `takeprofit` / `stoploss`, while
REST uses `takeProfit` / `stopLoss`. Both spellings build the same preset tree,
so an entry amend preserves its TP/SL before the next REST refresh.

- [UTA fill channel](https://www.bitget.com/legacy-docs/uta/websocket/private/Fill-Channel)
- [UTA order channel](https://www.bitget.com/legacy-docs/uta/websocket/private/Order-Channel)
- [UTA strategy orders](https://www.bitget.com/legacy-docs/uta/websocket/private/Strategy-Order-Channel)

Trading uses sequenced jobs for orders, brackets, conditional stops and account
settings. Native amendments send a fresh `newClientOid`; cancellation retains
the original native `loss_plan` or `pos_loss` identity. Ambiguous writes are never retried and halt the
remaining writes of that action, except the legs behind a placed stop (TEAL-1297). This is the recorded stop-after-UNKNOWN parity exception
(Sean/daxx, 2026-11-08): legacy TS can continue after an unproven acknowledgement.
Venue-authored terminal write failures retain acknowledged IDs and say
`We couldn’t confirm this change. Check your open orders before trying again.`.
The request itself stays out of that text (TEAL-481); the Requests Log records it. The companion
`order.outcome_unknown` event emits once for native uncertainty or an engine-sealed
Unknown, including frame-fed HTTP and transport failures. Its fields match NX
#9262: `command` is `command-<ID>`, `outcome` is `unknown`, `request` is the opaque
decimal request ID, and optional numeric `status` is limited to 100–599.
`placedOrderIds` admits 1–32 decimal digits per ID; `unknownIndices` admits
indices 0–65535. Both comma-separated lists retain at most 16 entries, with
placed IDs also stopping at the engine's 512-byte field limit without splitting
an ID. A plan cancel whose confirming read cannot prove the plan gone reports the
answered cancel's request and status. No URL, query, body or signed payload enters
these fields. Engine-sealed
failures retain the engine's canonical text. History reads page executions, orders, income and public trades
into the engine query shapes and reject incomplete financial results.

After a placement refusal, dispatch follows the legacy TS path: Classic
`failureList` rows and HTTP failures stop later batches and standalone TP/SL;
UTA normal and strategy refusals stop subsequent writes. Classic batch HTTP-200
business refusals without a `failureList` continue to later batches and TP/SL,
while Rust retains the refusal and acknowledged partial identities in its terminal
error (`kind=rejected`, with no outcome after partial success). Legacy TS resolves
with the collected IDs instead. This terminal-classification parity exception is
pending Sam's decision; the current pins deliberately retain the Rust result.
A native amend refusal releases its cancel/replace fallback only for 40922 (see
[Refused native modifies](#refused-native-modifies-teal-31)). A rejected
UTA protective replacement still attempts the original stop once; a refused
restore ends the sequence. A row that rounds below one lot refuses its
whole batch unsent (TEAL-1400). PARITY-EXCEPTION: legacy TS (`bitget.exchange.ts:1997,2003`)
silently omitted that row and resolved with the other IDs. The engine refuses it, and a command
whose every row is below its minimum, before it reaches Bitget (`engine/src/order_minimum.rs`).
These rules add no whole-plan sizing gate or tail rebalancing.

`CancelOrdersWithSymbols` cancels an id the store holds no row for only when the
command carries `own_orders`: the chaser or a TWAP naming an order it placed, so
the symbol is proven. Any other caller's rowless id is refused NotSent before
sending (TEAL-25): a Classic batch cancel answering 24056 (not existed) on a wrong
symbol would count as done while the order rests on its real one. A listed row's
own symbol routes its cancel.

A row a snapshot dropped while it was open (`Store::lost_order`: a reconnect, or a
page engine's later source snapshot) is cancelled from that kept copy, by its own
symbol and plan type, in `CancelOrders`, `CancelOrdersWithSymbols` and symbol-wide
`CancelSymbolOrders` alike
(AGT-394; Sentry TEALSTREET-NEXT-DZG, where Bitget LOCAL users could not cancel
orders their Open Orders still showed). A trigger order's copy is used only while
its plan entry still names its route; a later source frame without it leaves the
copy unsent rather than guessing a plan type or endpoint. A UTA entry preset can
also prove its regular cancel route from its listed or kept limit parent on the
same symbol, when neither has strategy metadata. Naming the entry with its
dropped presets then sends one regular cancel for their shared native identity;
a preset named alone still refuses rather than cancelling its entry. In a cancel of several
orders, a preset that cannot go alone stays and the rest are cancelled; an order Bitget refuses
does not stop the ones after it, and the command fails naming each that stayed (TEAL-1169).
An unclear answer still stops the rest. 25204 ends it as done,
like a listed row; an Unknown or refused answer keeps the copy and is never
resent. An entry's presets share its native id, so its accepted or 25204 cancel
also ends the kept copies of `<id>__stop_loss` / `<id>__take_profit` that name
it as parent, with no second cancel; a stream frame ending the entry does too.
A kept copy is not proof the order is open: one a `CancelSymbolOrders` sweeps in
unnamed ends as done on a per-order or top-level "does not exist" (24056, 25204,
40768, `notExistend`), without failing the command (TEAL-292). A named copy's answer
reads as a listed row's. That answer counts only from the endpoint that holds the
order, so a kept TP/SL leg of a trigger is swept only on its proven strategy route
(UTA `uta_tpsl`). A Classic `normal_plan` trigger's legs name no cancel-plan type
and would reach the regular batch, so they stay unsent and kept, named or swept. The sweep sends one cancel per order: an acknowledged
placement already reached by a listed or kept row under its native, parent or
client id is not sent again, and a "does not exist" for an order the same command
already confirmed cancelled is done.

**Already gone.** Wherever "does not exist" ends an order above, a plain cancel succeeds only once the
order's own row says cancelled (TEAL-1262, `src/gone_order.rs`): `order/detail` or UTA `order-info` for a
regular order, `orders-plan-history` for a Classic plan, `history-strategy-orders` (its newest 100) for a
UTA strategy. A preset leg its caller named counts as cancelled only when the entry's row says cancelled with a
zero fill. A plan that left the pending list after an empty cancel answer is read the same way: it may
have fired. Bitget's per-order "does not exist" for a listed row stays a refusal. See "A cancel that finds its order already gone" in `sdk-rs/README.md`.
An id with no row, acknowledgement or kept copy is still refused NotSent and
never guessed onto a symbol: "Open orders are still loading" while the store's
orders are unloaded, otherwise "isn’t among your open orders".

An entry's preset TP/SL shares the entry's native id, so cancelling only the leg
never sends that id to a cancel endpoint, which would end the entry. A Classic leg
on a listed, open, unfilled limit entry is removed by `modify-order` with that
preset at `"0"` and the sibling restated, since Classic drops an omitted preset
([Classic modify-order](https://www.bitget.com/api-doc/contract/trade/Modify-Order):
"If there was a SL value and a 0 is filled in…, the existing SL will be deleted";
"modify the preset TPSL will not cancel the old order"). The entry and sibling stay.
A sibling, here and in a preset leg edit, is restated only while the entry's latest
state carries it and a live child agrees on its price; a cleared or venue-removed
leg is never restated, and any disagreement refuses NotSent.
The reply must echo the entry's id: an Unknown answer keeps every row and is never
resent, and a refusal changes nothing. A dropped leg's kept copy, an unlisted, partly
filled or non-limit entry, and any UTA entry leg (v3 `modify-order` needs a qty or
price beside the preset) are refused NotSent. A leg named with its entry still rides
the entry's single cancel.

Classic entry presets expose no documented trigger selector; their default is
UNPROVEN without a DEMO capture. Explicit selections refuse before send, and
preset children retain only their returned `fill_price` / `mark_price` reference.
UTA entries and Classic/UTA position TP/SL honor Last and Mark; Index refuses.
See [trigger choices and UI integration](../../../../docs/plans/callers/bitget-tpsl-trigger-types.md).

Classic entry price/size edits retain attached presets through native `modify-order`
(TEALSTREET-NEXT-EWR). They omit preset prices and trigger selectors: observed
Last/Mark references are read state, not a new explicit selection. Bitget documents
that an empty field keeps its preset, and that TPSL changes sent with both price and
size are ignored. That it keeps them is documented, not proven, so it is checked after
every such edit (next paragraph). The source tree must still agree at dispatch; a refusal
or Unknown never cancels it as a fallback. A confirmed replacement ID carries the
preset children and their observed references to the new entry. An early replacement
push's children are reconciled with eligible detail fills;
later stream quantities and explicit selectors win, while omitted selectors retain
the original preset's observed reference. Edits submitted
before account detection wait for the detected route. Explicit unsupported
placement selections remain `invalidInput` / `notSent` (the caller's order-rejected
warning category) with a short action rather than internal account-mode wording.
See [Classic modify contract](https://www.bitget.com/docs/catalog/classic-contract-trade/classic-contract-trade#modify-order).

After an accepted price or size edit of an entry with a stop loss or take profit, the new order is read
once from the open-orders list, 2 s at most (`src/trading/edit_check.rs`). One that is gone is
set again with a stops-only `modify-order`, which names both because Bitget cancels the one left out, and
the list is read once more. What has filled gets its stop on the position, but only when Bitget showed
that it was dropped, and only for the size that has none yet: the stops already there at its price and
kind are added up, as each part that fills can have one of its own. Only those Bitget created after it took
the edit count: an earlier one, or another entry's, covers other fills. If the order had filled before the
edit and its new fills can't be told apart from those, or more keeps filling while this is read, nothing is
placed and the trader is told to check. One that the new order showed first
and then lost stays away, as the trader may have removed it, and the trader is told. A row that does not
name the two fields says nothing, so nothing is set for it. The trader is told whenever one was dropped
or could not be confirmed. Each drop counts once as `bitget.edit.stop_dropped`, with only
`result`: `present` when it is back, `absent` when not. How Bitget answers in each case needs a live look
on a classic account.

A whole-position TP/SL (`pos_loss`/`pos_profit`, or a row marked `tpslMode: full`) is
stored with amount 0 even when its row reports the current position size: it
closes whatever is open when it triggers and holds no size. The close
reservation (`reduceOrdersLockPositionSize`) therefore never counts it against a
manual partial close (AGT-70); sized `loss_plan`/`profit_plan` rows keep their size.

A unified account never says which kind a resting TP/SL is. Checked live 2026-12-24 in hedge
mode: `unfilled-strategy-orders` and the `strategy-order` topic both leave `tpslMode` out, and a
whole-position row carries the position's current size, updated as the position changes. Only
`history-strategy-orders` names the mode, once the order has ended. So on UTA such a stop is
stored with a size, unless its `clientOid` carries our mark (below). What follows, all checked live:

- A price move is safe. `modify-strategy-order` keeps a whole-position stop whole, whatever `qty` is sent.
- A size cannot be set on it. With a new price Bitget answers success and keeps its own size, so an
  edit of both re-reads the row before it reports success. Only a row at the new price with the
  requested size confirms it; the new price with another size reports the kept size. Every other
  answer ends Unknown, sends nothing again and never stores the requested size. A size alone answers `25600`.
- TP/SL orders of either kind hold no position size on UTA (`available` stays full and a partial
  close is accepted). `reduceOrdersLockPositionSize` was established on Classic; hosts that apply it to a
  UTA account refuse closes Bitget would accept.

Not checked: whether Bitget ever lists a fixed-size stop with a `qty` other than its own, for
example capped to a smaller position. Such an edit would be reported as a kept size.

### Full stops on unified accounts (TEAL-1189)

A stop or take profit with amount 0 whose caller ID starts `tsfullpos` is sent as `tpslMode: full` with no
`qty`. Checked live 2026-12-24
on XRPUSDT in hedge mode, long and short: it follows the position both ways, closes go through while it
rests, and it ends with the position. In one-way mode a long's stop was placed, moved and ended with
its position; following a size change was not checked there. A one-way row for a long reads
`posSide: short`, `side: sell`, so one-way goes by `side`.

- **Telling it apart.** Bitget's REST and stream rows leave `tpslMode` out and show the position's
  current size. So its `clientOid` starts `tsfullpos`, minted by `mintClientOrderId`, and a row with that
  prefix is stored with amount 0. The engine never adds the mark, except to put back an order that had it,
  and never sends it on a stop with a size. Any other row keeps the size Bitget shows, including a
  whole-position stop placed in Bitget's own app, and a full stop that joined one (Bitget keeps its ID).
- **One per side.** Bitget keeps a single whole-position order per side for both legs. Placing another
  answers success with the first one's `orderId` and `clientOid`, and removes any leg it leaves out. So
  the other leg is always sent again: one accepted in the last 10 s, or its row, read when the order is sent.
  If it changes before the request leaves, the order is refused `NotSent`.
  The accepted one is a stand-in until its own row streams, or one whose `updatedTime` is after the
  answer's `requestTime`; after that, newer rows replace it.
- **A leg that may be whole-position.** A row Bitget named itself (`clientOid` equal to `orderId`) at the
  position's size could be either kind. Its price goes along; if the answer names another order, one edit
  takes the copy off again. With two or more such rows the stop is sent with the size held now, under an
  unmarked ID. Limit: only a size exactly equal to the position's counts, so if the position changes
  before the row does, a whole-position leg is missed and Bitget drops it.
- **Cancelling one leg** edits it to `"0"` and resends the other; an empty value is ignored. That holds for a
  pair with a fixed size too, as one entry brings (TEAL-1540): `cancel-strategy-order` would end both legs.
  Live 2027-01-01, hedge mode: the other leg keeps its order id, size and trigger source, and a
  whole-position one still follows the position. No size is sent. Where the pair is larger than
  the position, Bitget refuses any edit with `25157` and takes the position's size in the same one: only then
  is the position read from Bitget and the edit sent once more with that size. A
  refused or unanswered edit is reported and never followed by a cancel of the whole order.
  Then the other leg is listed under the order's own id, without `__stop_loss` or `__take_profit`; a cancel or
  edit that still names the old id reaches that row. Cancelling it within 10 s of an unanswered edit ends the whole order,
  since resending the first leg could put it back.
- **Sizing one leg** takes it off the same way and places it as a sized stop; the other stays whole. If
  Bitget refuses the size, the leg goes back as whole-position beside the other one as it is by then.
  When two unmarked orders make that unsafe, it goes back sized and the message says so.
  Not yet run live.
- **Without the mark it is sized.** Amount 0 with any other caller ID, or none, keeps the size held now
  (`partial`), as before. Auto SL's tag overwrites the mark, and a caller that sends no ID cannot say
  whose stop it is, so neither ever shares the slot. An edit to amount 0 is sized too.

TP/SL attached to an entry are separate orders with the entry's size, and a full stop leaves them alone.

Inverse sizing and UTA bills/trailing remain outside the verified scope.
Phase verification and review results live in `docs/plans/RUST_BITGET.md`.

Classic TPSL rows explicitly marked `orderType=market` with an absent or blank
`executePrice` retain market execution in REST, WebSocket and version-2 source
frames. This includes the documented `psl`, `ptp`, `sl` and `tp`
[WebSocket plan aliases](https://bitgetlimited.github.io/apidoc/en/mix/#websocket-plantype),
normalized to their position-level or sized TPSL kind. Native TPSL amendments
send `executePrice="0"`, the documented market
form, while preserving the order identity, quantity and trigger reference.
A Classic TP/SL amend with no recorded execution price first reads that stop's
own `profit_loss` plan row by `orderId` and records its evidence. Classic's
steady poll reads only normal orders, so a stream update that superseded the
census's evidence (TEALSTREET-NEXT-F6M) or a version-1 frame would otherwise
leave the stop unmovable. If the row is unlisted, ambiguous or malformed, the
amend is refused `notSent` with `PROTECTIVE_AMEND_REFUSED`; it never borrows a
live price or guesses market execution.
See [Classic modify TPSL](https://www.bitget.com/docs/catalog/classic-contract-plan/classic-contract-plan).

### Stops sent together with other orders (TEAL-1297)

A batch goes out in three steps (`place_calls`): the orders that fill at once and the entries, then the
stops and take profits, then the closing orders that rest. A sized stop is capped at the position plus
the batch's entries on that side, less the closing orders of the first step (`plan_size`). It never goes
above that sum, and a stop sent on its own keeps the position as its cap.

Measured on a unified account in hedge mode, 2026-12-27:

- A stop above the open size is refused whole, `25225`, while its entry still rests. Once the entry has
  filled, a stop for the sum is accepted right after it.
- A resting reduce-only limit counts against the size of a stop sent after it. A stop sent first keeps
  its full size and the limits still rest, also when they add up to the whole position.
- With no position, both a sized and a whole-position stop are refused, `31008`.

A stop raised for an entry is sent once more at the position's own size after any definite refusal,
as a new order with its own `clientOid`. An unknown answer is never followed by a second stop. An
entry in a refused Classic batch is taken out of the stop's size.

So an entry that fills at once is covered. An entry that rests is only reported: the user is told how
much has no stop, or that none was placed when the second send does not land either. Those notices use
`order.partially_filled`, the warning code that both page and hosted accounts show. Classic uses the
same rules; its refusal of a too-large stop has not been measured.

From the first stop on, every leg stands alone. A stop, take profit or resting close that is refused or
gets no clear answer holds back nothing behind it, and is itself never sent again. The result reports
each failure in the order it was sent, as "not placed" or "sent but not confirmed", and names any leg
that was not sent. Going on after an unknown answer uses the engine's bounded lease
(`plan_independent_placements`), taken before the stop goes out, for up to 39 legs behind it. Entries
still stop at an unknown answer.

## Planned maintenance reconnect

Bitget announces deployments on a live socket with "Service upgrade in progress.
Connection reset imminent. Please reconnect." (no documented code). Either socket
treats it as a planned reconnect: an Info `ws.disconnected` notice, then the socket
is retired and redialled under the supervisor's backoff. It is never a
subscription or login rejection; only a reconnect that then fails reports an error
(`ws.public_unavailable` or the private stream's own failures).

## Account and close diagnostics

`bitget.account.mode` is an Info engine event emitted once after the first loaded
private account snapshot, including frame-fed startup. It reports `accountMode`
(`classic`/`uta`), `posMode` (`one_way`/`hedge`, or `unknown` without evidence),
and the known `marginMode` (`crossed`, `isolated`, `mixed`, or `unknown`). Public-only
engines do not emit it.

`bitget.close.diagnostic` is a Warn engine event for a closing request's native
failure or a different first native booking size. It carries symbol/position
side, native-lot-formatted `requestedSize`/`submittedSize`, the store's
`positionTotal`, and counts/sums of remaining open regular reduce-only orders
and plan orders for that symbol/side. The counts exclude terminal and opposite
side rows; shared plan identities count once. Inverse order/request quantities
are native contract units; `positionTotal` remains the store's base quantity.
Size fields are decimal strings normalized to native lot precision; counts stay
numeric. Booking comparisons use the same normalization, so binary floating-point
round-trip noise does not report a mismatch; a one-lot difference does. Inverse
base `positionTotal` is formatted without applying the native-contract lot.
The event never rewrites an order, classifies a command, or authorizes a retry.

`nativeCode` and `nativeMsg` come from the original top-level response or each
`failureList` row, independently of classification and user-facing text. Numeric
code spelling and string leading zeros are retained; missing values are empty
strings with their `nativeCodePresent`/`nativeMsgPresent` flags false, never an
inferred 40757. A booking observation without a native error uses those absent
flags. Existing engine string limits still apply (512 UTF-8 bytes per field).
A batch failure is matched by its original client identity (or an unambiguous
single-row request). A proven opening-row failure emits no close diagnostic.
Missing, foreign or conflicting identities in a multi-row batch emit one event
with `requestAttribution=ambiguous` and the raw code/message, without guessing a
symbol, side, size or reservation count. Exact matches and booking observations
carry `requestAttribution=exact`. A native failure-list row has reason `rejected`
even when its request attribution is ambiguous; this is a diagnostic label,
independent of the command's unchanged native-code outcome classification.

Booking correlation retains at most 512 closing requests for five minutes and
consumes each on its first matching native observation. Older REST reads cannot
answer a newer request. Matching bookings emit nothing; repeated stream/read
frames cannot emit another mismatch. The observation is diagnostic only.

The Rust adapter serializes exactly these two events in the ordinary browser log
string, so the worker bridge and terminal logging retain every field. The native
host journals their JSON-escaped event notices once, including startup without a
browser peer; other event logging retains its existing behavior. No new Sentry
tags are introduced.

Exact-attribution close diagnostics also include `positionAvailable` and
`positionLocked` as native-lot-formatted decimal strings when `admitted_split`
returns a receipt for that symbol/side. This accessor certifies the exact
admitted row occurrence, unique Store row, update time, contracts and current
position epoch. A missing, retired, stale, ambiguous or otherwise unbound receipt
omits both fields; they are never inferred from position total. Ambiguous batch
failures carry neither field. Frame-fed consumers without their own native split
receipt also omit them; frame/model quantities never stand in for a receipt.
The same read-only binding applies to refusals and first-booking size mismatches
and adds no event or request.

## Stop-entry brackets (AGT-115)

Stop, take-profit and trailing payloads (Classic `algo_payload`, UTA `strategy_payload`)
never carry the order's own legs; they are position TP/SL or trailing closes. Such an entry
with an attached stop-loss/take-profit used to place without it (live, 2026-11-21); the
whole command now refuses in `preflight` before any I/O with the engine's shared `stop_entry_legs_refusal` copy.

## Stop-limits (TEAL-1178)

A sized stop whose `price` differs from its `triggerPrice` runs at a limit: Classic sends
`executePrice` on `place-tpsl-order`, UTA sends `slOrderType`/`tpOrderType` `limit` with
`slLimitPrice`/`tpLimitPrice`. Without a seen position it is still sent, at the typed size
(TEAL-1165). With size 0 it is refused unsent, because a whole-position stop only runs at market.

## Refused native modifies (TEAL-31)

A Classic plain limit amends with one `modify-order`. When Bitget refuses it, only
`40922` ("Only work order modifications are allowed": the order is no longer a `live`,
untouched limit) falls back to cancel-then-place, because it says nothing about a fresh
placement at the new price. The replacement is the new size less the store's fill, so the
fallback runs only when the store already holds a fill and it is still the fill the
replacement was sized from. Otherwise the fill behind the 40922 has not reached the store,
and the replacement would place it again, so the amend ends "not changed" with no cancel.
A fill landing between the 40922 and the cancel is the cancel-replace race every such
path shares. Every other explicit refusal ends the amend `Rejected` with
`Your <symbol> order was not changed: Bitget <code>: <message>` and no further write:
price limits and bands (43008/43009/43039/43040, 40815/40816, 22006–22009), size, value
and balance (43006/43007, 45110–45114, 40762), tick (45115), fills above the new size
(70218), a gone or finalized order (43001, 45031), preset TP/SL (43024), no change
(40923), and any other code, documented or not. Codes the table marks ambiguous
(40010, 40725, 45001, busy, timeout) and 408/429/5xx stay Unknown and are never resent. PARITY-EXCEPTION: legacy TS fell back to cancel/replace after any
modify error. None of these codes is captured live; the only team key is reserved.

Before any amend write of a limit (native modify, the 40922 fallback, UTA and Classic
legged cancel-replace), the new price is checked against the catalogue's
`buyLimitPriceRatio`/`sellLimitPriceRatio` ([contract config](https://www.bitget.com/docs/catalog/classic-contract-market/classic-contract-market)).
Bitget does not name the band's reference price, so a buy above `(1 + ratio)` times, or a
sell below `(1 - ratio)` times, any live mark, last or index price is refused `NotSent`
with the order untouched. Without a published ratio or a live price nothing is guessed.
Stop triggers are not checked. An accepted native modify is itself cancel-then-create
on Bitget's side ("Modifying size and price will cancel the old order; then create a new
order asynchronously"), so an asynchronous create failure can still end the order; the
band check narrows that before the write.

## A sized stop before its position is seen (TEAL-1165)

A stop or take profit with a size is sent with that size even when the SDK sees no position
yet, or one under a lot. Only a typed 0 means the whole position. The
engine's `order_minimum` refuses an edit, or a whole command, with a size that rounds to 0, and
`place_calls` checks again after queued work. The entry never goes out without its stop.

The typed size is kept because an entry sent just before the stop can fill first, and a
whole-position stop would then close all of it. While the side is flat Bitget refuses both kinds with `31008`.
Checked live on a unified account on 2026-12-24: right after an entry of 16, a whole-position
stop covered all 16 and one of size 4 stayed at 4. No Classic account was available to check.
