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

## Amend read-back (TEAL-226)

Crypto.com documents an amend ack as "simply a confirmation of the request", and
says `amend-order` "performs cancel and then create behind the scene". So the ack
alone never moves the stored row. The command still succeeds at the ack; only the
row waits.

When the ack names the amended `order_id`, the order is read back by id:
`private/get-order-detail` for a limit, `private/advanced/get-order-detail` for a
trigger order. An ack naming another order proves nothing about this one; it
sends no read and owes an order census. A read that rests and shows the requested
`limit_price` (or `ref_price`) and `quantity` is the newest state there is unless
the stored row is newer. The row then moves to the read's own row, stamped with
its `update_time` and keeping the larger fill, even if it changed since planning.
These move nothing:

- a stored row newer than the read, since the newer write already stands;
- a stored row at the read's own time showing a different price or size, which
  owes an order census;
- a failed, refused, unconfirming or untimed read, which owes an order census.

An owed census (`orders_owed`) makes the next cycle read the orders, whatever the
four-cycle rhythm says. One owed after a cycle's order read went out runs another
cycle.

Every frame and census row is ordered by its `update_time` against the stored
row's `last_update`. One older than the stored row moves no price or size but
advances a larger fill. A frame at its time showing a different price or size is
treated the same and also owes a census. A census row at that time applies: a
write after the census went out keeps its newer order version, so the census is
the later state and settles the tie without another read. Otherwise the newer row
applies and still keeps the larger fill. A time more than five minutes ahead of the clock takes the stored row's time
instead, so one skewed row cannot hold the order off for good.

The private replay tape records the amend's `get-order-detail` answer, so the
replay exercises the read-back rather than its failure path.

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
