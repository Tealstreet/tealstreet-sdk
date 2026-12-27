# Engine scheduling and synchronized UTC

The SDK's default Rust transport previously returned `Date.now() + offsetMs`
on every callback. A late host time push could move that clock by months:
startup watches and live request/socket deadlines expired after seconds, and
`startup_elapsed_ms` reported about 162 days. Waiting for one initial sync alone
would not protect live work from subsequent syncs.

The default transport now anchors epoch-shaped time once after clock startup,
then advances it only by `performance.now()` differences. Browser workers wait
up to 30 s for their first page-provided time push; absence refuses clock startup
explicitly instead of anchoring the engine to an unknown machine-clock offset.
The page still owns routine time polling. A detected wall-versus-monotonic
discontinuity also queues a one-off server-time resync, including in browser
workers, to replace the cached server offset after a user adjusts the local
clock. Concurrent resyncs in a realm share the clock's in-flight request.
The resync starts in a microtask so even synchronous Node clock notifications
cannot reenter Rust during a clock read or physical HTTP handoff.

## A sleep before a sent write is answered (TEAL-1280)

Some devices' monotonic clock keeps running in suspend. There every limit on a write used to pass
before its answer was read, and an accepted order was reported unknown. While a write is unanswered
(`Transport.awaitAnswer`, called by the host for managed and older-style requests alike) the default
transport reads its clock every 0.5 s (`awakeClock.ts`). A read more than 1 s overdue means the page did
not run, and the overdue time is left out of `now()`. To the engine that looks like a sleep on a device
whose clock stops: UTC is corrected as described below, and a host timer that wakes early is set again.

- **An answer that arrived always wins.** A limit that ran more than 1 s late gives a sent write 5 s
  more, once per sleep and at most three times (`startAnswerWait`, `http-over-websocket`). Time that
  was left is kept. The trade tunnel's old socket closes after 2 s, as new orders wait for the next one.
- **No answer stays unknown** and is never resent.
- **A write that was not sent gets no extra time**: the host takes what the clock left out off its limit,
  and refuses it `notSent` when nothing remains, unless an earlier request of its command is already out.
  Older-style requests rely on the wall-clock checks of `prepareFetch` and the tunnel's `dispatch`.
- **A busy page or a slowed background tab counts as late too.** That only gives a sent write more time.
  A browser runs the timers of a tab hidden for minutes once a minute. Such a tab is awake, but one slow
  tick looks like a short sleep, so everything up to 65 s late shares 65 s in total (`createExtraTime`), for
  the clock as for the limit. Without an answer, an order there is unknown after two or three ticks. `LATE_MS` must not decide anything else:
  dropping a connection or distrusting data takes the 10 s of `cosigned/pulse.ts`. The tunnel's silence
  timer needs no threshold: it reconnects either way, up to 2 s later while a request waits.
- Reads get nothing extra, so old account data is not taken for new. Older-style requests carry no class:
  the host knows the reads that a venue takes as a POST (`POSTED_READ`).
- **Only HTTP writes are covered.** No venue sends orders over a WebSocket today; one that does needs its
  own handling, because nothing there tells the clock that an order is unanswered.

Host time pushes call `Engine::sync_host_time(raw_now, utc_now)` through the
WASM host. This updates only the per-engine protocol-clock fallback and signing
revision. Small host updates preserve a venue's own `observe_protocol_time`
calibration. A change larger than 1,000 ms in the host UTC-minus-scheduling
baseline invalidates that calibration and replaces it with current host UTC.
On every default-transport clock read, wall-clock and monotonic deltas are
compared: a divergence larger than 1,000 ms records a pending UTC correction.
`transport.now()` never calls the engine. An optional host clock-source hook
samples and drains that observation at `EngineHost.invoke`, after the handoff
fence and before entering Rust. A refused correction remains pending for the
next entry; a later observation can replace it. This handles laptop suspend
where the monotonic clock stops, including status-2 HTTP pacing wakes and clock
steps between grouped sends. Scheduling time itself never jumps. The physical
HTTP-group handoff and all its reentry guards are unchanged. Neither
API changes request ownership, deadlines or retry authority; stale pre-release
signing follows the existing revision checks. The host refuses old WASM packages
without this clock API. Explicit injected/replay transports keep their original
clock contract and receive no SDK clock updates. Native server scheduling is
unchanged. Node SDK engines receive the existing OS-clock refresh through the
same protocol-time notification, with no venue-time polling.

SDK journal bounds and local scheduled-cancel validation retain synchronized
UTC, independently of scheduling time. Frame timestamps remain epoch-shaped;
the existing source-frame clock-offset sampling continues to align frame-fed
fences. The worker timeout measures elapsed time with `performance.now()` at
both ends. The native startup mark is optional; absent, invalid or backward
marks produce no `elapsedMs` field (and hence no `startup_elapsed_ms` tag).

Venue UTC audit: history/candle default bounds and retention windows, absolute
order expiries and scheduled-cancel validation, direct REST/WS signing and
protocol timestamp fields use `cx.protocol_now()`. Absolute venue rate-limit
reset/unblock timestamps are subtracted from protocol UTC, then their durations
are scheduled on `cx.now`. This covers every venue crate. `cx.now` remains the
clock for request/socket deadlines, pacing, protective receipt ages, local
reconciliation and opaque correlation IDs (including KuCoin ping/connect IDs).
The existing WOO legacy signing inventory entry is rebound to the changed
explicit `utc` call line (one site before and after; no signing site added).
The now-scalar WOO signer call no longer lexically receives a `Cx`; its old
provenance fingerprint is pruned, with no new request site or allowance.
Coinbase DRB `prepare(now)` only meters credits and local deadlines; it emits no
UTC field. Receipt-age clocks retain scheduling time. Kraken Spot execution
fences/order-update fallback timestamps and the KuCoin Spot missing book
timestamp use protocol UTC so comparison against venue timestamps stays in one
domain. BreakoutProp is untouched.

MEXC protective edits additionally check each price receipt's protocol UTC age
at preflight and final physical release. A frozen scheduling clock cannot keep a
pre-suspend price fresh; a UTC rollback behind the receipt also requires a new
own-source quote. The scheduling-age check remains in place, so UTC changes
cannot revive expired receipts. BloFin compares venue execution timestamps with
protocol UTC session/reporting marks and current UTC. Polymarket live candle
subscriptions and recurring polls likewise construct their windows from protocol
UTC; only the poll cadence uses scheduling time.

BloFin retains immutable UTC and scheduling captures of each execution boundary.
Each observation projects the scheduling capture through the current calibration
and caps it at the captured UTC for an order without proven live provenance.
This admits new live fills after a backward UTC
correction and restores the original boundary when UTC recovers; a temporary
rollback cannot permanently admit historical fills. Forward corrections never
advance boundaries past their captured UTC, so accumulated live fills after a
sleep remain live even when scheduling stopped.

An accepted open order on the authenticated stream records live provenance,
even before its first fill. A validated live execution also establishes this
provenance. Later clock corrections or sleeps cannot reclassify its progress as
historical or consume unpriceable live quantity into a historical floor. Pricing
and deduplication still use the last validated cumulative prefix; live admission
alone does not imply a zero quantity when the stream omits it. Provenance and
optional quantity are bounded and evicted together. Frame-fed writers receive
only observed cumulative quantities without inheriting authority to report native
live executions. An unseen order still passes through the historical-prefix guard.

Controls reproduce both directions of a 162-day correction through the default
SDK clock, a late initial worker sync, missing worker sync, disposal, explicit
clocks and host API refusal. A real Binance pending read survives host sync at
12 s; subsequent requests pin synchronized timestamps and independent HMACs.
A frozen-monotonic two-hour sleep is detected without a host time push; real
Binance signing controls cover both venue-calibrated and fallback clocks, and
history `endTime` uses corrected UTC. The sleep and UTC-bound regressions
were RED on the submitted source before these fixes.
The native watchdog still emits at 60 real seconds with 60,000 ms elapsed.
A second RED-to-GREEN handoff control executes the actual status-2 group wait
continuation under the SDK default clock: wake no longer kills the engine, and
a step between sends no longer fails a released member. The next engine signing
entry sees awake UTC (a stand-in packet/HMAC fixture; real Binance signing is
pinned separately above). Kraken Spot and KuCoin Spot regressions check corrected
fallback time and refusal of a later explicitly stale venue row/page.
No live accounts, orders, probes or deployment are used.
