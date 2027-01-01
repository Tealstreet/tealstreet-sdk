# Paradex perpetuals

The sans-I/O venue names the real production/testnet REST and WebSocket URLs.
Use the SDK's resolved Tealstreet transport in JavaScript, or pass its serialized
routing plan and proxy-token callback to the native host. Paradex proxy requests
carry `Tealstreet-Authorization` separately from the venue's `Authorization`
JWT. The current routing table declares no Paradex WebSocket relay override.

WebSockets require SBE schema 1, version 2. Public and private sockets share an
upstream URL but have separate channel roles, authentication and recovery.
Hosts must support the explicit binary transport path; no JSON-only fallback
is available from the current upstream service.

Private mode supports local StarkNet subkeys and the SDK's Ethereum-key account
derivation. It needs the Paradex account/subkey addresses and system configuration
for the selected environment. Payload signing uses host signature actions for
JWT, placements and amendments; each write waits for its correlated signature.
Public-only mode needs no credentials. The SDK registration is opt-in; its shared
default loader initializes generated WASM assets for the current realm. Default
runtime retirement remains a separate landing phase.

Orders support limits, market orders, capped market IOC limits, conditional and
bracket orders, native amendments, and per-market cross leverage. Fixed cross
margin and one-way mode requests complete without a write; isolated/hedged mode
requests reject. Failed or ambiguous writes are never automatically replayed.
HTTP 429, 408, and 5xx after dispatch explicitly report an unknown outcome and
ask the caller to Check Open Orders. Native refusal text on these responses is
diagnostic evidence only and cannot authorize a protective put-back.
A stop cancelled while the order replacing it, or putting it back, is still
unanswered is followed: that order is cancelled as soon as its id is known, and
the amend fails saying so (TEAL-866).
Transport loss and unusable write acknowledgements carry the same warning before
aggregation, while preserving the original diagnostic separately.
Joined failures retain the first uncertain leg's structured diagnostics and
classification alongside the public messages from every failed leg.
Serial placement entries continue after a definite refusal, preserving accepted
IDs and reporting failed client identities at Error level. A failed native batch
stops remaining placement dispatch and fails the command, retaining accepted IDs
in the failure's partial outcome. Refused entries skip their attached children;
a refused TP skips its SL, while the next independent entry can still be sent.

Paradex has no bracket, parent or OCO field: attached legs are separate reduce-only
orders, and an account with no position refuses them with
`REDUCE_ONLY_WILL_INCREASE`. A limit that may rest (GTC, unset or post-only) with a
stop-loss or take-profit is therefore refused whole, unsent, by the engine through
`refusesRestingEntryLegs` (TEAL-1181). Market, IOC and FOK entries still carry legs.

An Unknown placement halts all remaining writes for that action, the approved
stop-after-UNKNOWN parity exception. Its failure includes
"We couldn’t confirm this change. Check your open orders before trying again.", accepted IDs and uncertain placements.
A placement answer (`NEW`) only says the request arrived. The account stream then
sends one decision per order, usually within 0.2 s: `OPEN`, `UNTRIGGERED`, a fill, or
`CLOSED` with a reason such as `NOT_ENOUGH_MARGIN` or `INVALID_TPSL_TRIGGER_PRICE`.
Those become `order.accepted` and `order.rejected`, each naming its order; a `NEW`
row reports neither. Stops attached to an entry are decided the same way, and a stop
on a resting limit entry is refused (`REDUCE_ONLY_WILL_INCREASE`) while no position exists.
That reason, on an order none of which filled, is told in the engine's reduce-only sentence
with the cancel reason `largerThanPosition` (TEAL-1379).
The error-level notice is the trader's message. When Paradex refuses a stop that a move placed, the
move's own failure tells the trader, with the reason, so that `order.rejected` is a warning: it
still names its order, but is only logged. The account keeps that refusal until the move finishes, and it
beats a lost answer, a failed read or a read that still shows the stop open.
The `order.outcome_unknown` event uses the static engine seal hook and the same
closed projection for native-decoded failures. Its only fields are a bounded
`paradex.<command>` label, literal `unknown` outcome, decimal request ID, placed
IDs, unknown indices and optional HTTP status (100–599). Both comma-separated
lists cap at 16 entries; whole entries also stay within the engine's byte cap.
Only 1–32 digit placed IDs and indices 0–65535 enter telemetry. Other identities
remain in the caller's error; URLs, client labels and signed payloads never enter
the event. Legacy trading dispatch is unchanged. No uncertain write is replayed.
Native cancellations and failed cancellation proofs use this same diagnostic.
Multi-operation cancellation commands report only their first Unknown, retaining
that physical request's correlation while attempting every remaining cancel.
Proof failures identify the latest physical proof read, or the preceding cancel
when no proof read was sent; transport failures omit status.
A cancel answered `ORDER_ID_NOT_FOUND`, or `ALREADY_CLOSED` in a pair, does not say whether the
order filled, so it ends as the order's own closed row says (TEAL-1262, "A cancel that finds its order already gone" in `sdk-rs/README.md`). `GET /orders/{id}` answers open orders only, so the row comes from
`/orders-history?status=CLOSED`, by market and client ID, newest 100. A `cancel_reason` with some
size left is a cancel; no reason and nothing left is a fill; anything else stays Unknown.
Leverage requests carry a JSON integer.
After an amendment, another amendment requires coherent native order evidence;
an old replica response cannot restore the previous signed price, size or trigger.
A stop cancelled and placed anew (see below) is a new order, so it carries the amended total
less the fills, and a refused replacement puts the old stop back for what was unfilled
(TEAL-866). A fill that lands during the cancel leaves its proof unconfirmed: nothing is
placed and the error says to check open orders.

Stop losses are placed as `STOP_LOSS_MARKET` and take profits as `TAKE_PROFIT_MARKET`,
alone or in a bracket, always reduce-only. Both are edited in place with
`PUT /orders/{id}`. Paradex refuses that for `STOP_MARKET` and `STOP_LIMIT`
(`ORDER_IS_NOT_OPEN`), so those (older stops, or stops placed
elsewhere) are cancelled and placed anew, a stop loss as `STOP_LOSS_MARKET`. An accepted edit is not
proof: Paradex answers 200 with the new trigger even when it then drops the edit, for a
trigger past the market or a size above the position, and it reports no reason. The order
is therefore re-read, up to three times. A row still at its old version is a refusal with
the old stop open, and anything unproven is Unknown and never resent. That refusal is a
read-back verdict, not an answer from Paradex.

Checked live 2026-12-24: for a dropped edit `orders.ALL` sends the old row again within about
30 ms, and that row and every read keep the old `last_updated_at`. The dropped trigger never
showed on the stream. An applied edit sends one row with the new trigger and a newer
`last_updated_at`. If the stream did show the edit but the reads keep the old version, the
outcome is Unknown and the row goes back to what the reads show.

Paradex accepts a stop or take profit whose trigger is already past the market, then closes
it with `INVALID_TPSL_TRIGGER_PRICE`; that is reported as an `order.rejected` notice.
`STOP_MARKET` would instead rest and trigger from the other side.

So a stop placed after a cancel is not taken as resting on its answer. The replacement, and the
old stop when it is put back, is read back by id, and only a second read about a second later
settles it. A replacement Paradex closed itself is a refusal: the old stop is put back, or the
user is told there is no stop. One that cannot be read is Unknown and nothing more is placed.
Before the cancel, a stop larger than the known position is refused and the old one kept,
since Paradex closes such an order (`REDUCE_ONLY_WILL_INCREASE`) and would close the put-back too.

The old stop is also put back when, once its cancel is proven, the price has reached the new
trigger or is no longer fresh, or the replacement fails before it is sent. A `STOP_MARKET` goes back
as `STOP_LOSS_MARKET`: if the price has passed the old trigger too, Paradex refuses that kind and
the user is told there is no stop, while the old kind would rest and fire from the other side. A
stop entry (`STOP_LIMIT`) goes back only if fresh prices show its old trigger still ahead. A fill
during the cancel, or a cancel that is not proven, puts nothing back: the size left is unknown.

`docs/plans/RUST_PARADEX.md` records phase reviews and replay gates. The harness
verifies emitted authentication/order signatures independently and replays
recorded public binary frames without replacing market data.
Malformed public SBE frames log and drop without closing the socket or clearing
books. Valid sequence gaps still resubscribe only the affected book, and malformed
traffic does not refresh the silence watchdog.

Public market discovery retries until it recovers, with jittered exponential
backoff capped at 30 seconds. After two failed attempts, its one-time Error
includes the latest cause and bounded `firstCause`/`cause` fields, distinguishing
transport refusals, HTTP status failures and unusable lists. Response bodies are
not copied into that diagnostic. Valid perpetual rows can load despite malformed
peers; an empty or rejected catalogue keeps any last-good markets and retries.
