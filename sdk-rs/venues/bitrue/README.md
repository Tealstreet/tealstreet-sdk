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
subscription ownership, retire pending socket reads, and invalidate books.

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

## Order units

Bitrue's `volume` counts whole contracts, each holding `multiplier` coins (0.00001 to 1,000 on
the public list). The market therefore publishes `precision.amount` 1, limits exactly as listed
and `contract_size` = `multiplier`, and order amounts are contracts (`QuantityUnits::NativePlacement`).
The shared step rule does the rounding for new orders, edits, stops and closes alike.

- A market order that opens a position is sent as money, so its contracts go through `contract_size`.
- Rows, positions and fills hold coins; a row's `remaining_native` and `filled_in_placement_units`
  hold contracts. The stream's `q` is already in coins, while `z` and `l` count contracts.
- Evidence: the futures docs' position of 30 E-BTC-USDT at 26,017.69 has `positionBalance` 78.05,
  which is 30 x 0.0001 BTC, and on the public list `maxMarketMoney` is `maxMarketVolume` x
  `multiplier` x price.
- Not proven: the docs do not name the unit of REST `origQty` and `executedQty`. They are read as
  contracts, like the order's own `volume`. No test key exists, so nothing here was measured live;
  check one order on a market whose contract is not one coin before turning Bitrue on (TEAL-1192).

## Legacy TS allocation parity

The splitter emits equal rounded lots plus a separately rounded modulo tail,
matching `packages/safe-cex/src/__tests__/reference/bitrue/bitrue.exchange.ts:1180-1196`.
At amount 26, maximum 5 and step 1 this sends `[4, 4, 4, 4, 4, 4, 1]`, sum 25.
KNOWN-ISSUE: legacy TS under-allocates (sum 25 of requested 26); kept for exact TS parity per Sam's decision
Rounding can also over-allocate: amount 25, maximum 10 and step 1 sends
`[7, 7, 7, 5]`, sum 26. No conservation correction is applied.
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
