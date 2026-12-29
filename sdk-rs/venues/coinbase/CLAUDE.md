# Coinbase

`spotOnly` selects Coinbase Spot; the default private account discovers its
portfolio type and can select INTX, CFM or Spot. Public-only non-spot accounts
read the drb USDC perpetual catalogue and public stream.

DRB candle history bounds implicit and future-clamped ends with synchronized
protocol UTC, rounded down to whole milliseconds. Scheduling time can stop
during suspend and remains reserved for deadlines and pacing. Explicit range

## Advanced Trade ambiguous writes

Released Advanced Trade creates, edits and cancellations answered with HTTP
408, 429 or 5xx remain `Unknown`, including ordinary and protective orders.
Native `RESOURCE_EXHAUSTED` / `rate_limit_exceeded` codes also remain unknown;
only native code fields count, not message substrings. Status uncertainty takes
precedence over native refusal text. Preserve confirmed siblings in batch cancels.

Unknown writes say to check open orders before trying again, retain placement reconciliation state
and never resend automatically. Genuine documented refusals remain `Rejected`.
Account settings and protective amendments are unsupported before dispatch and
remain `NotSent`; they have no HTTP failure matrix.

Native codes: [Coinbase error messages](https://docs.cdp.coinbase.com/coinbase-app/api-architecture/error-messages).
Fixtures: `tests/trading.rs` (`advanced_*`); no live credentials are needed.

DRB candle history rounds an implicit or host-clamped end time down to whole
milliseconds, since the SDK scheduling clock can be fractional. Explicit range
inputs still require whole milliseconds. A valid summary or stream ticker can
restore a catalogue market omitted or malformed in the initial ticker seed;
other venues retain the shared store's seed policy.

DRB auth invalidation fences both accepted and issued authentication starts.
Replies from an exchange begun before invalidation cannot restore its token.
Fresh exchanges need a strictly later start timestamp, including when the host
clock has not advanced. JWT creation records issued starts without changing the
public auth API signatures; cached tokens retain their zeroizing lifetime.

## INTX startup migration message

When a positively identified INTX bootstrap read is unavailable (HTTP 404, 408,
410 or 5xx, or a transport failure/timeout), emit one error and terminal
`StartupFailed` with kind `unsupported` and this exact text:

> Coinbase International moved to Coinbase's new derivatives API; an update is coming.

This covers initial International instruments, an INTX portfolio probe,
INTX product discovery and initial INTX balance/orders/positions reconciliation.
Streamed JSON errors and HTML gateway responses follow the same path. A failure
before the portfolio type is known does not establish INTX. Authentication
errors, rate limits, malformed successful responses, Spot/CFM and refreshes
after startup keep their existing handling. A complete, usable International
instrument array remains accepted even with an error HTTP status. Deferred
catalogue commands still settle through the existing read-failure path. The
migration message does not deactivate credentials. Public drb discovery and
refresh failures retain their bounded retry handling and never emit this legacy
INTX migration message.

Authenticated drb startup suppresses this legacy notice before the terminal latch.
Private rows use the native symbols from the drb public catalogue.

Deterministic coverage: internal `tests/support/legacy_intx_moved.rs`,
`tests/support/private_drb.rs`, and `tests/startup_resilience.rs`.
No live credentials or private requests are needed.

## Provider JWT custody

Registry/SDK construction uses `Coinbase::with_signing`; only public JWT bindings
and opaque references reach the venue. Advanced Trade private REST and both
private subscription frames sign at dispatch. DRB HTTP and WebSocket logins use
the same provider for fresh CDP JWTs, bound to the exact channel and RPC ID.
Bearer requests keep the primary egress granted by that SessionAuth selection,
including when a separate read key is configured. Raw `Coinbase::new` remains
the local compatibility API.
Hosted RemoteSigner sends canonical `coinbase-jws` bytes; PayloadSigner is REST
only and cannot authenticate a private socket. Pre-dispatch signing refusal
uses `trading_unsent`, preserving NotSent rather than transport-loss Unknown.
Definite NotSent releases only the reservation acquired by that attempt; it
must neither clear nor restart reconciliation for an older Unknown placement.
DRB mutations also reserve their logical recovery key until native read-back;
a second pending or uncertain mutation cannot replace that reservation.
A standalone DRB stop or take-profit takes `sl_trigger_type`/`tp_trigger_type`, then
`trigger_type`, then last. The Advanced Trade path (US futures, spot) refuses a named leg source.
Protective ACKs and recovery reads must match the requested trigger and basis.
Bracket ACKs and recovery must also echo the requested fill condition. Missing,
malformed or different conditions retain Unknown and its instrument fence;
neither ACK nor read-back may resend the original write.
Linked native identities survive omitted fields and snapshot readmission;
ordinary amendments refuse them. Linkage capacity exhaustion refuses edits
without evicting protection markers. Malformed events publish neither rows nor
linkage markers.
Queued DRB placements and amendments recheck instrument uncertainty at dispatch;
queued amendments also recheck current linked/protective identity after auth.
Account, ACK and recovery codecs share native order-type normalization: an
internal limit with documented original market metadata retains market intent.
Leverage reads share one decoder; the optional null custom value uses the
explicit native maximum, while malformed values keep uncertainty.
The caller contract, algorithm selection and S2/S3 coordination boundary are in
`docs/plans/callers/coinbase-hosted-signing.md` at the root.

DRB account censuses merge validated post-issue stream changes by native identity,
including terminal orders and zero-position tombstones. Changes are bounded and
owned by that exact read; overflow refuses its snapshot without evicting evidence.
Bearer, reconnect-gap and accepted-write fences still apply. Omitted position
metadata may be refreshed by REST; a zero-size close retires earlier metadata.
Only a census issued after that close may refresh omitted reopened metadata.
Order cache eviction never overrides retained per-read causal floors or the
store's cumulative fills and terminal state. Inherited causal floors are not
exact observed timestamps and cannot prove ordering between REST and streams.
Queued edits retain caller field presence and resolve omitted size/price from the
current ordinary order immediately before dispatch. Placement-label exhaustion
must not prevent cancellations, edits or account reads.
**Placement labels are a recent window, not a lifetime budget.** `Labels` keeps
the newest `MAX_LABELS` and evicts the oldest; it never refuses for capacity.
The lifetime cap it replaced refused every placement after 4096 orders, which
stopped a quoting bot about 90 minutes after each start. Eviction is safe only
because `drb_next` refuses a label with a `recovery` key and `drb_place` refuses
a label on a live store order or still queued unsent (`unsent`, released at send or
when its job ends); keep all three if the window changes. Releasing a
label on a terminal event instead was rejected: an IOC is terminal in its own
ACK, so a host resending that ID would get through, and a missed event leaks.

## Reduce-only and stop scope (TEAL-955)

Advanced Trade has no reduce-only field on create, order reads or the user
feed. A reduce-only or close order gets the client ID prefix `tealstreet-ro-`
(`trading::REDUCE_ONLY_ID_PREFIX`), minted by the engine, or for a reduce-only
order by the SDK's `mintClientOrderId`; every derivative row with that ID reads
`reduce_only`, so it survives stream updates and reloads. Spot rows never do. A
caller ID with the prefix on an order not asking for reduce-only is refused
NotSent. Any other caller ID keeps reduce-only only until its first row update:
a typed ID, and every DELEGATED reduce-only limit or market, which carries the
intent UUID (`order_contract::client_order_id`).
Coinbase does not enforce reduce-only, yet enforced risk (exposure and the loss
walk) now trusts these rows as unable to flip a position. Auto SL's stop is
sized and cannot be amended here, so after a partial reduction (a take profit
filling, a close on Coinbase's own site) Auto SL replaces it with a smaller one,
new stop first (web TEAL-1074, resident TEAL-1103). Until the old one is gone the
stops cover more than the position and can open a reverse position the risk gate
does not count (known TEAL-955 trade-off).
**A replacement names the stop it replaces (`replacesOrderId`, TEAL-1122).** `reduction_capacity` counts every resting
stop, so a full-size stop beside the old one was always refused and a US futures stop could never move. The named order is
left out when it is an `Open` stop of the same symbol and side; every other name, and a size over the position, gets the
normal refusal. The web cancels the old stop once the new one is accepted, the resident once an order list shows it: until
then either one can open a reverse position. **A stored row does not show that an order rests:** `apply_trade_response`
stores one as its placement is accepted. `Store::account_orders_listed_at` is when the last list was asked for whose rows are
all Coinbase's own, and `refresh_uncovered_orders` reads one now (futures and spot accounts; perpetuals have their own path).
It is not a read cover and grants a client nothing. **A row the engine cannot map, such as the trader's own bracket, does not
stop a list from counting**: while it rests it is in every list, and Auto SL would never let a stop go. One the store holds
stays there; one that may be ours (`may_be_ours`) and is not held does stop it, as does a row with no ID. A batch may name only one stop: no cancel fits between two placements, so the second would be refused halfway.
This check is only ours: create has no reduce-only field, and Coinbase's docs name no limit on resting stops. Whether a second stop needs more margin is untested live.
Auto SL stops placed before TEAL-955 keep plain IDs, still read as attached,
and are neither recognised nor consolidated; cancel them by hand.
Every row names its client ID as `parent_id`; a reduce-only stop also carries
`stop_scope: Standalone`, so Auto SL reads it as the position's own stop and the
parent still marks it protective. Coinbase cannot edit a stop: an amend is refused
NotSent, so Auto SL moves one by placing the new stop and cancelling the old. DRB rows report native reduce-only
and take a parent only from `primary_order_id`/`trigger_order_id` (OTO and
triggered children), so a lone DRB stop has none; not yet checked live.

## Fresh positions read (TEAL-1180)

`readPositions` (`src/fresh_read.rs`) answers only from a list requested after the command: `GET /cfm/positions` for US
futures, drb `private/get_positions` for perpetuals (`/intx/positions` was retired on 2026-10-01). A list an order change
overtook is asked again. Coinbase's docs do not say how fresh `/cfm/positions` is after a fill; not yet checked live.
`fresh_positions` is declared at construction, before the portfolio is known, because hosts read capabilities once; only
`spotOnly` has none. US futures take no reduce-only order (`reduce_only_market` false), so a close or `nuke` from an
out-of-date list reads first and is not sent when the read fails. Stops do not wait for it.
An `/cfm/positions` read with a row that did not map shows the rows that did, but never calls
`reconcile_positions`, so the list stays out of date and the next close reads again. A read an account
change overtook is dropped whole. A position on no listed market does not hold the list back, unless the
store still has an old row for it.

## Order units (TEAL-1113)

Only CFM futures are ordered in contracts and publish their contract size. drb, INTX and spot amounts
are coin, so they publish `contract_size` 1; drb's own `contract_size` is the lot (`precision.amount`).
