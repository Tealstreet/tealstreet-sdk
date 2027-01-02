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

## An account with nothing to do falls asleep (TEAL-1581)

With `TEALSTREET_DELEGATED_SLEEP=1` an account nobody is connected to ends after ten minutes without a
job, long before the 48 hours: its engine and sockets end and its key is erased. It ends with disposal
kind `asleep` and in silence, since nothing of the user's ended: no event, no stop notice, no
`waiting for your key`, and the 48-hour bar after an explicit Cosigned choice stays as it was. The next
client hands the key over as on any first connect. Off (the default), `/health` only counts.

These jobs keep it awake (`accounts/sleep.rs`, `Registry::jobs`). **An open position or a resting order is
none**: a stop rests at the exchange, and the server does nothing with it.

| Job in `/health` | What it is                                                                                                                |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `algo`           | A chase, TWAP or grid that runs, is paused or is about to start                                                           |
| `autoStop`       | Auto SL is on, or a stop it placed still rests: only the server cancels one left over                                     |
| `filledPart`     | An open entry whose filled part the server gives its stop (`attachedStopStartsWhenWhole`), or that stop while it rests on |
| `openWrite`      | An order, change or cancel without an answer or with an unknown outcome, or a stop still owed                             |
| `automation`     | The user has a webhook or a price-alert command                                                                           |
| `fillNotice`     | The user gets messages of their fills, and has an open order or position                                                  |
| `unread`         | One of these could not be read, or no client has reported the risk settings                                               |

**Whatever the server does not know counts as a job.** Two answers come from elsewhere:

- **Webhooks and alert commands: the exchange router.** It sets
  `X-Tealstreet-Automations: {"present":bool,"revision":n}` on every upgrade, believed only beside a valid
  Access JWT, and posts `{userId,present,revision}` to `POST /proof/user-automations` when the answer
  changes; the box answers `{accepted:true,revision}` with the newest revision it holds. The highest
  revision wins, and an equal one is taken again. An upgrade without a readable header means yes until
  the next answer. In memory only: after a restart everybody has one until the router has spoken. The
  router's messages are in `tests/data/user-automations.json`; its code and that file change together.
- **Fill messages: the gateway**, by `fills {owner, wanted, leaseMs}` on the event link, for at most 15
  minutes. Without a link, or once the lease has run out, everybody gets them.

The account is looked at every 30 seconds, and the ten minutes start anew with each job and each client.
Right before it ends, the jobs the box itself knows are read again under the guard that admits
automations, and the client check runs under the locks that admit clients. A write of the resident Auto SL is
admitted under those locks too and holds the signer until it has settled, so one that is out keeps the account. So a
client, a dispatched order or such a write comes either wholly before, and keeps the account, or after, and finds none.

**A Live Activity of a position is no job, by decision.** Once the account sleeps, `POST /proof/live-activity/position`
answers `unavailable` for it, as for any account that is not here. The gateway then shows the price alone at its next
read, without size or PnL, so the card never keeps an old one; they come back once the user opens the app. The position
and its orders at the exchange are not touched.

`Registry::end_retained` ends an unattended account for any given reason. Whoever calls it for an account
that may have work must first let that work settle; a new reason belongs in a caller, never in `jobs`.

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

DELEGATED lifecycle and trading events reach the gateway, which pushes them to
the user's devices, only as REALTIME_EVENTS_v1 transitions on the event link
(`src/event_link.rs`, TEAL-655): the v0 HTTP lane (`POST
${TEALSTREET_HOST_NOTIFY_URL}`) is no longer used. `src/host_notify.rs` holds
the account scope, ids and drafts; `event_link::Outbox` queues them. The link
rides on the same startup environment:

| Variable                       | Meaning                                                                                                                                                                          |
| ------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `TEALSTREET_HOST_NOTIFY_URL`   | Names the gateway host the link dials (`wss://<host>/internal/events`). Unset: no link, nothing is queued and no warning timer is armed. `https` only; `http` only for loopback. |
| `TEALSTREET_HOST_NOTIFY_TOKEN` | Bearer secret, required when the URL is set. Never logged; the header is marked sensitive.                                                                                       |
| `TEALSTREET_BOX`               | Sent as `X-Tealstreet-Box`; `TEALSTREET_ROUTER_BOX_ID` is the fallback. One of them is required when the URL is set.                                                             |
| `TEALSTREET_EVENT_LINK_URL`    | Optional override of the link URL on the same host, or `off`, which turns transitions off too.                                                                                   |

The outbox is in memory and bounded: 1000 transitions, at most 200 per user.
At either cap a user's oldest live-only event goes first, then fill, then other
stored kind; `delegated.shutdown`, `delegated.shutdownWarning` and `algo.stopped`
go last. A live-only arrival never evicts a stored event; with nothing it may
evict, it is dropped. Every transition lost either way is named in its epoch's
`gap`. A transition carries its epoch, `ownerEpoch` and a gapless per-epoch
`seq`, and is sent at once in batches of at most 50, resent on every new link
until the hub acks or refuses its id; refusals are logged by reason. `epoch`
frames (a resident's start, each change of its running jobs, its end) sit
outside the caps, at most a start, the newest list and an end per epoch.
Nothing is persisted; a restart loses the queue, and the hub reads the old
boot's open epochs as ended at the next `hello`.

**Risk events (TEAL-984).** The resident Auto SL's `risk.autoStop.failed`
(`host_notify::risk_event`) goes through the same outbox and goes last at a full cap
too. Its id's natural key is the box's boot id and a per-boot counter. It carries no
`clientPresent` and no collapse key, so one side's failure never replaces another's.

`id` is `sha256(user \0 accountDigest \0 kind \0 naturalKey)`. `accountDigest`
is a domain-separated hash of the owner, venue and registry name (the identity
digest or the label), so a label never leaves the box. Every field is typed or
shape-checked; keys, API key ids, tokens, order ids, client order ids, prices,
sizes, balances, PnL, labels and venue text cannot serialize. `clientPresent`
is true while any live admitted holder holds the account; the gateway skips
pushes then.

Retention emits for DELEGATED residents only:

- `delegated.shutdownWarning` at `deadline - 12 h` and again at `deadline - 1 h`
  (TEAL-1305), each with its own id and the same `deadline`, by the same task that owns the
  retention deadline, so cancelling retention also cancels both warnings. Each
  rechecks the account incarnation, timer generation and live holders first.
  A warning whose moment has passed when the interval starts is skipped: an interval
  under twelve hours has only the last, one under an hour (a nearly expired proxy
  token) has none. The gateway words the time left from `deadline`, so roll it first.
- `delegated.shutdown` on expiry with cause `noClient48h` or `proxyTokenExpired`.
- `delegated.shutdown` with cause `serverRestart` for each DELEGATED resident
  stopped by drain/SIGTERM. The gateway treats it as a diagnostic: it logs it
  and never stores, pushes or replays it (Sam, 2026-11-21: notifications to end
  users are not telemetry; never push server-lifecycle events that are not
  user-specific). An ordinary roll waits for the user's chases and TWAPs and
  pauses their grids, so it stops only idle residents; what a drain cuts short,
  each paused grid included, is reported per algo below.
  The drain waits for delivery beside the engine shutdown, bounded to 3 seconds
  in all: first for each algo host to queue its `algo.stopped` events, then for
  the hub to ack everything the outbox holds.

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
  its fills fail open. A public-only account (no key, no private fills) takes that
  fallback without the warning. `placedHere` is true when the native host's per-actor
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
- `order.rejected` (`reason: venueRejected`): a chase or TWAP placement the venue refused outright
  (`Outcome::Rejected`). Client writes, exec and nuke legs use the untapped
  port and never emit; unknown and not-sent outcomes never emit. At most one
  per algo, symbol and side per 60 seconds, so a retrying chase pages once.
  A chase placement on a market whose live chases are all TWAP slices reports
  `algo: "twap"`.
- `algo.stopped`: a chase end whose recorded reason is not an explicit client
  stop (`User cancelled`, kept order, `chaser:terminateAll`, nuke), or a TWAP
  leaving the state map without a client `twap:stop`/`twap:cleanup` or nuke.
  Reasons are compared before any `; ...` retried-cancel suffix the chaser adds.
  `Completed`/length-condition chase ends and TWAPs without a slice-failure or
  shortfall report have cause `finished`; the rest `error`.
  TWAP slice chases report through their TWAP. Exec has no `algo.stopped`: it
  is a one-shot client command answered on its own socket.
- `algo.stopped` with cause `serverRestart` for each chase and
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
- `algo.stopped` with cause `error` for each listed chase and TWAP when the
  account's algo feed fails (the account runs on), a TWAP's under an id minted
  for that stop, then an emptied `epoch` list (REALTIME_EVENTS_v1 §7).

Other stops caused by account disposal emit no `algo.stopped`: the host's own
chase ends and TWAP removals during disposal are not ordinary ends. Retention
expiry is covered by `delegated.shutdown`. Every end, a router-lease fence and
a signer failure included, sends the epoch's `epoch` end frame after the host's
final flush of fills; a fence's or a signer failure's lists the chases and
TWAPs the host found before it acted, from which the hub derives `hostLost`
(§7's table). A stop site with no algo host sends the end with an empty list;
an AGT-383 in-place return sends its own, empty, since its jobs run on.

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
