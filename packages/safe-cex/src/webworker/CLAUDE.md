# Native frame cutover

`ExchangeWorker` forwards native SCXF frames in every mode and sends native
snapshot bytes to late subscribers. There is no `op: store`, serialized seed,
mutable-store postprocessing, ticker delta side channel or derived payload.
`FrameStore` owns the decoded generated state. UI leverage reads track in-flight
requests outside account state and wait for native SETTINGS frames. Book delivery
does not rewrite ticker values. Engine recovery replaces the frame store and
establishes a new native snapshot baseline. The historical bridge notes below
are superseded wherever they describe the removed mutable store transport.

# CLAUDE.md — safe-cex/src/webworker

The worker that runs an exchange instance off the main thread and
bridges store snapshots back via `postMessage`. Entry point:
`ExchangeWorker`. Receives commands (`init`, `dispose`, `exec`,
`callMethod`, …) via `handlePayload`, owns one `BaseExchange`
instance plus its `DefaultStore`, and pushes throttled store
snapshots to the main thread on every `store.notify()`.

## Worker lifecycle logs

`ExchangeWorker.log` sends the emitter argument array `[JSON text, severity]`,
serializing its level, message and context. Global exception and promise rejection
handlers redact a detached copy of the entire diagnostic packet before delivery
through DedicatedWorker or SharedWorker ports, preserving the error event shape.
A standalone object is coerced to `[object Object]` by existing main-thread log
consumers; `warn` maps to `warning`.

Startup retry explanations are diagnostic copies when cached, so a native read
failure cannot bypass masking in the later retry warning. Deactivation refusal
text uses the same text policy while its status flag remains unchanged.

## Public-data frame rejection messages

Book and candle subscription handlers forward typed rejection observers as
`listenOrderBook:rejected` and `listenOHLCV:rejected`. Each message carries its
`subId`, stream, symbol, candle interval where applicable, and the existing
JSON-safe serialized error; receivers restore the error for the optional third
observer. Rejections fan out to every current subscriber, cancel pending data
throttles, and send no substitute data. Unsubscribe and handler disposal remove
these observers. Registration is visible before calling the source, so a
synchronous unsubscribe or disposal fences data and rejections immediately and
releases the late handle exactly once. Cancelled registrations cannot overwrite
a replacement subscription or trigger a candle repair; a thrown source
registration releases its reservation so callers can retry.
Worker owner/generation fences apply to these messages too.

## History result completeness

Successful `callMethod:done` replies include optional `data.completeness:
{ incomplete: true }` beside `requestId` and `result` when the returned array
has the host marker. Array properties do not survive clone/JSON transports.
The matching BaseExchange receiver restores it before resolving or notifying
result observers; senders and receivers must upgrade together. Never infer a
complete window from missing metadata or attach a notice to another request.

## Nuke flatness proof reads

A frame-fed page closes positions locally, then forwards `readPositions` to the
worker's engine for a fresh `{ skipped, open }` proof, even when its mirrored store
is empty. Keep that RPC in both `WORKER_OPTIONAL_METHODS` and `WORKER_READ_METHODS`:
a failed read cannot confirm flatness and is never an interrupted write.
Unknown or unimplemented RPCs return a serialized `unsupported`/`notSent` error
naming the venue and method; a failed reply without a cause becomes `Error('undefined')`.

## Write timing marks

User-write `callMethod` requests carry optional `data.timing` (write stage
marks, epoch ms), and their `callMethod:done` reply returns the merged marks.
The handler hands them to the exchange with `runWithWriteTiming`; the
main-thread caller emits the one `write.timing` event. See
`docs/plans/callers/rust-write-timing.md`.

## Time synchronization

The browser main thread owns public time polling. It synchronizes once per
tab, then sends the `sync-time` payload with the measured epoch milliseconds
to every local worker; `store.webworker.ts` applies it before exchange routing.
Senders stamp `sentAtMs` (`utils/syncTimePush.ts`) and the receiver ages the
reading by its queue time, since a throttled tab once delivered it 12 s late
(F7T). A negative age counts as 0. A push over 60 s old is dropped once the
worker has a clock; the first one is applied aged, since startup waits on it.
Do not make each exchange worker call the public endpoint: one tab may have
many accounts, and foreground/page-show handling already forces a fresh
main-thread sync after sleep.

The initial worker clock startup waits up to 30 s for that push. The engine
then uses an epoch-shaped monotonic scheduling clock, while later pushes update
protocol timestamps only. Worker startup elapsed telemetry also uses
`performance.now()` at both ends, independent of system/venue clock corrections.

## The `exchangeWorkers` registry is keyed by accountName — single-tenant only

`store.webworker.ts` keeps module-global `exchangeWorkers` /
`anonymousExchangeWorkers` maps keyed by **`accountName`** (and
`exchangeName` for anonymous). `accountName` is captured **once** from
the `init` payload into the handler closure and reused for
`getMyExchangeWorker` / `deleteMyExchangeWorker` / dispose — so the key
is whatever the `init` message carried.

Shared browser attachments capture the worker's `init.sessionKey`. Reusing a
named account requires the same nonblank session key; a mismatched or missing
identity gets a failed startup acknowledgement and warning before receiving a
snapshot or joining the channel. Ports retained after failed startup keep that
channel's session until they detach. Session keys are never logged or echoed.

Each shared port is bound to the exact accepted worker and its own optional
`instanceId`, so another tab's instance ID does not prevent same-session sharing.
Unstamped inbound commands are accepted only on the initial binding. Changing
the session, account, exchange or instance requires a nonempty instance ID never
previously used on that port; subsequent commands must carry that exact ID.
Missing or retired IDs refuse the rebind before disturbing the current worker.
An identical accepted init retains its binding and generation, allowing pending
exchange construction to finish starting its configured integration. Legacy
callers can open a new port instead.
Commands from detached or replaced bindings are dropped. A stale `dispose` may
detach only its own port; it cannot dispose another session's worker. When the
last port changes owner, the previous worker is disposed; other old-owner tabs
keep their worker. Dedicated init generations fence continuations after startup
awaits. Shared startup retains its original worker and requires that worker's
registry entry and a surviving attachment, even if the creating port has moved.
An old init never starts its integration on a new account.

Account names still must be unique in a **multi-tenant host** that runs many
clients through one process. The shared-session fence does not change dedicated
contexts' registry keys: a second same-name init can overwrite the first and
orphan an exchange whose tick continues signing REST.

**Any multi-tenant consumer (e.g. the hosted `exchange-server`) MUST
pass a connection-scoped `accountName` into the `init` payload** (it does:
`${connId}:${accountName}`). Don't "fix" that back to a bare account
name, and don't assume `accountName` is globally unique here. See
`services/exchange-server/CLAUDE.md` → "Multi-tenant invariant".

Each shared worker's outbound proxy captures its original routing key and exact
registry instance. Rebinding its creating port must not redirect a surviving
worker's updates; replacing that registry instance drops its stale output.
Subscription-targeted delivery is restricted to ports attached to that routing key.

Telegram starts once per exact `ExchangeWorker`, including identical same-port
init, additional shared ports and startup retries. A replacement worker can start
its own integration. Startup carries the original worker and init owner across
the await, checking its original registry entry and exact remaining shared-port
attachments before starting Telegram. If the creating port moves to B while Q
still serves A, A's integration starts once on A. Rebound ports do not count as
surviving attachments, and A's token cannot configure B's integration.

## Files

- `ExchangeWorker.ts` — the class.
- `store.webworker.ts` — the dedicated/shared Worker entry that
  instantiates `ExchangeWorker`.
- `StoreWorkerPayload.ts` — the wire-format union of every `op`
  the bridge speaks in either direction.
- `commandExecutor.ts` — the cli-core executor port tealstreet-next still
  registers; the worker no longer calls it (`exec` runs in the Rust algos).
- `handlers/CommandHandler.ts` owns the `exec` wire operation.
- `TelgramWorker.ts` — legacy Telegram worker bridge (filename spelling is
  load-bearing).
- `handlers/` — worker-operation handlers; there is no directory-local
  `CLAUDE.md` and no `commands/` directory.
- `chaserOrder/`, `postProcessors/` — documented subsystems with their own
  `CLAUDE.md` files. The TS chaser runs only for in-process CLI callers
  (cli-core, `apps/cli`), never in the worker.
- `twap/` — the worker's Rust TWAP ownership (`RustTwapOwnership`, its lock,
  restore-refusal and in-flight helpers) and the TS TWAP the CLI still runs.

The main-thread worker fallback is
`apps/web/src/utils/shim/worker/WorkerShim.ts`; it is not part of this
directory.

## `exec` frames are untrusted bridge input

`CommandHandler` must tolerate malformed `exec` payloads. Hosted
exchange-server sessions receive frames from browser workers across reconnects
and version skew, and a missing `payload.data` used to throw while reading
`payload.data.reqId`, surfacing as a process-level unhandled rejection. Treat a
bad command payload as an `exec-log` failure (and a failed `exec-result` for a
`reqId`) instead of throwing, before it reaches the Rust algos.

## Ticker delta packing is browser-worker-only

`_prepareStorePayload` packs `tickerDeltas` against a mutable baseline to
shrink the structured clone across a real `postMessage`. It is gated on
`!options.hostedMode` and must stay that way.

In hosted mode the far side is exchange-server's `VirtualWorkerContext`,
which already does its own per-item partial diff of `tickers` AND throttles
payloads. Stacking the two is unsafe because they have different properties:
a full array is idempotent, so a dropped payload costs nothing, whereas
`_packTickerDeltasSinceBaseline` advances the baseline WHILE packing — so a
delta lost downstream is never re-sent. That froze the browser's ticker while
every WS topic still reported fresh, and BBO hotkeys priced orders ~60-75
points off a live book on 2026-09-14. See
`services/exchange-server/CLAUDE.md` → "Never stack two delta layers".

## Worker → main thread bridge: structured-clone race

`_storeUpdate` runs on every store notify (throttled to 250 ms
trailing). It calls `_prepareStorePayload`, which calls
`_sanitizeForPostMessage(data)`, which **MUST clone every
reference-type field whose value drives an omit/include decision**
— at minimum `updateIds`, `loaded`, and `socketHealth`.

Why this matters. `_sanitizeForPostMessage` returns a payload
where `payload === { ...data }`. The spread is shallow; nested
object refs are shared with the live `store.state`. The
`omitOrders` / `omitPositions` decisions inside
`_prepareStorePayload` are locked in _before_ `_ctx.postMessage`
queues the structured clone. The structured-clone serialization
does not necessarily complete in the same microtask as the
`postMessage` call (browser/Node implementation detail). Between
the omit decision and the clone, another task can mutate the live
store — e.g. an inbound WS `order:update Canceled` fires
`addOrUpdateOrders` synchronously, which bumps
`store.state.updateIds.orders++`. Because `payload.updateIds`
points at the same object, the bump bleeds into the still-pending
payload. The clone snapshots
`updateIds.orders = N+1, orders = undefined` (the omit decision
was final).

The main-thread `exchangeAccountController` receives that payload,
sees `updateIds.orders = N+1`, and **advances its own
`store.updateIds.orders` to N+1 without applying any orders
array**. The _next_ payload (the one that should carry the real
canceled-orders array) gets `payload.orders` deleted by
`pruneUnchangedWorkerStorePayload` (in
`exchangeAccountController.ts`) because
`payload.updateIds.orders === store.updateIds.orders` (both N+1).
The canceled state never lands on the main thread. The UI keeps
showing the order as `open`. Subsequent cancel attempts hit
"Unable to cancel order" because the exchange has already
canceled it.

The defensive clone in `_sanitizeForPostMessage` breaks the shared
reference so a post-decision mutation can no longer mutate the
locked-in payload. **Do not remove it** — and if you add a new
top-level field to `StoreData` whose value influences an
omit/include decision (or whose value is reused on the main side
as a freshness gate), clone that field too.

The arrays themselves (`orders`, `positions`, `displayedPositions`,
`tickers`, `markets`) deliberately stay as live refs at this
stage — the structured clone deep-copies them, so mutations to
_contents_ between prepare and clone are fine (we want the latest
content). It is only the omit-decision fields where the race
matters.

This bug was BitMEX-visible (BitMEX, since retired) because cancel is terminal: BitMEX
sends exactly one WS frame with `ordStatus: 'Canceled'` and no
follow-up. Drop that frame at the bridge and the order is frozen
open on the main thread forever. Other exchanges' order state can
self-heal via subsequent frames overwriting the stale row, which
is why this hid for a long time. The race itself is
exchange-agnostic; the same path handles every exchange's
`addOrUpdateOrders` call.

## Update-id contract (do not break)

`store.state.updateIds.orders` / `.positions` are monotonic
counters bumped by `addOrUpdateOrders`, `addOrUpdatePositionsFull`,
`removeOrders`, `update({ orders })`, `update({ positions })`,
and the other granular mutators in `store.base.ts`. The worker
bridge uses these counters two ways:

1. `_prepareStorePayload._shouldSendUpdateIdBackedSnapshot` — if
   `updateId === _lastSentXxxUpdateId` AND there are no chasers
   needing the orders payload, omit the array to save bandwidth.
2. `pruneUnchangedWorkerStorePayload` on the main side — if the
   incoming `updateIds.X === store.updateIds.X`, delete the
   incoming `X` field (it's redundant by definition).

The contract assumed by (2) is: **any payload that carries
`updateIds.X = N` must also carry the `X` array** (or the
recipient should treat the X array as unchanged from the last
N-bearing payload). The shared-ref race violates that contract by
letting `updateIds.X` advance _without_ the array following. The
fix at `_sanitizeForPostMessage` restores the invariant.

## Market-load subscription buffering telemetry

`handlers/BaseHandler.ts` buffers subscriptions while `exchange.store.markets`
is empty, and applies them whenever markets load, however late. If markets still
have not loaded after 30 s, it keeps the queue and posts an `op: 'error'` payload
with `sendToSentry: true`. A repeat replaces its earlier copy, and the queue keeps
the newest 200; a late apply is logged with its count and wait. This is intentionally still app-neutral: safe-cex does
not import Sentry, it only sends structured data for the web app to sanitize.

The wait-for-markets check is a self-rescheduling `setTimeout`, not
`setInterval`: each 500 ms check runs to completion before the next one is
armed, and `dispose()` clears both the next check and the 30 s drop/report
timer. Do not change this back to an interval; a blocked worker should not build
up overlapping market-load checks.

Repeated timeout reports from the same handler instance are cooldowned for 5
minutes. The subscriptions are still dropped on each 30 s timeout; only the
Sentry/log report is dampened, and the next emitted report carries the number
of suppressed timeout reports. Once markets load and buffered subscriptions
flush, the episode resets and a future outage reports normally. A recreated
worker/handler may report again because it carries new startup context.

That payload carries only bounded, non-user fields: exchange name, handler name,
pending op counts, market loaded/count state, public-data/testnet flags, and
socket-health scalars. Do not add raw account names, symbols, topics, payload
objects, or request bodies here; the web Sentry sanitizer is allowed to index
the resulting `worker_error_family=markets_not_loaded` tag.

## Startup failures are identified by `worker_error_phase`, not by message text

`start()`'s catch posts `sentryTags: { worker_error_phase: 'startup' }`. That is
the only thing that marks it: the string "Error starting exchange" is the LOG
MESSAGE argument, not `error.message`, so the web sanitizer's
`worker_error_family` classifier — which reads `error.message` — cannot see it.
Before the phase tag, only bybit was findable, because
`BybitTradingMarketsRequestError` carries its own `safeCexSentryTags`.

The two tags are orthogonal and both ride: the family says what broke
(`timeout`, `network`, `rate_limit`), the phase says when. Controlled-error tags
spread last and would win a collision, so do not add `worker_error_phase` to any
`safeCexSentryTags`.

This matters because a thrown `start()` is not a cosmetic failure. Every venue
connects its public WebSocket only after a startup REST call resolves, so a
rejection can leave the exchange instance with **no public socket at all** for
its whole life — `publicInitialized` false forever, no
`messageHandlerStats.public` key, and the web watchdog then synthesizes a
`Disconnected` topic and reloads on a loop.

Exactly which rejection costs the socket is per-venue, so check before assuming:
binance awaits BOTH `fetchMarkets()` and `fetchTickers()` before connecting, so
either one loses it; bybit calls `connectAndSubscribe()` INSIDE
`fetchMarkets().then(...)`, so a `fetchTickersWithoutParse` rejection in the same
`Promise.all` still leaves a live public socket.
`auditSocketHealth` cannot rescue it: all of its cases require
`socket.ws?.readyState === OPEN`, and a socket whose `connectAndSubscribe` never
ran has no `ws`.

**The start timeout race rejects into the same catch** (30 s, Rust engine 120 s), so
a timeout is tagged `worker_error_phase: 'startup'` with `worker_error_family:
'timeout'`. That pairing is the point, not conflation. A Rust timeout then starts
over on the same worker (`retryTimedOutStart`, 10/20/40/60 s, then final). The
web controller's `startup_failed` latch stops only its own automatic reloads, not
this; a successful load clears it. Every request after a failed start is answered
`notSent` (`failedWorker`), because the page's own timer is 121 s.

**A Rust start's 120 s count from the last NEW read that finished** (TEAL-119,
`transport/readProgress.ts`), so a slow link that keeps loading keeps its engine. Only a
2xx body read to its end counts, and each read counts once: a poll that repeats, or a
retry signed again, is not progress. All attempts together end at 10 minutes
(`RUST_START_CAP_MS`) in the final error, and no attempt starts without 120 s left. A dead
link therefore gets four attempts and the final error at about 550 s.

Both start messages carry a `code` beside `forceToast`: `start.retrying` on each retry
warning, `start.gave_up` on the final error. The web matches these exact strings.

**The `try` deliberately spans the WHOLE of `start()`, not just
`_exchange.start()`.** Half of startup runs before the exchange exists — the
registry lookup, the dynamic `loader()` chunk fetch, the constructor,
`_initializeProcessorsAndHandlers`, `_setupExchangeEventListeners` — and those
used to reject out of `start()` altogether. The only caller
(`store.webworker.ts`) awaits it without a catch, so a chunk-load failure or an
unknown venue reached the global `unhandledrejection` handler as
`webworker-uncaught` with no phase tag, **and** skipped that caller's
`if (!started)` branch, leaving a half-initialized worker in the map. Every
failure now returns `false` and the caller cleans up. Do not narrow this back.

**A controlled error inside its own report cooldown is suppressed entirely.**
When an error carries BOTH `safeCexSentryReportKey` and
`safeCexSentryReportCooldownMs`, `logError` sets `effectiveSendToSentry = false`
until the cooldown expires — so repeated bybit startup failures compute the
phase tag and never ship it. Counts from this tag are a floor, not a census.

## Other notes

- `dispose()` tears down every chaser owned by the current exchange before it
  disposes the exchange itself. This synchronously detaches listeners and
  removes singleton references, starts best-effort cancellation for live IDs,
  and emits a user-visible warning for each interrupted active chase.
- Both deactivate paths cancel the trailing store throttle and clear handlers,
  independent postprocessors, and exchange-dependent postprocessors. This
  prevents a queued throttle firing from processing a disposed exchange or
  posting an unstamped stale store payload after `deactivate-status`.
- `_throttledStoreUpdate` uses lodash `throttle(fn, 250ms,
{ trailing: true })` — leading edge fires immediately when
  the throttle window is open; subsequent calls within the window
  schedule a trailing fire. `sendSnapshot()` calls `.cancel()`
  before invoking `_storeUpdate` synchronously so init / reconnect
  paths don't race with a pending trailing fire.
- The bridge re-emits exchange events to the main thread by
  postMessaging `{op: '<event>', data: [...args]}` for a fixed
  set (`error`, `warning`, `log`, `exec-log`, `exec-result`,
  `chaser:complete`, `grafana-info`, `grafana-error`, `grafana-pws`, `grafana-pws-sub`,
  `grafana-http-request`, `grafana-http-response`, `ws-diagnostic`,
  `host-diagnostic`). `ws-diagnostic` carries one sanitized `WsDiagnosticEvent`
  object and remains default-off via `__workerConfig.wsDiagnosticsEnabled`.
  `host-diagnostic` carries the wasm host's closed `host.observer_failed` record;
  it is deliberately not `error`, which the page toasts. Adding a new
  bridged event requires adding it both to the worker-side
  forwarder in `_setupExchangeEventListeners` and the main-side
  `workerListener` switch in `exchangeAccountController.ts`, plus
  `StoreWorkerOutgoingOp` in `StoreWorkerPayload.ts`.
- Startup failures should go through `ExchangeWorker.logError(...)` once. That
  path sends structured `{ error, tags, extra }` data for the web app's Sentry
  sanitizer; do not also post a bare string `op: 'error'`, because it loses the
  original stack and creates a duplicate controller/sanitizer-looking event.
- `instanceId` on outbound bridge messages is **optional** —
  store payloads omit it. The main-side listener's
  `if (payload.instanceId && payload.instanceId !== instanceId)`
  check falsy-passes when absent, so stale-instance filtering only
  fires on payloads that explicitly stamp the id (e.g. signing
  requests). Don't add a "must have instanceId" assertion to
  store messages — that will silently drop every store update.

## Benchmarking the trade page: use the perf fixture, not page instrumentation

`perfFixture.ts` records this worker's OUTBOUND message stream and replays it
at a fixed cadence with the venue disconnected. It is the only supported way to
get comparable trade-page timings.

Two findings forced it, both worth not rediscovering:

- **Live data makes runs incomparable.** Idle blocking on one unchanged
  production build measured 18.3% / 24.0% / 25.5% / 26.6% at 6x CPU throttle.
  The spread was the venue's data rate, and it is larger than most
  optimisations are worth — anything under ~8 points cannot be seen.
- **Instrumenting from the page breaks the app.** Wrapping
  `requestAnimationFrame` and `Worker` from the page to attribute cost blanked
  the chart, orderbook, depth chart, place-order and screener modules while
  still producing plausible numbers. Only passive `PerformanceObserver` is safe
  there, and it misses frames under 50ms.

Recording sits on `ctxWrapper` in `store.webworker.ts`, not on
`_originalPostMessage` — `ExchangeWorker` posts through the former, so hooking
the latter captures nothing on dedicated workers. A replay run never
constructs an `ExchangeWorker` at all; a live venue alongside the fixture would
put the variance straight back.

Replay deliberately ignores each frame's captured timestamp and emits on a
metronome. Reproducing the original burstiness would reproduce the problem.

Driven from the page by `apps/web/src/utils/dev/perfFixture.ts`
(`?perfFixture=record`, then `__tsPerfFixture.save()` / `.replay()` / `.off()`).
Opt-in: with no URL param and no stored mode the worker stays in `off` and the
cost is one boolean per outbound message.

## Rust engine traps and worker ownership

`engine-dead` is terminal for one native account. The worker owns recovery only
once startup has completed: it invalidates the old callback generation, detaches
its store listener, clears the trailing throttle/handlers, posts the dead
engine's Rust TWAP state (its chasers and TWAPs died with it), and makes one
fresh account/store after a 500 ms delay.
A second panic or failed replacement stops recovery and warns the consumer.
Every fatal event invalidates loaded flags and derived active-algorithm lists,
including terminal shared-feed failures, while preserving last known main-thread
venue values until a real replacement snapshot arrives. The disposed native
adapter's local store may reset through its inherited dispose implementation.
Initial startup failures still return `false` to `store.webworker.ts` for cleanup;
explicit dispose/deactivate cancels both queued and in-flight replacement.
For a native trap, the adapter already emits the fatal error once; the worker
adds startup context as a warning log instead of reporting a duplicate error.

Every generation fences frame callbacks, store notifications, event forwarding
and handler state messages. A request already in flight may receive its one
correlated result from the old generation, preserving known write IDs or typed
unknown outcomes. A task fallback fails any interrupted request that does not
report, and later duplicate replies stay fenced. Fresh state resets the object/delta baselines
and advances order/position freshness IDs; the adapter sends its native empty
full snapshot before starting the replacement, clearing the main decoder's
catalog/book baselines. Do not reuse a poisoned host or reset the shared WASM
module loader: other accounts in the same realm remain live.

Only current book/candle desired subscriptions survive reconstruction, keyed by
stream kind/subId and removed by subId-only unsubscribe even during recovery.
The latest UI state and active ticker symbols are also restored as safe demand. Trading,
CLI commands, method calls and algorithm state are never replayed. Requests
arriving during recovery receive a visible failure (with their existing request
ID where the protocol supports one). Interrupted writes may already have reached
the venue: recovery does not prove cancellation or authorize a retry.

A transferred shared-public-feed port belongs to the failed account and is
closed during disposal. That policy fails closed: recovery requires a fresh
provider attachment and explicit account init, rather than silently opening
direct public feeds or reusing the closed port. Shared-worker attachments during
an existing recovery retain that owner and receive a failed startup acknowledgement
and warning on the attaching port, without interrupting existing clients.

## Chasers, TWAPs and exec run only in the Rust algos

Every worker account is a `RustEngineExchange`, and every shipped engine build
(each family and the combined Node build) links the `algos` feature. The
account's chaser, TWAP and `exec` ops (and Telegram `/cli`) run in the engine:
`BaseHandler.runInRustAlgos` routes them through `RustEngineExchange.routeAlgoOp`.
There is no TS fallback in the worker: a build without algos, an engine that
stopped, or an account that is not a Rust engine refuses the op visibly (an
`error` event; for `exec`, an `exec-log` plus a failed `exec-result`). An op that
arrives before the engine host exists waits in the exchange (bounded) and is
replayed in order once it starts; disposal reports any still waiting.
Replies keep the worker's op names: `chaser:complete`, `error`, `warning`, `log`,
`exec-log` and `exec-result` go through the exchange emitter, and the
`activeChasers`/`activeTWAPs` rows land in the store from the engine. Disposal
lets chases cancel their orders before the engine goes; a nuke stops every TWAP
and chase through the engine's `algoStopAll`.

The TS `ChaserOrderInstance`/`TwapInstance` and their managers remain only for
in-process CLI callers (cli-core commands, `apps/cli`), whose nuke stops them
through `stopAccountAlgos.ts`.

## TWAP restore and the cross-tab owner lock

Multi-user worker hosts supply `TwapWorkerContext.getTwapOwner()` before creating
`ExchangeWorker`: `{ ownerId, generation }`, or `null` after revocation/logout.
The generation must change for every owner/session transition, including A→B→A;
it is a non-secret session counter, not an access token. Restore captures a copy
before the engine-readiness queue, retains the original persisted `ownerId` and
`ownerGeneration` in pending, published and forwarded rows,
and rechecks identity and generation after the lock and in-flight lookup awaits,
immediately before handing the row to the algos. Stale restores release their
lock, are removed from persisted state and emit a `cancelled-for-owner-change` warning.
Owned rows without a host owner check fail closed. A host with that API must
also reject untagged rows: the current login never proves an old row's owner.
Native `PersistedTwap` and `TwapBook::serialize_state` preserve both explicit
top-level tags. Native restore requires a trusted bound owner matching both;
missing, foreign or stale evidence stays rejected. The wrapper never fills in a
missing generation from the current session or replaces an old generation.
Without the host API, the wrapper still forwards untagged single-user rows
unchanged; native ownership checks remain authoritative. Captured session
snapshots remain private to the pending restore and are never persisted or
forwarded to the engine.

The local Rust engine receives the same provider before startup. The worker
captures its owner at construction and refuses owned algo startup if that owner
or generation changes during startup. Buffered messages keep that creation binding;
both the early call drain and final startup drain recheck it before dispatch.
Retired buffered work is refused, never treated as initially unowned work.
The adapter keeps the construction binding separately from its live provider;
startup and later worker entry retire a changed binding before accepting work.
An initially unowned worker remains allowed only while its binding stays unowned.
Calls already admitted into startup or preflight waits recheck that binding at
native command handoff; retired calls refuse as `notSent` and retire the host
without running stale algo cleanup cancels.
`EngineHost.algoStart(accountName,
twapOwner?, isOwnerCurrent?)` passes a present `{ ownerId: string, generation: number }` as JSON
to the additive WASM `algoStartOwned(accountName, twapOwnerJson, now, wall)`.
Absent providers use the existing `algoStart` ABI and its interim account-name
restore behavior. Explicit null/invalid owners fail closed. The declaration in
`hosts/wasm/js/host.d.mts` is authored API source, not generated wasm bindings.

The adapter also supplies a live check against the copied startup binding.
Cached routes, engine entries, action dispatch and deferred signer callbacks
recheck it. A changed/unavailable owner retires the entire host, cancels its
timers and transport preparations, releases its engine and refuses queued work;
it never rebinds that engine to the new owner or runs stale cleanup cancels.
Unchanged owners keep their schedules. New workers are required after a change.
Automatic recovery checks the initiating binding before queueing reconstruction,
at its delayed execution and after startup; changed owners cannot recover that worker.

Once bound, legacy rows with neither top-level tag never resume. The wrapper
posts a `warning` message `TWAP <symbol> restore cancelled-for-owner-change:
persisted ownerId is missing` and removes the pending row. A direct native
restore, or an owner-tagged row missing only generation, emits `error` with
`TWAP <symbol> not restored: persisted TWAP owner or generation does not match`.
The native server forwards this error with `forceToast: true`. No path fills in
a missing generation from `getTwapOwner`.

`twap/RustTwapOwnership.ts`, owned by `TwapHandler`, keeps these rules for the
Rust TWAPs: it takes each running TWAP's Web Lock, holds a restored row until it
has the lock and has settled the row's `inFlight` slice, and posts
`twap:stateUpdate` as the algos' rows plus restores still waiting. On engine
death the worker posts `{}` for them before teardown.

`twap:state` replays one tab's `sessionStorage['twaps']`, and a duplicated tab
copies it, so its own dedicated worker would run the same TWAP a second time.
Every TWAP holds the Web Locks owner lock `tealstreet-twap:<account>:<id>`
(`twap/twapLock.ts`) until it completes or stops. A restore sends a row to the
algos only once it holds the lock, and otherwise drops it and toasts "running in
another tab". It keeps asking for `TWAP_RESTORE_LOCK_WAIT_MS` (5 s) first: a reloaded
tab's previous worker holds its locks until the browser tears it down, and a
refusal on the first try would end a TWAP that no tab then runs. The browser
releases a dead worker's locks, so another tab can then restore it. `twapRestoreRefusal.ts` refuses finished, empty, inflated or
foreign-account rows and running rows whose schedule lapsed, mirroring the
exchange server. A runtime without Web Locks gets a no-op lock.

The Rust TWAP persists a slice as `state.inFlight` (its size and, for market and
limit slices, the `clientOrderId` sent on the order) before its order goes out,
and clears it when it is counted. A restore settles it before resuming: found by
client id counts it; a definitive miss (no venue gives one since TEAL-43) puts
the size back; anything else (an
uncertain lookup, a chaser slice, a venue without client ids) counts it with an
error toast, because placing it again could double it.

## Interrupted command replies

Normal disposal fences state immediately, then lets pending native command
rejections and acknowledgements already queued reach their original request IDs
before one task fallback. Repeated disposal preserves that grace window. Host
`ENGINE_DEAD`, `ENGINE_DISPOSED`, and `COMMAND_TIMEOUT` errors retain their
allowlisted command, timeout, caller client IDs, outcome (`notSent`/`rejected`/
`unknown`), Rust `ExchangeError` kind/venue code/message/retry delay and known
partial-order receipts through `commandOutcome.ts`; never spread arbitrary error
properties into worker messages. Known venue rejections are not relabelled as
unknown. Timeouts end the caller's wait; they do not prove cancellation or permit
placement replay.

The fallback knows only the RPC method and its arguments: dispatched
`WORKER_WRITE_METHODS` (leverage/margin/mode, `scheduleCancel`, and the
main-thread trading methods) are interrupted writes and carry the caller client
IDs in their placement arguments, while reads receive no write-outcome marker.
It must not parse CLI text or invent native IDs; an interrupted `exec` gets the
unknown-outcome message only. `exec-result.error` and
`updatePositions:done.reason` remain strings; optional `errorDetails` carries the
original structured failure when it is still available.

Native `command-progress` is an additive typed worker event with object data
(`StoreWorkerCommandProgress`), including the host-session receipt key, native
command ID, exact typed receipt rows, completion/late flags, owning account and
original worker generation. It remains routable after the corresponding RPC
has timed out; it never depends on a pending request or enters the Store,
SCXF frames, or shared public feeds. Closed/replaced generations cannot emit
receipts. No receipt ledger or trading replay is maintained by the worker.
Existing logging consumers receive the adapter's late-receipt log fallback;
the worker does not produce a duplicate log for the typed event.

Command errors distinguish caller `clientOrderId(s)` from actual native
`orderIdentities` and `actualClientOrderIds`. A numeric `clientOrderIndex` or
`orderCode` stays an exact string in its original namespace. A receipt records
an identity selected for a write, not venue acknowledgement or proof of
acceptance; an interruption snapshot may be incomplete while native work lives.

Rust `engine-event` diagnostics use the existing generation-guarded event bridge
with `data: [EngineEvent]`. Legacy `error` options and the third `log` argument
retain the event for callers migrating in place. Consumers must choose one
channel per diagnostic to avoid double counting/toasting.

History failures preserve the native closed `causeCode` alongside `kind` and the
independent `venueCode` through `commandOutcome.ts`. Reporting code may use these
classifications without forwarding the free-form message or a signed request.

`__workerConfig.connectionVisibility` accepts only `hidden` or `visible` from
the owning page. It supplies dedicated workers' timer-lateness diagnostics;
it changes no reconnect, throttle or account policy. A callback delivered after
the page is visible is not counted as a hidden callback.

## Protection-loss telemetry

`workerErrorProtectionTags` derives `worker_error_unprotected: true` from the
closed native `protection: 'unprotected'` fact, `worker_error_restored: true` from
`protection: 'restored'`, and `worker_error_partial: true` from
non-empty `partialOrderIds`/`partialOrderCount` or an `elements` entry that is `placed` or
`applied` (a write that partly landed, so the host never files it as a plain venue refusal;
TEAL-288), before diagnostic Error cloning. A journal of only Unknown/NotSent elements is not
partial: a lone lost amend stays `outcome: unknown` without the tag (TEAL-807). Bybit's one
`setLeverage` call writes both rails (TEAL-809). When both the aggregate and its sole `notSent`
row record `rejected` with code 110013 and no partial or protection evidence, the worker emits
`worker_error_leverage_no_effect: true`, the affirmative proof that nothing changed.
BaseExchange and direct worker error reporting attach it to plain metadata;
custom Error properties disappear during `postMessage` structured cloning.
Hosts may preserve these fixed safety facts through privacy projection; the SDK
does not decide host reporting policy or add a telemetry client.

## Closed history diagnostics

`logError` projects only allowlisted native history causes and validated
`historyDecode` schema/reason pairs into its detached error object. Shared
`exchangeErrorTags` indexes them as `cause_code`, `history_schema` and
`history_reason`, including when message text is redacted. Unknown causes,
invalid pairs and extra row/request fields are dropped; the diagnostic packet
still passes through the existing redactor and the web Sentry sanitizer.

## Closed BingX write diagnostics

`bingxWriteShape` crosses host/command/worker boundaries only after closed enum,
parameter-name and numeric-bound validation. The original error keeps its existing
classification and reporting policy. Existing typed error tags carry endpoint,
method, parameter-name chunks, ID class/digit count, target kind, symbol format
and observed/unobserved replacement provenance. No request/row values are copied.
