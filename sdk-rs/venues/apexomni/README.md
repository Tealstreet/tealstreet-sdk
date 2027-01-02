# ApeX Omni signing and socket liveness

No-body REST requests use `application/json; charset=utf-8`. Form and multipart
requests retain their own media types; unsigned klines retain no signing headers.

## Hosted and delegated signing

RemoteSigner accounts use the same dispatch recipes as local accounts for every
signed REST request and private WS login. The hosted device owns the API secret
and the 65-byte OmniKey seed; neither is sent to the origin or in a signing
request. ApeX requires both API authentication and zkLink order authorization
([official API guide](https://api-docs.omni.apex.exchange/)). No EVM private key
is needed by the running SDK after the OmniKey has been provisioned.

The origin keeps its public API key and API passphrase. The passphrase is a
protocol presentation credential, held in Present-only provider custody and
used for the required REST header/WS login field. It is absent from batch
requests and replies. Generic exchange options retain none of these credentials.

`ws-auth` with `outputFormat: apexomni-batch` carries a closed descriptor of
36-byte contract orders and canonical HMAC parts. Result references select each
contract's hex signature exactly once. The device reconstructs the complete
atomic graph, signs contracts with its OmniKey, then signs the HMAC with the
base64 **text** of its API secret. The reply contains the public credential,
contract signatures and MAC. Opaque key refs never cross this wire.

Only the contract-order zkLink transaction shape is accepted: transfers,
withdrawals, unrelated operations and malformed/foreign graphs refuse. API
keys plus OmniKey custody are the supported delegation model. Private
PayloadSigner remains `unsupported/notSent`: a single HMAC callback cannot
authorize zkLink orders. Secondary read keys are also `unsupported/notSent`,
matching the venue's existing primary-only credential model. There is no local
key fallback when a delegate fails or becomes unavailable.

Explicit `publicDataOnly: true` accounts, including those with no key, ignore
unused signing callbacks and credentials. Public mode is resolved before
private custody validation, installs no signing provider or identities, and cannot authenticate
private requests. An unused RemoteSigner or PayloadSigner cannot make a public
account require a passphrase or fail private-mode validation.

Native fixture signing compares local and device operations/signatures across
REST reads, ordinary/protective orders, cancellation, cancel-all, leverage,
cancel/proof/replacement amendments, write signature-rejection re-signing and private
socket login. Signed reads never re-sign after a refusal: ApeX verifies the primary
canonical text and refuses the whole-second legacy text wherever they differ (AGT-75). Tests retain the independent npm zkLink golden signatures.
Malformed/canceled delegate results cannot publish partial signing batches or
send a write; dispatched Unknown outcomes retain the existing reconciliation
and no-replay behavior. Details: `docs/plans/callers/apexomni-hosted-signing.md`.

## Unknown order status evidence

Private-stream `row.skipped` warnings include only the rejected status token.
Tokens of at most 32 printable ASCII bytes are quoted, with quotes and backslashes
escaped, unless the generic notice formatter would attach IP whitelist advice.
Those tokens, longer tokens, control characters and non-ASCII input use a
placeholder containing the UTF-8 byte count and SHA-256 hash. The complete warning
is bounded to 128 printable ASCII bytes and includes no other row fields. Unknown
statuses remain refused; this diagnostic does not add status mappings or change
orders. Real authentication refusals retain their existing advice.

## Fill reads

A fill read asks `/v3/fills`, then `/v3/history-orders`, each by native symbol (`BTC-USDT`) and
display name (`BTCUSDT`), and stops at the first page with fills. A failed fill read is reported as
a failure: when no page has a fill to return and a native-symbol read failed, the socket's fills or
an empty list never stand in for it. A failed display-name read alone does not count, since the
native symbol's answer covers the same market. A row that is a fill but cannot be read fails the
read, or marks it incomplete beside readable fills.

Known limits:

- A `/v3/history-orders` page is counted by its filled orders. A full page of mostly cancelled orders
  therefore reads as complete, though older filled orders may follow it.
- A read with its own limit, or without a start time, never marks a full page. An order's fills are
  picked from the symbol's newest page (at most 100 rows), so they can be missing without a mark.

## Order status mapping

The [official open-order and history status catalogue](https://api-docs.omni.apex.exchange/#get-open-orders)
uses `PENDING`, `OPEN` (including partial fills), `UNTRIGGERED`, `FILLED`,
`EXPIRED` and `CANCELED`. The mapper accepts those exact values in REST snapshots
and private stream rows. Cancellation uses one `L`; no documented `CANCELLED`
alias is assumed. Canceled and expired rows retain their reported fill quantities.

`CANCELING` is undocumented but observed: the bounded diagnostic above captured
`unknown order status: "CANCELING"` from apexomni-t on 2026-11-19 (exchange-01,
11:16:55Z and 11:36:49Z) while a cancel was in flight. It maps to the
non-terminal `Canceling`, so the order stays listed with its fills and cannot be
amended; only a later `CANCELED` removes it.
Unknown statuses produce `row.skipped` and preserve the existing live order;
they cannot establish cancellation or another terminal outcome. A new mapping
requires the actual venue value and evidence of its meaning.

## Limit amends (TEAL-29)

ApeX documents no order modify, so an amend cancels, proves the cancel, then places a
replacement. ApeX also publishes and enforces no limit-price band. Live on 2026-12-02
(team row 29, DOGE-USDT at 0.0591), post-only buys at 0.1× and sells at 10× rested, and a GTC
buy at 1.10× filled at the book. `maxMarketPriceRange` (0.045 there) does not bound limits, so
no band check is made before the cancel; inventing one would refuse valid orders.

What still ends an amended order is a replacement ApeX refuses after the cancel landed. Live:
moving a resting sell to 10.0 cancelled it, then the replacement drew code 3
`ORDER_THERE_IS_NOT_ENOUGH_MARGIN_TO_OPEN_POSITION`. Code 3 is shared, so only its exact captured
keys are refusals: that margin key (`InsufficientBalance`) and the reduce-only key. Either one
reports "Your … order was cancelled and its replacement was declined", with no
`order.outcome_unknown` and no reconciliation read. Any other code 3 key stays Unknown.

## Moving a stop (TEAL-1158)

ApeX has no edit call. Full-size reduce-only stops rest side by side on one position, `STOP_LIMIT` (what our stops are) and
`STOP_MARKET` (what ApeX makes of a filled entry's stop), also two at one price (live 2027-01-01). So a stop that stands by
itself moves with the new one first and the position always has one (`src/trading/stop_first.rs`):

1. **Place** the new stop. Before it leaves, the old one must be unchanged, the position open and the new trigger not past
   the price. A refusal changes nothing: the old stop is named as still in place.
2. **Read** the new one every 250 ms for up to 10 s (`SHOWN_WAIT_MS`), since `PENDING` proves nothing. Proof is `UNTRIGGERED`, or
   `FILLED` when its price was reached at once. Without proof, also when only part of it filled, the old stop stays.
3. **Cancel** the old one and read it until it has ended. A refused cancel is read too: the stop may just have fired. The
   account stream can show meanwhile that the new stop ended or was reached without filling whole: then no cancel is sent.
4. **If the old stop filled meanwhile**, the new one stays and the trader is told. A stop can be smaller than the position, so
   what is left keeps a stop. Two full-size stops stay when half the position is closed, and ApeX ends both itself once it is
   flat (`REDUCE_ONLY_CANCELED`, live 2027-01-01). Not measured: a position that turns to the other side in one fill.
   If the new stop has ended too, the trader is told that the position may have no stop.

While both rest, a stop smaller than the position can close up to twice its size if the price runs through both. That is
accepted: the other order of steps leaves the position with no stop for that time.

Every other edit still cancels first and puts the original back when its replacement is refused: a take profit, a stop
attached to an order, one that is not reduce-only (two of those could both open), one that has partly filled, and one too
large for a single ApeX order.

## Editing a partly filled order (TEAL-1431)

Editing an ApeX order keeps the stop for the part that already filled (live 2026-12-30). ApeX has
no edit call, so the edit runs these steps in order (`src/trading/separate.rs`; the TypeScript
reference's `apexomni.separateLegs.ts` runs the same ones):

1. **Look up** what an earlier edit of this order left. Every separate leg is recorded before it is
   sent, so a lost answer is known about. It is read by its order ID, or by its client ID
   (`/v3/order-by-client-order-id`; ApeX answers an unknown one with an empty `id`). Found, it
   counts. Absent there and from a whole `/v3/open-orders` list, and sent at least 5 s ago, it was
   never placed. Anything else refuses the edit.
2. **Cover** the filled part: a reduce-only `STOP_MARKET`, then a `TAKE_PROFIT_MARKET`, each only
   where the order has that leg, at the edited price and the leg's own trigger source, less what
   stands already and never more than the position. The positions are read for this (`/v3/account`),
   and again while they lag a fill the stream told in the last 5 s. Nothing held on the order's side
   means nothing to cover, so the edit goes on without separate legs: the trader closed that part, or
   the order only reduced the other side. Positions that can't be read, or still lag, refuse the
   edit. A leg that fired closed its part, so it counts as covered, but not against the position,
   which lacks that part already. A position smaller than expected has the resting legs read again
   first: one may have fired. Each new leg is read until it is `UNTRIGGERED`, `OPEN` or `FILLED`. A
   failed read is retried once. A refused or unproven leg ends the edit with the order untouched, and an
   unanswered one is never resent. The message names any separate leg that stays.
3. **Remove** a separate leg an earlier edit placed at another price, now that its successor rests.
4. **Cancel** the order and prove it. If ApeX refuses the cancel, the order is read once: filled, it
   goes on as a whole fill; otherwise the edit ends and the separate legs stay.
5. **Cover what filled in the meantime**, as in step 2, before the replacement is placed. A
   refused or unproven leg here means nothing replaces the order, and the message names the size.
   An order that filled completely during the cancel gets no extra legs here.
6. **Replace** the order for what is left; or, if it filled completely, **settle**. ApeX makes a
   leg of its own for the whole size, and it is read back by its client ID. Once it is, the
   separate one of that kind is cancelled and read until it is gone. A whole fill alone is no
   proof: if ApeX's own leg is not seen within 3 s, the separate ones stay, what filled during the edit
   gets one too, and `order.partially_filled` names what is open.

Rules around them:

- ApeX sizes its own legs to their order, not to the position, so the separate legs of an order
  that was replaced stay needed and are never removed.
- Two full-size reduce-only stops at one trigger end flat, never reversed: ApeX cancels the one
  that finds nothing to reduce, and every reduce-only order once the position is flat.
- A trigger the price has already passed fires at once and closes the filled part. That is right:
  the trader's stop price was reached, and the fill is reported like any other.
- A filled part under the market minimum cannot have a stop. Before the cancel the edit is refused;
  after it, the rest is still replaced and `order.partially_filled` names the size without one.
- If the order filled completely before its stop or take profit could move, ApeX's own leg has the
  old price or trigger source. Both legs stay, and the edit fails with both prices named.
- A leg that fires at once closed its part, so the other kind gets none for it.
- After the cancel a read that never answers does not end the edit. A separate leg that can't be read
  again counts as unconfirmed: it is named, covers nothing, and what it covered gets a new leg. Only
  another read may follow a failed one, so the order is read once more before the next write.
- Once the cancel was sent, no edit ends without either the stops in place or a message that names
  what is uncovered (`tell_uncovered`, `tellUncovered`), however it ends: by an answer, a failure, or
  the engine itself. That is a filled part that is still held and lacks the resting stop or take
  profit the order asks for; each is told by itself. Those the trader placed count. What else the
  trader holds is not told.
- It is told where the edit ends. The engine can end an edit by itself, with no call to the venue:
  that edit is kept, one for each order, and told at the next event of any kind, before anything
  else runs. It leaves the list only once it was told (`tell_ended`).
- A removal without an answer ends the edit as unknown. The next whole list of orders, asked for
  after it, settles the leg, and what stays is told then.
- The record holds 64 legs. A full one drops a leg whose state is known first; one never confirmed
  goes only when there is no other, with a warning.

How an edit can end once its cancel was sent, and what the trader gets:

| End                                                           | Result                                                                                     |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------------ |
| Cancel unanswered, or its proof can't be read                 | "cancellation wasn’t confirmed"; the uncovered size, as far as known                       |
| Cancel refused, the order stands                              | What stays, and the uncovered size of a later fill                                         |
| Cancel refused, the order can't be read                       | Rust: "cancellation wasn’t confirmed". TypeScript: ApeX's reason. Both: the uncovered size |
| Cancel refused, the order had ended                           | The edit goes on, sized by that read                                                       |
| More fills than are counted (4096)                            | The error and the uncovered size                                                           |
| Positions can't be read or lag, the stream shows a position   | Legs placed, the edit goes on                                                              |
| Positions can't be read or lag, the stream shows none         | No replacement; the message names the size                                                 |
| A separate leg can't be read again                            | A warning names it, a new leg is placed, the edit goes on                                  |
| ApeX's own leg can't be read after a whole fill               | What filled during the edit gets a separate leg                                            |
| A late leg is declined, unanswered or unproven                | No replacement; the message names the size                                                 |
| A late fill is under the market minimum                       | Its size is named; the replacement is placed                                               |
| A removal is unanswered after a whole fill                    | The leg is named; ApeX's own is proven by then                                             |
| Replacement refused, unanswered or impossible to build        | The legs are in place; the message says that the order is gone                             |
| ApeX can't be reached before the next write (Rust)            | "ApeX couldn’t be reached", that the order is gone, and the uncovered size                 |
| An internal engine error, or an answer it can't record (Rust) | The error, that the order is gone or unconfirmed, and the uncovered size                   |
| The engine ends the edit itself: HTTP 408 or 5xx, a deadline  | The words prepared for that call, then the uncovered size                                  |

Known limits:

- A late fill that ApeX has not told by the time the edit ends can't be named when the cancel is
  never confirmed. The message then says to check open orders. Nothing can be shown if the app
  closes during an edit.
- An order that fills after its edit failed leaves its separate legs beside ApeX's own. Only a
  command may write here (`fences_command_writes`), so they are named once, and the trader can
  cancel them by hand. TEAL-1292 is to remove them.
- The record is in memory. After a reload the legs are ordinary orders, and an edit tried again can
  place a second one. A separate leg's client ID carries the ID of the order it belongs to where
  other IDs carry the account's (`apexomni-<order>-<time>-<number>`, unless the size had to be split),
  and `/v3/open-orders` returns it, so TEAL-1292 can recognise them.

`/v3/open-orders` answers every order at once, untriggered separate legs included (110 of 110 live,
2026-12-30; `limit` and `page` are ignored). ApeX cancels a separate leg when the position it
would reduce is closed or turned over, so it never acts on a later one. One placed with nothing held
stays, also while a position on the other side opens and closes.

The command's result names the replacement alone.

What an edit has to tell beside its result goes out as `order.partially_filled`, the warning code
every host shows to the user. `setting.caution` reaches only the log.

`isPositionTpsl` marks the stop and take profit of a filled order. The stream owns those rows: an
`/v3/open-orders` read never removes one. A row being cancelled stays until it is gone, and only a
new socket's first frame, every row of it read, ends one it does not list.

## A stop for the filled part (TEAL-1431)

A stop attached to an ApeX order works only once the whole order has filled. Until then the filled part gets a separate
reduce-only stop, and a cancel waits for it. Which stop is due, its size, and every message are the
engine's (`sdk-rs/engine/src/cover.rs`, shared with Hyperliquid, BloFin and Bitunix);
`src/trading/filled_part.rs` only reads and writes for it, one call after another on the command's Plan.

`CoverFilledPart { id }` leaves the order waiting. It reads, in this order:

1. `/v3/open-orders`: the order, its attached stop, and the separate stops. An order missing there is read by
   itself (`/v3/order`), because only its own row says that it has ended.
2. For one that filled whole, the stop ApeX makes of it, by client ID. No list of orders shows that one.
3. `/v3/history-orders` of the market, when a separate stop is gone: one the trader cancelled is not put back, and
   one that fired without closing its part is placed once more. Unreadable, it is skipped.
4. `/v3/account`, for how much is still held. It is read again while it lags a fill of the last 5 s.

The stop is a `STOP_MARKET` with the attached stop's trigger price and source. ApeX answers `PENDING`, so it is read until it
is `UNTRIGGERED`, `OPEN` or `FILLED`; `CANCELED` there is a refusal. One without an answer is never sent
again while it may still land. Its client ID carries the order's mark in the place of the account (`f9` and eight
hex digits), which is how any other client finds it again. Once the order has filled whole and
ApeX's own stop works, the separate one is cancelled.

`CancelOrders` does the same for each named order that has an attached stop and a filled part: stop, proof that it
rests, cancel, then how much had filled at the end. What filled in between gets a stop too. Without a proven stop the
order stays and the error contains `CANCEL_HELD`. Orders that need none go first. Naming the attached stop as well, or
`CancelOrdersWithoutStop`, cancels at once. `CancelSymbolOrders` is ApeX's own cancel-all and adds no stop;
a partly filled order that ends that way, or outside Tealstreet, raises one warning when its part is held without a stop.

An edit counts these stops as its own, and ties the stops it places the same way, so neither places a second one
(`Trading::adopt`). The edit's own steps stay in `src/trading/separate.rs`, since they move a take profit too.

A held cancel can be pressed again, which tries again, and the trader's own "Cancel anyway" always cancels
(`CancelOrdersWithoutStop`). A part under the market's minimum never holds one: it goes at once, and the trader is told
that the part has no stop. A stop past its price fires at once and closes the part.

ApeX carries out one command at a time, so another one waits behind these calls. A read gets 5 s and each phase 15 s; then
the command ends, with nothing cancelled that could be left bare. `CoverFilledPart`, which nobody waits for, steps aside
for what the trader sends while it has written nothing, but not twice in a row. Pins: `tests/trading/filled_part_stop.rs`.
Not yet tried live: the command itself, and the rows of `/v3/history-orders` (from ApeX's documentation).

## Part fill warning (TEAL-1431)

When part of an order with an attached stop or take profit has filled and the rest keeps resting,
the trader is told once per order (`order.part_unprotected`, `src/part_fill.rs`), with the size no
separate order covers. It is judged 5 s after the newest part fill, and at most 15 s after the first:
by then the rest may have filled, or Auto SL may have placed its stop. An order being edited waits, and so
does one whose filled part is getting its stop.
The record is in memory, so a new engine tells it again.

## Socket supervision

Private sockets use `safe_cex_engine::socket::Supervisor` with a ten-second
connection deadline and a separate ten-second authentication deadline. Native
heartbeats run every 5 seconds; 30 seconds without traffic closes the socket.
Pongs do not extend authentication. Rejected login closes and retires the socket
before scheduling capped exponential backoff with jitter. Stable authenticated
traffic resets backoff; merely opening a socket does not.

ApeX keeps the production-compatible login → immediate three-channel subscribe
→ ping ordering. A successful login acknowledgement or a validated native
`ws_zk_accounts_v3` snapshot/delta establishes readiness, including wallet-only
updates for flat accounts. Wallet proof requires its account ID, supported token
and finite balance; supplied pending amounts must be nonnegative. This proof
does not change balance mapping. Malformed private rows,
empty envelopes and unrelated messages cannot cancel the authentication deadline.
An unrelated subscription rejection does not retire an authenticated socket.

The existing public socket policy remains separate. Deterministic lifecycle
regressions are in `tests/socket_liveness.rs`; private replay tapes provide
scripted evidence, not live account connectivity evidence.

## Unknown outcome telemetry

ApeX Omni opts into the engine's sealed-Unknown hook. Native-decoded Unknowns
emit on the existing terminal path; engine-sealed write failures use only the
hook. Request dispatch, refusal retries and protective put-back are unchanged.

`order.outcome_unknown` emits only `command` (`apexomniWrite.<command ID>`), literal
`unknown` outcome, decimal `request`, `placedOrderIds`, `unknownIndices` and an
optional HTTP `status` in 100–599. Both lists stop at 16 entries. Native IDs are
1–32 decimal digits and stay whole under the 512-byte log field limit; indices
are 0–65535. URLs, query strings, bodies and signed payloads never enter the
projection. NX FIELD_RULES #9262 must be merged and shipped before publication.

## Causal open-orders read (TEAL-1006)

`refreshes_orders` is true: every published `/v3/open-orders` read commits an account cover.
[Its documentation](https://api-docs.pro.apex.exchange/) lists `STOP_*` and `TAKE_PROFIT_*`
types and the `UNTRIGGERED` status under open orders, with an optional symbol filter and no
paging. The cover dates from the orders reply's own release, also when the positions reply
publishes the snapshot later. An order accepted, or left unconfirmed, while the read was out
leaves it without a cover, because its row arrives after the acknowledgement.

The cover speaks only for markets the client carries: an order on any other market neither blocks
it nor is claimed absent. A row naming no market leaves the read without one.
