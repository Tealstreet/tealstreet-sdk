# Crypto.com socket recovery

## Hosted signing

REST and private WebSocket authentication use HMAC-SHA256 with the account's
API key and secret. The canonical payload is `method + id + api_key + sorted
parameter names/values + nonce`, and the signature is lowercase hex. The nonce
and request id are the dispatch protocol timestamp in milliseconds. See the
[official authentication contract](https://exchange-developer.crypto.com/exchange/v1/docs/api/rest/crypto-com-exchange-api-v-1).

Local and hosted accounts share the existing `sign::Envelope` dispatch recipe.
Owned provider setup holds the secret; generic engine options contain only
opaque identities. RemoteSigner sends canonical bytes through the existing
`ws-auth`/`hex` callback for REST and WS, never signing material or opaque refs.
The device's hosted capture resolves its own primary identity. Failed signing
has no local-key or PayloadSigner fallback and cannot dispatch a private wire.

PayloadSigner can sign the same canonical HMAC payload for private REST reads
and writes. It uses the REST-only private-feed policy: reconciliation continues,
but private user sockets, authentication and reconnect upkeep are suppressed.
Public feeds are unchanged. RemoteSigner keeps private streaming.
Bounded callback metadata follows the declared HTTP header policy in both
native dispatch and hosted HTTP capture. The HMAC stays in the JSON `sig` field;
HTTP headers never replace it. WebSocket authentication refuses result headers.

Crypto.com subaccounts authenticate with their own API key/secret; this SDK
adds no wallet/agent signing or threshold-cosigning protocol. Hosted secondary
read credentials are refused with `unsupported` / `notSent`, because the raw
HMAC callback has no slot selector. Native private requests are POSTs and keep
their existing primary selection. Remove secondary credentials for Hosted use.

Golden fixtures cover every signed native method (account/identity, positions,
balance, ordinary/advanced open orders, trades/order/transaction history,
ordinary/advanced placement, cancellation, amendment, cancel-all and leverage)
and WS authentication. Existing native fixtures also compare their actual
dispatched signing results with device captures, including recovery and
ambiguous writes. SDK/WASM tests compare local, keyless Hosted and PayloadSigner
captures without network I/O. No WASM budget cap is changed here.

## Socket recovery

Market and user sockets have independent engine `Supervisor` instances with
10-second connection deadlines and 90-second receive watchdogs. Reconnects use
capped exponential backoff with deterministic jitter; short open/close flaps do
not reset the failure count.

The existing one-second delay before subscriptions/authentication remains.
Private login must succeed within 10 seconds of opening. A rejected login closes
immediately and retries after backoff. Heartbeats are answered with their native
request ID but cannot extend the authentication deadline. Retired sockets cannot
supply authentication acknowledgements to replacements, and duplicate successful
acknowledgements do not duplicate subscriptions. No active client ping is added.

Authentication requires an explicit numeric `code: 0` in the native reply.
Missing or malformed auth codes leave the login pending until its existing
deadline; heartbeat traffic still receives replies but cannot authenticate the
session or extend that deadline. Public data-envelope defaults are unchanged.

Candlestick subscriptions discard their entire first data response, including
the newest row, because it is a history snapshot. Only subsequent pushes enter
live candle frames. Reconnects, repairs, and a new subscription after the final
unsubscribe each discard history again. Requested history is available through
`FetchCandles`. Both live and fetched candles convert Crypto.com's millisecond
start times to Unix seconds, preserving fractional seconds.

Released writes answered with HTTP 408, 429 or 5xx remain `Unknown`, even when
the body carries a native refusal or signature code. Such a response cannot
authorize another physical attempt of that write or release its uncertainty
fence. Documented signature refusals at non-ambiguous statuses keep their bounded
retry; account and prerequisite read retries are unchanged.

## Amend acknowledgements (TEAL-226)

Crypto.com documents an amend ack as "simply a confirmation of the request", and
`amend-order` "performs cancel and then create behind the scene". So the ack
answers the command and moves no row. It asks for an order census 250 ms after the
last ack, and one confirming census 2 s after it, for a replica that lagged past
the first; neither waits for the 10 s poll. A burst of acks shares both, so it costs
two censuses. A census already running reads again right after it ends. The census
and the private order frames move the rows, under the existing census ordering.

## Cancelling a dropped row (TEAL-289)

A row a snapshot dropped while it was open (`Store::lost_order`: a reconnect, or a
page engine's later source snapshot) is cancelled from that kept copy in
`CancelOrders` (AGT-394, TEAL-289). The copy's own type picks the path, as a listed
row's does: a stop-loss or take-profit goes by `private/advanced/cancel-order`,
anything else by `private/cancel-order` with the copy's own symbol. An accepted
cancel or a `40401` NOT_FOUND answer ends the copy; that answer reads exactly as it
does for a listed row. An Unknown answer keeps the copy and is never resent. An id
with no row or kept copy is still refused NotSent and never guessed onto a symbol:
"Open orders are still loading" while the store's orders are unloaded, otherwise
"isn’t among your open orders". Crypto.com does not take `CancelOrdersWithSymbols`.

## Unknown-outcome telemetry

Crypto.com opts into the engine's immutable Unknown-outcome hook. Native-decoded
uncertainty emits once from the response that halts the action, since failing
the plan seals it; engine-owned failures use the terminal hook instead. Dispatch, pacing and retry decisions are unchanged.

`order.outcome_unknown` projects only NX #9262's closed fields: `command`
(`cryptocom.<command ID>`), decimal internal `request`, literal `outcome=unknown`,
`placedOrderIds`, `unknownIndices`, and optional integer HTTP `status` (100–599).
Both lists contain at most 16 entries; native IDs are 1–32 decimal digits and
indices are 0–65535. Long ID lists stop at a whole-entry boundary below the
engine's 512-byte field cap. An absent status is omitted. No URL, endpoint,
query, body, signed payload, account name or free-form error is projected.

## Causal open-orders read (TEAL-1006)

`refreshes_orders` is true: every published order census commits an account cover. A census is
[`private/advanced/get-open-orders`](https://exchange-developer.crypto.com/exchange/v1/docs/api/rest/private-advanced-get-open-orders)
and then
[`private/get-open-orders`](https://exchange-developer.crypto.com/exchange/v1/docs/api/rest/private-get-open-orders),
both without `instrument_name`, which means all, and neither paged. The cover dates from the first
list's release and speaks only for markets the client carries: an order on any other market is
skipped, does not block the cover and is never claimed as absent. The docs do not say whether the
regular list also holds waiting triggers, so only both together prove one, and the order matters: a
trigger that fires between the reads moves to the regular list, which is read last. An order in both
keeps its regular row. A failed list, a carried row
that does not map, a row naming no market, a working order on a malformed catalogue market, an
order that changed while either list was out, or a write dispatched or ended meanwhile leaves the
census without one.
