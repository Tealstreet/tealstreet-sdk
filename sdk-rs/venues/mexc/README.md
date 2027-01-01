# MEXC Futures

## Hosted and delegated signing

Local custody and RemoteSigner share provider-owned HMAC-SHA256 signing for
all private REST requests and private WebSocket login. REST signs the public
API key followed by integer protocol milliseconds and the sorted encoded GET
query or exact serialized JSON body. Login signs the public key and timestamp.
Only that canonical payload crosses the signing callback; secret material stays
in the executing device/provider. No signing nonce is required. Native dispatch
retains its existing receive-window clamp and clock-recovery policy.

PayloadSigner is supported for canonical REST HMACs, with REST-only account
polling and no private socket, authentication timers or reconnects. RemoteSigner
takes precedence and never falls back to PayloadSigner or a local secret.
Provider refusals before dispatch remain `notSent`; ambiguous dispatched writes
remain `Unknown`. The persisted Primary account namespace is mapped before
credential trimming in both local and delegated setup.

This Futures API uses API-key HMAC, with no SDK wallet/agent cosign protocol.
Delegated custody may sign for its provisioned account's API key. Secondary read
keys retain their native custody path; the SDK's global policy currently
bypasses saved read keys. Direct secondary RemoteSigner setup refuses with
`unsupported` / `notSent`: the raw HMAC device callback cannot select that slot.
When read keys are enabled, remove them or use browser-local custody.

`tests/fixtures/hosted-signing.json` contains independent fixed HMAC vectors.
SDK tests compare local-reference, hosted capture and actual WASM delegate
bytes, including Unicode, batch arrays and serialized body whitespace. Native
tests cover dispatch, private-feed policy, clock recovery and trading outcomes.
These are deterministic fixtures; no live account connectivity is claimed.

Authentication reference: https://www.mexc.com/api-docs/futures/integration-guide

## Socket liveness

Private sockets use `safe_cex_engine::socket::Supervisor` with a ten-second
connection deadline and a separate ten-second authentication deadline. Native
heartbeats run every 8 seconds; 20 seconds without traffic closes the socket.
Pongs do not extend authentication. Rejected login closes and retires the socket
before scheduling capped exponential backoff with jitter. Stable authenticated
traffic resets backoff; merely opening a socket does not.

The existing public socket policy remains separate. Deterministic lifecycle
regressions are in `tests/socket_liveness.rs`; private replay tapes provide
scripted evidence, not live account connectivity evidence.

Private read refusals are decoded from success:false before list validation.
Startup, background account reads, identity, leverage and history retain the
native code and a bounded native message. Codes 401/602 are invalid-key or
signature refusals, 402 is expiry, and 406/511/701–704 are permission refusals;
background diagnostics use auth.rejected. A malformed envelope, an HTTP
status alone, or error-looking text cannot prove a key refusal.

Generic HTTP 425 read failures add a closed `requestClass` from the pending
request and an optional present, nonnegative safe-integer `venueCode`. Any other
non-200 read or write whose body carries such a code adds both too, and an
ordinary (non-protective) write's typed error keeps it as `venueCode`
(TEALSTREET-NEXT-E4W); without a code the text stays `MEXC HTTP <status>`. The
code must come from a JSON object envelope; arrays and scalar responses supply
no code, and duplicate or malformed code fields remain absent. The
diagnostic omits URLs, queries, credentials, response bodies and response messages.
Typed envelope refusals, ordinary error text, startup completion, backoff,
signing and write outcomes (kind and outcome by HTTP status) retain their existing policy. Synthetic full-engine
controls live in `tests/http_diagnostics.rs`.

MEXC's contract error table identifies 513 as the request-time-window error
and 602 as signature verification failure:
https://mexcdevelop.github.io/apidocs/contract_v1_en/#error-code-example
https://www.mexc.com/api-docs/futures/integration-guide

Only a current signed GET receiving 513 without data may issue one unsigned
GET /api/v1/contract/ping, then replay that same GET with the same selected
credential and original ownership bound. The server sample must be a positive,
safe integer from a successful envelope. Failed, malformed or late samples do
not calibrate or replay. A second 513 ends that attempt. Writes and 602 never
enter clock recovery. Signing already takes fresh protocol-clock milliseconds
at dispatch; calibration changes outbound timestamps, not engine deadlines.

Plan/stop snapshots and protective inspection reads serialize `start_time` and
`end_time` as integer milliseconds, as required by MEXC's `long` query fields.
They use the shared protocol wire-stamp helpers after clock calibration, keeping
fractional scheduling time and backward UTC corrections intact. The 89-day
lookback, signing timestamp and mutation payloads are unchanged; invalid clock
observations preserve the last known calibration rather than inventing zero.
Full-engine fake-transport controls live in `tests/query_timestamps.rs`.

## Protective edits

Known-class price edits use MEXC's native plan/TP-SL modify endpoints without a
cancel fallback. Native modifies also require a fresh own-source reference and
an uncrossed trigger at final send. HTTP 429 and typed rate-limit errors (including
HTTP 200/code 510) are Unknown, never proof that a modify was not applied.
Price-only edits omit amount (or use 0 for full-position stops); an explicit
positive amount requests fixed-size protection. Quantity edits inspect the
original, guard the destructive send
with a genuine fresh trigger reference, and require a terminal cancellation read.
Reference receipts must be at most five seconds old on both scheduling time and
protocol UTC, including at physical release. Suspend with a stopped scheduling
clock, or a UTC rollback behind a receipt, requires a new own-source quote;
neither can renew an old mark/index receipt through sparse ticker traffic.
Only a standalone stop with exact native provenance permits one put-back after a
definitive refusal; unknown outcomes never restore or resend. See
[`mexc-protective-edits.md`](../../../../docs/plans/callers/mexc-protective-edits.md)
for the endpoint classes, legacy signer-window limit and native controls.

## One stop order with two prices (TEAL-1549)

`stoporder/list/orders` documents one order with `stopLossPrice` and `takeProfitPrice`, and
`triggerSide` 0 until one of them triggers. An order that holds both shows as two rows,
`<order>__stop_loss` and `<order>__take_profit`, both with that order as `parent_id`
(`src/stop_pair.rs`). With one price it keeps its own ID. When MEXC adds or removes a side, the rows
change with it. A removed side is sent as 0: a message that leaves one out says nothing of it, so
that side stays as the store has it. Not seen live: there is no MEXC test key.

- A cancel that names one side is refused `NotSent` with `CANCEL_LINKED`, as `stoporder/cancel` ends the
  order. The trader's "cancel anyway", both sides together, and Cancel all send one request for it.
- Moving one price sends the other one unchanged (`stoporder/change_plan_price`). A new size for one side
  is refused: it would need a cancel of both, which cannot be put back exactly.

## Waiting entries (TEAL-1560)

`order/get` does not document an entry's stop loss and take profit; `order/list/open_orders` does. An
entry that only a private message named, without them, has neither `stop_loss_known` nor
`take_profit_known`. Its edit first reads the list, 100 orders a page and 2 s a page at most, before
anything is cancelled. After five full pages without the entry it gives up. Nothing
attached: it goes on. Anything else is refused `NotSent`, and the next try knows what the list said.

## Limit amends (TEAL-29)

MEXC documents no modify for a regular limit, so an amend cancels and then submits a
replacement. The same holds for a bracketed limit, and for a resize sent through a bracket leg
alias, which re-places the parent at its own price; only a price-only leg edit is a native modify.

**Just before that cancel, the amend reads MEXC's live band** from
`GET /api/v1/contract/ticker?symbol=…`: `maxBidPrice` for a buy, `minAskPrice` for a sell. A
tick-rounded replacement price past it is refused `NotSent` with the order untouched; so is a band
that cannot be read (a failed request, `success:false`, or a missing field), with "Try again".
Contracts whose catalogue publishes no `bidLimitPriceRate`/`askLimitPriceRate` skip the read.
Price and edge are compared within half a tick, so an on-edge price passes and the next tick does
not. The band can still move in the moment between the read and the replacement.

Why a read, not a computed band: live on 2026-12-02 (team row 68, XRP_USDC), MEXC refused a
replacement at 1.2 with `2003 Exceeded the maximum buying price 1.1515USDC`, which is
`index × (1 + rate)` and the ticker's `maxBidPrice`. Computing it locally needs a fresh, real index,
and every local source fell short: the venue's own socket quotes never exist under a host's shared
public feed (that version checked nothing in the CLI and lost the order), the store's seen-times stay
put while the index is unchanged and date a stale shared seed as new, and MEXC rows substitute last
for a zero index. The read costs one request (about 140 ms through the proxy) per limit amend on a
banded contract. Live after the change: buy 1.2 and sell 0.70 moves were refused after the read
alone and both orders kept resting; an in-band move read, cancelled and replaced.

## Batch refusal fallback

An explicit batch-access refusal can switch ordinary orders to individual
submits only under a non-ambiguous HTTP status. A dispatched batch answered
408, 429 or any status at least 500 is Unknown regardless of a code 511 or
access-denied body. It never resubmits those orders or disables batching for
later commands. Definitive refusals retain the existing one-time paced fallback.

## Broker attribution

Every signed private HTTP request carries `source: TEAL`, matching CCXT's scope.
The header is inserted after signing and is not part of the HMAC input. Public
market requests and WebSocket authentication retain their existing wire format.
The native dispatch adapter and the SDK's hosted HTTP capture formatter both
apply attribution, including single and batch creates, attached TP/SL, plan
orders and position TP/SL. The declared native-header policy protects `source`
from callback overrides.
Native protection for this broker header compiles only with the `mexc` feature;
unrelated families retain their prior compiled construction metadata.

This crate implements perpetual futures. MEXC's broker protocol uses the same
header and broker ID for spot and futures; this change adds no spot adapter.
LOCAL and resident DELEGATED providers use the same LocalSigner recipe, while
COSIGNED completes that recipe through the existing external signing path.
MEXC DELEGATED eligibility follows the same hosted support as COSIGNED. The
single runtime `DELEGATED` flag controls availability; `DELEGATED_BYBIT` is only
its compatibility alias. No MEXC-specific DELEGATED opt-in is required.

Sources:

- [MEXC broker FAQ, Technical Integration](https://www.mexc.com/api-docs/broker/broker-faq#step-3-technical-integration)
- [MEXC futures signature rules](https://www.mexc.com/api-docs/futures/integration-guide#request-format)
- [MEXC spot signature rules](https://www.mexc.com/api-docs/spot-v3/introduction#signature)
- [CCXT pinned MEXC spot signing, lines 6434–6439](https://github.com/ccxt/ccxt/blob/e27b747210ba4f7505de3c0b0e29dc820a96ada4/ts/src/mexc.ts#L6434-L6439)
- [CCXT pinned MEXC futures signing, lines 6472–6480](https://github.com/ccxt/ccxt/blob/e27b747210ba4f7505de3c0b0e29dc820a96ada4/ts/src/mexc.ts#L6472-L6480)

## Stop-entry brackets (AGT-115)

Stop and take-profit bodies (sized plan or whole-position stop) carry only their own
trigger, so attached legs were dropped. `place_steps` now refuses the whole command before
any write with the engine's shared `stop_entry_legs_refusal` copy.
