# Native TWAP restore ownership

Use `TwapFactory::with_owner` or `TwapBook::with_owner` with the authenticated
host's `TwapOwner { owner_id, generation }` to enable persisted restores.
The owner must come from the host session, independently of account names and
incoming saved rows. Dispose the old account scope and construct a new factory
when that owner or generation changes, or use `guard_owner` in a shared host
to drop retired schedules and ignore their deferred placement completions.
Typed starts keep their captured binding through the book's owner refresh.
A replacement binding refuses a start discarded before dispatch; if a direct slice
or chaser was already dispatched, the typed result remains explicitly unknown.
`TwapFactory::start` returns the existing `VenueError` with `notSent` or `unknown`;
EXEC preserves that outcome in the correlated result instead of relabelling it.

New TWAPs persist `ownerId` and `ownerGeneration` from that trusted snapshot.
A restore must match both tags and the account name. Native identity-bound
`new_with_owner` constructors take the same full `TwapOwner`, including its
trusted generation, and permit a renamed label only for that verified identity.
The original persisted option/state labels must agree before remapping; the
owner/generation are never synthesized from the receiving book. Foreign rows, stale
generations, and rows missing either tag are dropped without retaining timers
or placing slices. Matching rows preserve their existing schedule and sizing.

The unbound `new` constructors still support starting fresh TWAPs, but reject
all persisted restores. Hosts using those constructors must bind a trusted
owner before enabling restore; a TypeScript precheck cannot replace the native
ownership check. Existing rows without generation evidence are not adopted or
automatically assigned the current owner.

The WASM host has one explicit compatibility exception: its existing
`algoStart(accountName, now, wall)` uses `with_legacy_restore` until the host
supplies an owner. This retains pre-release-8 account-name-only restore behavior,
including untagged rows; it never invents missing tags. The separate
`algoStartOwned(accountName, twapOwnerJson, now, wall)` requires both persisted
tags to match its trusted owner. Invalid or unavailable explicit ownership
never falls back to compatibility mode.

The native server binds the verified registry identity digest when present,
otherwise the authenticated user, with a generation derived from that binding.
Same-socket reinit, reconnects and same-owner signing handovers keep the current
generation: the approved 60-second COSIGNED resume window keeps the account's
TWAPs. Fresh bindings for the same identity use the same initial generation across
account rebuilds, restarts and box moves. Only an in-place authenticated owner
change advances the generation, and returning to an earlier owner never
reinstates its retired generation. Queued TWAP ops
captured before that change are refused, and remaining slices from the old
owner are dropped. EXEC captures the binding before a sleep
or wait and cannot start a TWAP after it changes. Already-issued venue writes are not undone;
existing slice chasers retain their normal lifecycle.

When ownership is bound, pre-release-8 untagged rows do not resume. The native
restore reports `TWAP <symbol> not restored: persisted TWAP owner or generation
does not match`; the server forwards it as an error with `forceToast: true`.
The TypeScript restore wrapper refuses a missing owner ID earlier with
`TWAP <symbol> restore cancelled-for-owner-change: persisted ownerId is missing`.
Neither path assigns missing ownership evidence from the current binding.

The native `actual_worker_round_trip_preserves_native_restore_ownership` test
runs the real TypeScript restore wrapper before restoring its JSON into the
native book. It requires Node and the workspace's Yarn dependencies. It checks
that matching rows resume with the same schedule and sizing, while stale or
missing generation evidence remains rejected through that boundary.
It is opt-in so Rust-only jobs need no JavaScript dependencies. From `sdk-rs/`,
run `cargo test --locked -p safe-cex-algo-twap -- --include-ignored` after installing
the workspace dependencies with Yarn.

# Shared TWAP outcomes and legacy parity

TWAP releases one scheduled child at a time. Price rules, and notional rules once
a plan runs, remain delegated to native writes. A definite refusal leaves later distinct children
scheduled, as in legacy TS, until `REFUSALS_BEFORE_PAUSE` (five) definite
refusals in a row pause the TWAP with a `Log` naming the last reason
(`TWAP <symbol> paused after 5 refused slices: <reason>`, AGT-286); a
placed slice resets the count, as does a known partial failure that kept accepted
orders. A refusal that carries `ACCOUNT_SETUP` pauses it at once, since the account's setup refuses
every other slice too; a chase it stopped counts (TEAL-1487). What was not sent goes back as the next
slice, so a resumed plan still reaches its size: the whole slice, or what a chase or its market
remainder had left. Where part of it may have been sent it stays out, and a `Log` says so. A TWAP that
already handed off its last slice to a chase has ended and doesn't pause. A refused slice chaser pauses with the chaser runtime's own reason. Resume
continues the remaining plan. This includes a fully known native partial:
a placed prefix plus definitive refusal with no Unknown element. Its native
journal, IDs and refusal text are retained, even without an aggregate outcome.
Only actual uncertainty in the aggregate or native journal halts the action.
One whole-plan admission gate exists (AGT-286, Sam): a new start whose smallest
slice (the worst draw randomness allows, floored to the step as `whole_steps` sends
it, as the web preflight checks) is below the
larger of the amount step and the venue's minimum is refused with `TWAP <symbol>
rejected: ` and, on a native host, the web preflight's sentence with its numbers
(`src/refusal.rs`): mobile and other DELEGATED clients see only this text (TEAL-121).
In wasm it stays `a slice is below the market minimum; use fewer slices or a larger size`.
`packages/safe-cex/src/__tests__/fixtures/twap-slice-refusals.json` runs through both
sentence builders, so change them together.
Amounts are scaled by `contract_size` only where `OrderMinimum::contracts` says slices
count contracts (`sliceMinimum` returns the same flag): Bitrue, WEEX and Coinbase's INTX
and DRB perps publish a multiplier although their amounts are already in coin.
The step and minimum are the venue's own for the slice kind
(`AlgoStore::order_minimums`), in order units. OKX and BloFin keep
`limits.amount.min` as `minSz * ctVal` in base, and MEXC scales its step to base,
while slices count contracts, so the raw values refused valid plans there. Market
slices take the market minimum (Binance's MARKET_LOT_SIZE), so a plan the engine
would refuse slice by slice is refused at start. Slices are floored to that step
too: MEXC slices are whole contracts, and Polymarket slices are floored to 0.01
shares (`10^-precision.amount`) where they used to be floored, and gated, to
multiples of 2 shares (the decimal count `precision.amount` read as a step).
A limit plan can still send a market order (no ticker, or a timeout/fail
`SliceAction::Market` remainder); on Binance one between LOT_SIZE and
MARKET_LOT_SIZE is refused by the engine and recorded as a definite refusal.
PARITY-EXCEPTION: legacy TS `TwapInstance` has no start gate, and a caller
preflight that compares slices with raw `limits.amount.min` disagrees on these markets.
The wasm text is static and the step and minimum share one `amount_rules` market read
because every venue's wasm carries this code; the web preflight names the numbers.
A 1000-slice plan of sub-step slices used to start and refuse, and toast, every
slice. The minimum also covers the venue's minimum order value (TEAL-121):
`OrderMinimum::required` turns `OrderMinimum::value` into order units at the last
price when the plan starts, because Bybit refuses a $4 slice that clears its 0.001
BTC amount minimum. Reduce-only plans are exempt unless the venue states
`value_binds_reduces`: Hyperliquid refused each $8 slice of a reduce-only plan but closed a
whole $8 position (live, 2026-12-22), so only its single-slice reduces are exempt. With no
price nothing is refused on value. Binance (Spot too), Bybit, Bitget
(except coin-margined), BingX futures, GRVT, AsterDEX, Hyperliquid and Lighter's resting
orders state a value; on other venues it is still left to the venue and to the pause
above. The browser and CLI read the same number through the wasm `sliceMinimum`. Restores and amendments are not gated; their sub-step slices take
the run-time path below.

A slice is floored to the market's amount step, and the fraction it loses rides
on the next slice. A slice below one whole step is the exception (AGT-144): it is
a definite `NotSent` refusal for that slice ("TWAP BATUSDT slice 3 of 10 not sent:
0.1 is below the market's amount step of 1"), reported like a venue refusal, and
its size is not carried. Carrying it let every sub-step slice pile into one
last-slice order, so a 10-slice close of a one-step position sold it all at once.
Legacy TS sends the raw slice and the venue refuses it; this keeps that outcome.

Genuine Unknown halts the action under Sean/daxx's recorded parity exception
(2026-11-08, decision #3355; Sam to verify). It clears future child and fallback
timers and stops owned chasers while retaining their resting orders. It never
replays an uncertain child or issues a cancellation/replacement because of Unknown.
Previously dispatched responses still settle and update the reported native IDs.
The Unknown-only chaser halt also relinquishes orders whose placement response
arrives later. Ordinary timeout removal still cancels before market fallback
(legacy `TwapInstance.ts:213-220`); generic keep-order removal retains its legacy
late-response cancellation (`ChaserOrderManager.ts:307-322,1017-1035`).
Real child chasers expose an Unknown placement while read-only identity lookups
are still pending, so even a shorter slice interval cannot release another child.
An unresolved placement retains that signal in the ended chaser's progress.
Native journal uncertainty overrides an outer refusal even with accepted IDs.
A TWAP chaser's Unknown cancel immediately retains that progress signal and
relinquishes remaining automatic cancels; it never enters the cancel retry loop.
Standalone chaser cancellation keeps its existing retry policy.

The exact local wording is `We couldn’t confirm this change. Check your open orders before trying again.`, matching
`engine/src/http_evidence.rs:38` per the lead's literal rule. Shared engine code
and the engine duplicate-write fence are unchanged by this follow-up.

The shared reporting-only WritePlan records indexed placed, applied, unknown and
not-sent rows. `twap:outcome` carries the structured error, native partial IDs and
all element outcomes; a `telemetry` event carries the same error with the kind
`twap.unknown_outcome`. The normal `error` op carries the canonical user message.
These are AccountPort emissions; the tests do not claim backend Sentry delivery.
Accepted chaser handoffs use `applied/deferredChild`, not fabricated native IDs.
Optional market remainder writes occupy separate journal rows. Completed parents
retain outstanding remainder responses and observe child chasers until settled.

Legacy source is pinned to `c78bed93d6eb4e45a3ec072b7d09fc1529d10a9b`.
All five paths are TS-partial and TS-continues after failure, including Unknown;
Rust retains TS continuation for definite refusals and records the explicit
stop-after-UNKNOWN exception for each path:

| Path | Legacy TS evidence | Unknown recording test in `tests/after_failure.rs` |
| --- | --- | --- |
| scheduled-TWAP-children (fresh schedules, every venue) | `packages/safe-cex/src/webworker/twap/TwapInstance.ts:249-280` | `unknown_exception_fresh_schedule_halts_with_outcomes_and_telemetry` |
| quantity/min/max/grid/notional/price delegation (including BingX unbounded maximum) | `packages/safe-cex/src/webworker/twap/TwapInstance.ts:117-139,167,255-280` | `unknown_exception_native_rule_delegation_halts_with_outcomes_and_telemetry` |
| restore/resume child preflight | `packages/safe-cex/src/webworker/handlers/TwapHandler.ts:95-99; packages/safe-cex/src/webworker/twap/TwapInstance.ts:291-310,330-345,255-280` | `unknown_exception_{restored,resumed}_schedule_halts_with_outcomes_and_telemetry; unknown_exception_restored_in_flight_halts_without_replay_or_suffix` |
| runtime rejected/unknown child continuation | `packages/safe-cex/src/webworker/twap/TwapInstance.ts:255-280` | `unknown_exception_runtime_reply_halts_with_outcomes_and_telemetry` |
| chaser handoff and compensating market remainder | `packages/safe-cex/src/webworker/twap/TwapInstance.ts:181-194,213-220,255-280` | `unknown_exception_market_remainder_halts_without_next_chaser; unknown_exception_chaser_halts_siblings_without_cancel_or_replacement` |

Each Unknown pin cites `PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx,
2026-11-08)` and its legacy TS file/line. The tests assert no subsequent action
writes, the indexed outcome and exact message, and the journal/telemetry emissions.
The recording AccountPort and chaser fixtures observe algorithm commands, not
physical venue HTTP. Their clock advances epoch time with Tokio's paused clock.

Definite-refusal controls retain the legacy sequence: fresh/restored/resumed
schedules release the third child after the second refuses; BingX's unbounded cap
remains usable; refused chaser handoffs allow later children; and a definite
market-remainder refusal retains chase -> cancellation -> market remainder ->
next chase. Compensation before an Unknown remains intact. Last-child Unknown
remainders, uncertain restored in-flight work, and late successful responses are
covered separately. Skipped zero slices retain their original journal indices.

KNOWN-ISSUE (legacy TS also partial-places): a valid prefix can land before a
later native-rule refusal. The earlier full-plan validator, notional sidecars and
dispatch-controlling helper adoption were reverted. The reporting helper cannot
veto dispatch; TWAP's explicit Unknown policy decides the action's stop.

# Limit slices end with their TWAP

A `useLimitOrders` slice rests at the bid (buy) or ask (sell). Legacy TS only
listed these ids (`currentOrderIds`) and never cancelled them, so every end
(stop, finish, account disposal on a web reload, nuke, a restore) left unfilled
slices resting with nothing managing them. This port deliberately departs from
legacy here (lead decision, 2026-11-28): every end that is the TWAP's own emits
`TwapEffect::CancelSlices` for each slice it still holds, including a slice
whose placement lands after the stop.

The slices persist in `TwapState.limitSlices` (`orderIds`, `price`, `size`), so a
restored TWAP still owns and cancels them, and a row in its last interval
(no sizes left, slices held) is restorable. Finishing does not complete when
the last slice is placed: the TWAP stays `running` for one slice interval after
that placement settles (its timer and the saved `nextOrderAt` share that deadline),
then cancels what still rests. If every slice ends first, it completes then rather
than saving a row with nothing left, which a restore would refuse.

A slice that ends is forgotten when it ends: the factory subscribes to the
account's changes and drops any slice order the store shows `Closed` or
`Canceled`, so a normal finish with filled slices sends and says nothing, even
after a snapshot has dropped their rows. It reads order status, not summed fills,
because fill amounts are not in slice units on every venue. It checks again after
each placement answers (a fill frame can arrive first, while the id is unknown) and
when its driver starts, for slices a restored TWAP finds already ended.

At the end the factory cancels only slices not known to have ended. Rows the store
lists go in one cancel in the venue's own form (`cancel_command`). A lost row (no
store row, never seen ending) goes in its own cancel, never beside a resting slice:
a by-id cancel naming it is refused whole before sending by Binance, Bybit,
Hyperliquid and OKX, which would strand the slices beside it. It goes by symbol
only where the engine cancels such a row (bybit*, hyrotrader, hyperliquid*,
bitget*, binance*, grvt, phemex, txflow, krakenspot, polymarket, and
`cancel_with_symbols` venues: the chaser's list), and by id elsewhere, where that
refusal is toasted as unconfirmed. It carries `own_orders`, the proof Binance,
Phemex, Bybit/HyroTrader, Bitget and Hyperliquid need to cancel an id with no row;
any other caller's is refused (TEAL-23, TEAL-25). TxFlow, Kraken Spot and
Polymarket need no proof: an unknown id there is a refusal, never a cancel. Other venues never plan `CancelOrdersWithSymbols`;
the engine refuses it NotSent before it takes an order lock (`Venue::answers_cancel_with_symbols`),
because on OKX an unanswered one held the lock and blocked cancel-all. Each cancel is bounded by
`CANCEL_BOUND_MS` (8 s) and counted in `placements_settled`, so disposal and nuke
wait for it, never forever. Each disposal or nuke (`terminate_all`) opens its own window
for the TWAPs then in the book: their cancels, including one for a slice that lands
later, expire by that start plus 8 s, or at once if that has passed. Both hosts assert 8 s is under their 10 s
shutdown deadline, so an unanswered cancel names its slices before the scope is
disposed, provided its slice's placement answered inside that deadline; a later
answer finds the scope gone. A TWAP started afterwards, by any path, is in no window.

A hosted nuke (`stop_for_hosted_nuke`, TEAL-1034) differs: its cancels go through
`NukeCleanup`, each try bounded by `CANCEL_BOUND_MS` on its own, with at most three tries and
another only when the last provably did nothing. A slice landing late therefore still gets
its cancel and answer. A later disposal closes that window with its own.

No refusal proves an order gone except `ORDER_GONE`, the venue's own proof that it filled
(TEAL-1262): that slice is not told as left open. A venue's bare not-found answer is settled
before the cancel ends (`sdk-rs/README.md`, "A cancel that finds its order already gone"):
success only when proven cancelled, unconfirmed when nothing says. Every
order a failed cancel left uncancelled and not seen ending is toasted, naming it,
per element: refused, or with the standard check-your-orders wording when
unconfirmed. A lost row's refusal is always unconfirmed. Never resent.

An Unknown halt still issues no write (#3355 above). A chase slice it halts with an order on
its way stays in the chaser book until that placement answers, and the order is then named; a
nuke or disposal settling that chase cancels it instead, disposal only until its deadline (TEAL-1066).
A nuke that comes after the order landed cancels it too, even once the chase has finished; disposal then leaves it. For direct slices, the halt names each
resting slice by side, size, price and order id, as do a refused restore and an
owner change, which may not write for another owner.
A limit slice whose placement answers after an owner change is named the same
way, never cancelled. So is a slice whose `CancelSlices` an owner change
drops from the same effect batch. On a restore, the TS wrapper adopts an in-flight slice it
finds by client id into `limitSlices`, and a restore the user stops while it
waits for its lock is still sent (paused, then stopped) when it holds slices or
is placing one, so the algos cancel them. That stop intent is persisted on the row
(`stopped`, never sent to the algos), so a reload before the lock is taken keeps
it. An order found during an owner change is named, not adopted. `inFlight` carries
the slice's price, because some venues report a found order without one.

**Options are refused (TEAL-426, Sam 2026-12-09).** A TWAP on a symbol the view
calls an option (`TwapMarketView::is_option`, `AlgoStore::is_option`) is refused
at `twap:start`, at the typed exec start and when a saved TWAP is restored, with
`safe_cex_algos::option_refusal`. The factory returns the `twap:start` refusal
as the op's error rather than a logged effect, so the server finishes a
DELEGATED receipt `notSent` when the error is exactly that refusal for the
requested symbol. Every market or limit slice and remainder is checked again in
`place_command`, so an option list that loads after a start or restore still
refuses the slice `notSent`. Chase slices refuse the same way in
`ChaserBook::start_with_id`, which every chase, direct or TWAP, enters. All of
it is behind the `options` feature (see the exec README).
