# Bitrue socket recovery

Bitrue is admitted by the SDK beta roster for Client and Hosted construction.
SDK #3502 restores the live venue dropped by #3317 without a product decision;
existing signing, public-mode and credential-placement checks still apply.

Public and private sockets use independent engine `Supervisor` instances with
10-second connect/token deadlines, 20-second receive watchdogs, and capped
exponential reconnect with deterministic jitter. Opening a socket does not
reset an unstable session's failure count.

Heartbeats remain server initiated. Public replies preserve the existing
literal and numeric pong forms; private replies preserve the server timestamp.
Each private recovery POSTs a fresh futures listen key. Session generations
fence late responses and cancel old keepalives. Public reconnects retain
subscription ownership and invalidate books.

## Candle and trade history (TEAL-1442)

Bitrue serves both only over its WebSocket. Its REST `klines` ignores every date
parameter and returns the newest 300 rows, so it cannot page back. The reads use a
connection of their own (`src/reads.rs`) because hosts keep the public feed closed
(the candle server) or shared (hosted accounts):

- One connection per engine, opened by the first read and closed after 30 s idle. It is an
  engine-managed connection like the price and account streams (`src/sockets.rs`), so a new one
  waits for the backoff: 1 s, doubling to 10 s, starting over after 30 s connected.
- An answer names only its channel, with no request ID. So each channel has one request out at
  a time, and Bitrue has 5 s to answer from when it was sent. A read waits at most 30 s to be sent.
- A timeout fails only its own read. A late answer would pass for the next on that channel, so the
  channel is asked again only after that late answer, or on a new connection, which is made
  once the other channels have their answers.
- A dropped connection fails the reads it was asked; the ones not sent yet go out on the next. One
  that never opened fails them all.
- `endIdx` is the last candle's time in seconds, as a JSON number. Bitrue drops the
  connection when it is a string. It is ignored without `pageSize`.
- `tests/fixtures/candle-history.json` is a recorded answer; the TypeScript reference
  (`bitrue.ws-history.ts`) is tested on the same file.

## Fills and order ends (TEAL-1447)

`src/settle.rs` gives every order a known end and announces every fill once.

**What is announced, and at what price.** Look-ups and the stream write one ledger of announced
quantity (`Account::execution`), so an amount both report is announced once and never again at a
better price. An execution's own price (`L`) is announced at once, and so is the order's average for a fill
that is all the order has filled. Any other fill waits for its trades (`GET /fapi/v2/myTrades`), and has no
price if they are not found: the average may be rounded, so it never prices a later fill (TEAL-1453).

- Trades count only when the list is complete and they add up to the order's filled amount in coins.
  Bitrue has served quantities in contracts and in coins; price and quote amount prove which.
- A page of 1,000 may be cut off at either end, so the time before and after it is read too, up to
  10 pages. A list still cut off then never counts.
- What an order filled before the session is old. Its trades' times say which part that is, and they are
  Bitrue's, so the start is put on Bitrue's clock first (`GET /fapi/v1/time`, unsigned, once at login).
  Trades wait for that read, how an order ended does not. A limit only delays it. After five other
  failures, about 30 s, this computer's clock has to do, and Bitrue's is asked for again every minute:
  once read, it judges everything not announced yet.

**How an order ended.** One that leaves the open orders without an event is looked up after 2 s
(`GET /fapi/v2/order`).

- Answered as open, or shown by a list or an event, it is open: nothing is reported.
- A stop's or take profit's `executedQty` is its size. Cancelled means cancelled. One that fired is
  settled by the trades of the order it became, if exactly one unknown order fits its side and size.
- After a reconnect the trades of markets with an order or a position are searched for orders that
  were never seen.
- Without a stream, for good or for more than 30 s, a market's trades are searched whenever an account
  read shows its position changed, from the read before.
- Five answers that settle nothing (about 30 s), or 15 minutes of failures, report the order once as
  not known, as `order.partially_filled`, which hosts show.

**Accepted limits.**

- Without a stream, a position opened and closed again between two account reads, 2 s apart, is not
  noticed, so its fills are not announced.
- Bitrue's clock is known to about half the round trip of its read. A fill within those milliseconds of
  the session's start may count as old or as new.

**Requests.** Order reads and look-ups share one lane: one at a time, 200 ms apart, so at most 300 a
minute together with 30 account reads beside them. After a 429, 418, 403 or `-1003` the lane and the
account poll stop for 5 s, doubling to 60 s, or for `Retry-After`. Bitrue publishes no number for its
futures limit. An account without a stream, for good (REST-only signers) or for now, reads its open
orders with the account poll:

| | order reads a minute |
| --- | --- |
| nothing open | 6 |
| margin locked by an order not seen yet | 30 |
| one market with an order or a position | 60 |
| two or more | 90 |

The answers follow Bitrue's documentation; none was recorded from a live account.

## Standalone signing codecs

Bitrue futures uses HMAC-SHA256, rendered as lowercase hex, over the exact
`timestamp_ms + METHOD + path_and_query + serialized_body` bytes. It has no
signed nonce. The receive window defaults to 20,000 ms and clamps to
1–60,000 ms; `recvWindow` is a header outside the signed payload. The engine
freezes each dispatch timestamp and rejects stale signing completions.

Standalone Client construction and hosted-signing capture use opaque identities
with the same native dispatch recipes; Hosted admission follows the SDK roster.
The hosted server's native REST origin is `https://fapi.bitrue.com`; testnet has
no origin and refuses before I/O. Hosted DELEGATED submits omit the caller ID,
since this adapter refuses one over 31 characters. COSIGNED stays proof-unavailable.
Only the provider owns the signing material. RemoteSigner
receives the canonical payload through the existing `ws-auth` / `hex` envelope;
no secret or opaque signing ref crosses that wire. Browser `signHttpRequest`
uses a standalone codec backed by native hosted capture, including requests to
the separate `fapiws-auth.bitrue.com` origin. It preserves serialized bodies and
query bytes; absolute request URLs retain their origin through the hosted
signing adapter, while only path/query enter the HMAC. It cannot fall back to a
local key on the server. Callback errors are redacted. Authentication,
receive-window, content-type and broker headers
cannot be replaced by callback metadata.

The signed endpoint inventory is catalogue `GET /fapi/v1/contracts`; account
and positions `GET /fapi/v2/account`; ordinary/protective orders and terminal
proofs `GET/POST /fapi/v2/order`, `POST /fapi/v2/cancel` and
`GET /fapi/v2/openOrders`; leverage reads/writes
`GET /fapi/v2/leverageBracket`, `POST /fapi/v2/level_edit`; and execution history
`GET /fapi/v2/myTrades`. Cancel-all, amendment and protection restore reuse
these native recipes. Public WebSocket traffic remains unsigned.

Private WebSocket authentication is signed HTTP:
`POST https://fapiws-auth.bitrue.com/user_stream/api/v1/listenKey`, followed by
the token-authenticated socket URL above. The 30-minute refresh signs
`PUT` to that same path plus the listen key. RemoteSigner supports this entire
streaming lifecycle; there is no independent socket-login MAC.
Hosted HTTP parity also covers explicit listen-key `DELETE` requests without
changing their authentication origin or path.

PayloadSigner accepts the canonical HMAC payload and selects a primary or
secondary API key explicitly. It follows the shared REST-only account policy:
account/order polling and writes remain enabled, while listen-key acquisition,
private sockets and keepalives are suppressed. Secondary local keys remain
supported. RemoteSigner's raw HMAC envelope has no device slot selector, so
secondary RemoteSigner setup refuses before I/O with `unsupported` / `notSent`
and an actionable explanation. This adapter delegates API-key custody; it does
not introduce an agent-wallet or EIP-712 signing mode.

`construction-rules.json` declares `remoteSigning.enabled`, `payloadSupported`
and `payloadRestOnly` for both admitted accounts and standalone codecs. Bitrue
uses the default admitted construction rule and the WASM beta loader ships its
family. NX's derived refusal list follows the SDK declaration on import.

Independent HMAC vectors cover every signed route plus listen-key creation and
refresh. The native fixture provider compares actual dispatched graphs and
signature bytes with hosted capture across the existing account, history,
ordinary/protective trading, recovery and failure tests. Actual Wasm tests
compare local/device and keyless/server wires at fixed and corrected clocks,
exercise private startup and REST-only startup, and reject malformed or failed
callbacks without network or local fallback. These tests use synthetic fixture
credentials and no live exchange calls.

## Legacy TS allocation parity

The splitter emits equal rounded lots plus a separately rounded modulo tail,
matching `packages/safe-cex/src/__tests__/reference/bitrue/bitrue.exchange.ts:1180-1196`.
At amount 26, maximum 5 and step 1 this sends `[4, 4, 4, 4, 4, 4, 1]`, sum 25.
KNOWN-ISSUE: legacy TS under-allocates (sum 25 of requested 26); kept for exact TS parity per Sam's decision
Rounding can also over-allocate: `0.025 / 0.01 / 0.001` sends
`[0.007, 0.007, 0.007, 0.005]`, sum `0.026`. No conservation correction is applied.
Generated below-minimum tails reach the venue rather than causing a local
split refusal, and there is no local thousand-lot gate. Existing limit/market
cap selection, quote conversion, command dispatch and guarded protective
put-back rules stay unchanged.

## Limit amends

Bitrue futures documents no order modify (`/fapi/v2` has only new order, query,
cancel and open orders) and publishes no limit-price band: `GET /fapi/v1/contracts`
carries volume and value limits only, and the ticker has no price edges. It does
refuse prices past an unpublished band (`-1138` "Order price is out of allowable
range", `-1155` "Order price deviates significantly from the latest trade price"),
so no band is checked before the cancel: guessing one would refuse valid orders
(TEAL-240, under TEAL-29).

A limit amend therefore stays cancel-then-place, matching legacy TS `updateOrder`.
What changed is how a refused replacement is reported. Every amend's replacement
is classified with `codes::REPLACEMENT`, the table stops already used: a documented
placement refusal with no order data (`-1111`, `-1136`, `-1138`, `-1155`, `-2017`
and the rest of that list) proves nothing rests, so the command says "Your
E-BTC-USDT order was cancelled and its replacement was declined" with kind
`Rejected`. Any other code, a refusal beside order data, `-1003`, 408, 418, 429
and 5xx stay Unknown and say the replacement wasn't confirmed; they used to say
"declined" while their outcome was Unknown. Nothing is resent either way. New
orders keep the ordinary `codes::BITRUE` classification.

No team Bitrue key existed when this landed (`yarn keys list -q bitrue`, rows 43
and 44 empty), so the band was not measured live; the tests use synthetic replies.

## Auto stop loss replacement

NX auto stop loss (TEAL-547) tags its stops by rewriting a minted ID's `ts` prefix to `tsasl`, keeping
its length. Bitrue's mint is a fixed `ts` plus 29 alphanumerics, so every auto stop placed as one
native order carries the tag within the 31-character limit, and the stop's `clientOrderId` comes back
on the conditional row in `openOrders` after a reload. A stop above the market's maximum size splits,
mints no ID and goes out untagged, as any split order does. Bitrue has no modify, so auto stop loss places the new stop first and
cancels the old one after (`autoStopPlacesBeforeCancel`). Placing a stop never touches another
stop: a refused or lost replacement leaves the old stop resting, uncancelled and unresent
(`tests/auto_stop_replacement.rs`).

The futures docs show `clientOrderId` on a conditional create and in `openOrders` rows, with numeric
examples only; no team Bitrue key existed on 2026-12-13 (`yarn keys list -q bitrue`, rows 43 and 44
empty), so alphanumeric IDs on conditional orders and a second stop beside a live one are not yet
measured live.

## Cancelling a dropped row

A row a snapshot dropped while it was open (`Store::lost_order`: a reconnect, or a
page engine's later source snapshot) is cancelled from that kept copy, on its own
contract and by its own route: `conditionOrder` follows the copy's type (AGT-394,
TEAL-289). An accepted cancel ends every row and kept copy that native cancel covers:
the order itself, even when a frame restored its row before the reply, and each
listed or kept leg whose `parent_id` (native `childOrders`) names it. A Closed row
stays Closed, and no other row is touched. Bitrue proves no "already gone" answer:
`-2013` and every other unlisted code stay Unknown, exactly as for a listed row, so
the rows and copies are kept and never resent. In a mixed batch the known ids, copies included,
are still cancelled; an id with no row, kept copy or acknowledged placement is
refused NotSent and never guessed onto a contract: "Open orders are still loading"
while the store's orders are unloaded, otherwise "isn’t among your open orders".
Bitrue answers no `CancelOrdersWithSymbols`; the engine refuses it before the venue.

## Causal open-orders read (TEAL-1006)

`refreshes_orders` is true for named markets: each
[`GET /fapi/v2/openOrders`](https://www.bitrue.com/api_docs_includes_file/futures/index.html) read
commits that market's cover. `contractName` is required there, so `refreshes_account_orders` is
false and a whole-account ask is refused rather than answered with one read per market. The answer
has no paging and carries conditional orders (`conditionOrder`, `triggerPrice`) and their
`childOrders`. A failed read, a row that does not map, a listed order that already ended here, or
an order change while the read was out leaves the market without a cover; an overtaken read is sent
again after 500 ms. After a stream gap every market is listed again, and each of those reads also
drops the covers proved before it, so an ask can go unanswered until that sweep ends.
