# DELEGATED retention

Hosted-supported DELEGATED accounts retain their protected provider for up to
48 hours after their last admitted client disconnects. The session resume ID still has its normal 60-second
grace. Within it, the socket that resumed the id may claim the parked label with a
`resume` init (DESIGN.md, Sessions and resume); the key stays memory-only and is never
re-sent. After that grace a client uses a fresh verified handover to join the same
running account. Pending or refused handovers do not renew retention.

Any admitted client cancels the account's outstanding retention deadline. When
the final client disconnects again, a new 48-hour interval begins. Another user,
another account incarnation, and an expired resume ID cannot renew that interval.
Settings successors sharing that provider renew only at successful publication;
superseded or refused builds leave the original signing deadline intact.

Expiry stops the account's algos and records `no client for 48 h`, with disposal
kind `no_client_48h`. The existing retained stop-notice path tells the next
admitted client. The resident signing material is erased at disposal, including
when engine or host references remain. A page `dispose` (removal, disabling, or a
device switching that account to LOCAL or COSIGNED) and a ping orphan detach only
that holder (AGT-79). While a live holder of another client registration that
requested DELEGATED remains, the account, its algos and the resident signer keep
running untouched. Otherwise the dispose stops the account and erases the key
immediately. COSIGNED tabs attached to the resident, parked holders and the
leaving registration's own stale sockets never keep it. Dispose requires this
socket's admitted label; a retained account must first be rejoined through
normal proof or valid resume. An unadmitted dispose cancels local pending work
and receives a typed refusal. Expiry, signer failure,
lease fence, drain, settings rebuild and `Registry::dispose` still stop every
holder. LOCAL and COSIGNED accounts retain their existing lifecycle.

A poisoned resident lock is recovered only to discard its provider and erase
the protected material. It remains unavailable for signing or admission;
revocation and owner drop still erase it while other provider references remain.

Restart loses the resident copy. The router can deliver the authenticated
interruption marker with reason `waiting-for-key` through the existing upgrade
header. A DELEGATED init receives `waiting for your key` even before another
handover is admitted. Replies use that init's current `instanceId`; clients
without one retain the existing envelope format. Restored TWAPs use the existing
interruption pause and explicit-resume guard. No key, algo state, or deadline is
persisted by this module, and chases are never automatically restored.
Unheard algo outcomes are in memory too: a restart, drain or lease move loses
the replay a suspended device would have got, and it reads its chase as lost.

An explicit Cosigned choice (`releaseDelegated`) erases the key and bars the account
from DELEGATED for this same 48-hour window (an account built COSIGNED keeps its algos:
it returns to its browser signer in place, AGT-383). **That bar is memory-only and does not
survive a restart or a move to another box.** After either, the box has neither the
key nor the bar, so it asks for the key again: a device still set to Delegated that
missed its `mode_released` notice (parked, backgrounded or offline at the release)
can hand the key over on its next connect, reverting the Cosigned choice without a
user action. A device whose saved choice is Cosigned never offers Delegated, since
its init asks for Cosigned. Persisting the bar is out of scope (lead decision,
2026-11-28).

Two more cases let such a device hand the key over again on the same box:

- **The bar lapses after 48 hours.** A device that returns later (a phone offline for
  three days) is not refused.
- **A Cosigned choice sets no bar when this box holds no DELEGATED resident for the
  account.** That covers no account at all, a COSIGNED one, or one stopped earlier by
  a signer failure, proxy-token expiry or a settings rebuild that erased the key.
  There is no key to release, so there is nothing to bar.

The TWAP ids a release stopped (those listed when it ran, plus any its `Dispose` stops)
are kept, each for 48 hours from the release that stopped it; a client's saved copy of
one is answered `twap:complete` instead of being restored. The record is bounded (64
ids per account, the soonest to lapse dropped first; 4096 accounts per box; ids over
128 bytes are not kept), and whatever it drops restores like any saved copy. Like the bar, this record is memory-only: a box restart or a
user move to another box loses it, and so does the 48 h lapse. After any of those a
device's saved copy of a released TWAP restores as running, unless a router
interruption marker happens to cover that id, which restores it paused.

Retained running or paused jobs continue to refuse idle release after the session
resume grace ends. Drain and router-lease fences remain authoritative throughout
retention.

## Proxy-authority limit

For a retained account whose resolved transport needs the socket-issued proxy
authority, that token is not renewed or extended by retention. On its expiry the
actor stops terminally and the key is erased immediately, with recorded reason
`proxy-token-expired`. Expired/missing authority cannot silently fall back to a
direct route. Direct accounts keep the independent 48-hour clock. An admitted
reconnect cancels the old timer and supplies its own checked token; a later
final disconnect starts a fresh interval under that authority.

**Decided (Sam, 2026-11-20, AGT-37):** there is no issuer-backed retained-token
renewal. The earlier stop at proxy-token expiry is the permanent contract, so a
proxied account has no full-48-hour availability promise. Expiry stops algos and
erases the key; it never cancels resting orders or closes positions.

## Host notification lane

`src/host_notify.rs` posts DELEGATED lifecycle and trading events to the
gateway (`POST ${TEALSTREET_HOST_NOTIFY_URL}`), which pushes them to the user's
devices. The wire contract is shared with the gateway and clients (Linear
AGT-37). Startup environment:

| Variable | Meaning |
|---|---|
| `TEALSTREET_HOST_NOTIFY_URL` | Gateway ingest URL (production `https://news.tealstreet.io/internal/host-notifications`). Unset: the lane is off, nothing is queued and no warning timer is armed. `https` only; `http` only for loopback. |
| `TEALSTREET_HOST_NOTIFY_TOKEN` | Bearer secret, required when the URL is set. Never logged; the header is marked sensitive. |
| `TEALSTREET_BOX` | Sent as `X-Tealstreet-Box`; `TEALSTREET_ROUTER_BOX_ID` is the fallback. One of them is required when the URL is set. |

Delivery uses its own HTTP client (never venue egress), a 5-second timeout and
a bounded in-memory outbox of 1000, with at most 200 queued per user and
aggregate drop counts. At either cap, only that user's oldest `fill`, then own
oldest other low-priority notice (`orderRejected`), can be evicted.
`delegated.shutdown`, `delegated.shutdownWarning` and `algoStopped` are never
evicted for low-priority notices; incoming priority can replace own oldest
priority when necessary. Within the user cap, priority notices can replace
another user's fill or other low-priority notice at total capacity, including
when a failed batch returns. Fills never evict another user's queued notices.
Sizing and request budgets are in `DESIGN.md`.
Batches carry at most 50. Network failures and non-2xx statuses retry the same
batch in order with backoff from 1 second, doubling to a 10-minute cap; the
gateway dedupes the at-least-once delivery on `id`. 400/413/422 drop the batch
(logged), since a resend cannot succeed. Nothing is persisted; a restart loses
the queue.

**v1 events (TEAL-984).** Kinds v0 has no spelling for, today the resident Auto SL's
`risk.autoStop.failed`, go as `tealstreet_events` `AccountEventV1` envelopes
(`host_notify::account_event`) to the hub's v1 ingest, `POST /internal/events` on the
same host, bearer and `X-Tealstreet-Box` (REALTIME_EVENTS_v1 §7), as
`{"v":1,"events":[...]}`. They sit in their own queue with the same caps, and
`risk.autoStop.failed` ranks with the priority kinds. Each lane has its own delivery
task and backoff, so a v1 route that keeps failing (503 when the hub has no router
mapping for this box, a timeout) never delays a fill or a shutdown notice; a drain's
flush cuts each lane's backoff once and waits for both within its bound. A 404 on the
v1 route (a hub build without that ingest) drops the batch, logged with that cause,
since resending cannot land until the hub is redeployed; 503s and network failures
retry and are bounded by the caps, whose drops are logged per lane. Each event is
checked by the events crate's `validate` before it is queued. Until Phase 3 an envelope carries no `stream`, and its id's natural key is
the box's boot id and a per-boot counter. The hub answers 200 with per-envelope
refusals (`invalid`, `unsupportedKind`, `notOwner`), which are logged by reason and
never retried.

`id` is `sha256(user \0 accountDigest \0 kind \0 naturalKey)`. `accountDigest`
is a domain-separated hash of the owner, venue and registry name (the identity
digest or the label), so a label never leaves the box. Every field is typed or
shape-checked; keys, API key ids, tokens, order ids, client order ids, prices,
sizes, balances, PnL, labels and venue text cannot serialize. `clientPresent`
is true while any live admitted holder holds the account; the gateway skips
pushes then.

Retention emits for DELEGATED residents only:

- `delegated.shutdownWarning` at `deadline - 1 h`, by the same task that owns the
  retention deadline, so cancelling retention also cancels the warning. It
  rechecks the account incarnation, timer generation and live holders first.
  An interval shorter than one hour (a nearly expired proxy token) has none.
- `delegated.shutdown` on expiry with cause `noClient48h` or `proxyTokenExpired`.
- `delegated.shutdown` with cause `serverRestart` for each DELEGATED resident
  stopped by drain/SIGTERM. The gateway treats it as a diagnostic: it logs it
  and never stores, pushes or replays it (Sam, 2026-11-21: notifications to end
  users are not telemetry; never push server-lifecycle events that are not
  user-specific). An ordinary roll waits for the user's chases and TWAPs, so it
  stops only idle residents; what a drain cuts short is reported per algo below.
  The drain waits for delivery beside the engine shutdown, bounded to 3 seconds
  in all: first for each algo host to queue its `algoStopped` notices, then for
  the outbox to empty.

The algo host (`src/algo_notify.rs`) emits, for DELEGATED residents only and
never from a snapshot or a rejoin replay:

- `fill`: live fills from flush frames, aggregated per order until 2 seconds
  pass without another fill. `filled` only when the order's own record (its
  current row, or the row right after its last fill) shows `filled` reaching
  `amount`; fill amounts are never compared with the order, since lot venues
  use different units. Anything unproven is `partiallyFilled`, including an
  IOC or capped market order whose remainder was cancelled in the fill's own
  batch, and a full fill whose row the venue removed in that batch. It collapses per order through an
  opaque hash; order ids, prices and sizes stay on the box.
  **Each fill lists its push tokens (TEAL-160).** `fillTokens` holds one
  `host_notify::fill_push_token` per fill the debounced notification covers, in
  order, at most `MAX_FILL_TOKENS` (16; a longer burst sends none). A burst
  holding a fill without its own execution id (none, or the order id) sends
  none either: equal partials of one order would share a token. A token is the first 16 bytes of a domain-separated SHA-256
  (`fill-push/v2`) of the Auth0 subject, the init's exchange and account names
  (order and execution ids repeat across venues and accounts: Binance spot client
  ids and USD-M order ids) and the fill exactly as its flush frame carries it
  (symbol, order id, event id, side, f64 price and amount bits), so the user's phone
  derives the same token from the fill it decoded and hides the push only when
  it already toasted every one of them. Ids never leave the box.
  **Each fill carries a placement claim (AGT-196).** Two Tealstreet users can
  connect the same venue account; each gets its own resident and both private
  streams carry every fill on it. The box reports every fill, as before, plus
  `fillKey` and `placedHere`. `fillKey` is a domain-separated hash of the
  venue account, venue, symbol and the venue's own order id: the same on every
  resident of that venue account and on no other, so per-symbol order ids
  (Binance USDⓈ-M) cannot collide across unrelated accounts. Binance spot and
  portfolio margin, and GRVT, key orders by a reusable client id, so there the key uses
  the native id their fill frames carry (`Notice::OrderNativeId`): two orders
  reusing `desk` never share a key. The venue account (`accounts::identity::venue_account`) hashes the
  venue, network, Bybit site, subaccount, vault and API key, never the
  Tealstreet user; a second API key on the same venue account is another
  digest, so its fills stay unclaimed there. No id or key leaves the box. A key the venue-account hash cannot read
  falls back to that login's own account and logs `cause=unreadable_key`, so
  its fills fail open. `placedHere` is true when the native host's per-actor
  ledger (`safe_cex_native::own_placements`: engine-generated dispatch receipts
  and completion ids of this actor's placements, proven legs of a failed batch,
  and amends only of orders it already holds; never a caller-chosen client id,
  only the native id a proven placement's ack names) names exactly the order id, or the row's client order id or
  parent, on the fill's symbol. A triggered child is linked at fill time from
  the venue's frame (`Notice::OrderTriggered`), so it is claimed even when it
  filled before any row was stored: OKX by `algoId` or `algoClOrdId`; Binance
  USDⓈ-M and COIN-M by `ALGO_UPDATE.ai`; BloFin by `algoId`/`tpslId`, unverified live.
  False means "not known here", never "someone else's": the ledger is
  memory-only (4096 newest identities, each for 24 hours), so orders from
  before a box roll, older resting orders, the venue UI, bots, liquidations and
  ADL are all unclaimed, as are Binance portfolio-margin triggered
  children and Bybit/BingX attached TP/SL, which carry no link. The gateway
  withholds a fill only when ANOTHER user's resident claimed the same key;
  unclaimed fills reach every login on the account exactly as before.
- `orderRejected`: a chase or TWAP placement the venue refused outright
  (`Outcome::Rejected`). Client writes, exec and nuke legs use the untapped
  port and never emit; unknown and not-sent outcomes never emit. At most one
  per algo, symbol and side per 60 seconds, so a retrying chase pages once.
  A chase placement on a market whose live chases are all TWAP slices reports
  `algo: "twap"`.
- `algoStopped`: a chase end whose recorded reason is not an explicit client
  stop (`User cancelled`, kept order, `chaser:terminateAll`, nuke), or a TWAP
  leaving the state map without a client `twap:stop`/`twap:cleanup` or nuke.
  Reasons are compared before any `; ...` retried-cancel suffix the chaser adds.
  `Completed`/length-condition chase ends and TWAPs without a slice-failure or
  shortfall report are `finished`/`algoFinished`; the rest `stopped`/`algoError`.
  TWAP slice chases report through their TWAP. Exec has no `algoStopped`: it
  is a one-shot client command answered on its own socket.
- `algoStopped` with `verb: stopped`, `cause: serverRestart` for each chase and
  TWAP a box stop cuts short: a drain or SIGTERM (`roll.sh --now`,
  `POST /admin/drain?now=1`, a host shutdown) or a forced user drain
  (`/admin/user-drain/force`, `exchange-roll --on-cap force`). Chases are never
  restored, so an absent user would otherwise never hear (AGT-119). One per
  algo, sent as the host receives the stop and before it settles; chases
  already stopping, TWAP slices, paused TWAPs and TWAPs with a client stop in
  flight are not reported. A chase's stop uses the chase's ordinary end `id`,
  so the gateway keeps at most one per chase. A TWAP is restored paused under
  its id and can still end for real later, so its stop gets an `id` of its own,
  minted once per stop (retries still dedupe), and shares only the collapse key
  with that end. The host reads the account's DELEGATED state through a weak
  signer, so a forced user drain holds each account until its host has queued
  these, bounded to 3 seconds.

Other stops caused by account disposal emit no `algoStopped`: the host's own
chase ends and TWAP removals during disposal are not ordinary ends. Retention
expiry is covered by `delegated.shutdown`; router-lease fences and revocation
disposals send neither notification (a server-lost notice from the router is
deferred). Fills still waiting out the debounce are sent when the algo host
shuts down or is fenced.

The lane adds no timing, admission, custody, signing or key lifecycle behavior
beyond the warning timer, and never cancels resting orders.

## Protecting retained residents during movement

The TEAL-659 prerequisite guards optional movement before any latch is installed:
`/proof/user-idle-release` with `purpose:"return-home"`, and
`/admin/user-drain/start` with `protectResidents:true`, refuse
`delegated-resident` while the user holds an unexpired retained provider.
The check serializes with dispatch and socket admission under `User::state`.
A refusal changes neither retention nor signing authority. Expired providers and
another user's residents do not block it. Missing purpose or `purpose:"recovery"`
keeps custody recovery available; an operator start without `protectResidents`
keeps its current behavior. No box-to-box key transfer is implemented here.
