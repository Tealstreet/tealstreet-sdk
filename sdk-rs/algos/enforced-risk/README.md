# Enforced risk and Auto SL (`safe-cex-enforced-risk`)

The one implementation of enforced risk mode and the Auto SL maintainer's policy
(TEAL-657, `docs/plans/REALTIME_EVENTS_v1.md` §14–15 in the monorepo). It is pure
(no clock, threads or I/O: callers pass `now`), builds for wasm32, and reaches
the engine only through `safe-cex-algos`' account port (`port.rs` builds the
policy book from an `AlgoStore`). The CLI runs it through the combined wasm
engine (TEAL-751, below). The hosted server links it for the DELEGATED
resident's Auto SL maintainer (TEAL-835, off by default; `hosts/server/DESIGN.md`
"Resident Auto SL"). Every venue family's wasm links it with the algos
(TEAL-836, "On the engine's own account" below); no host calls those exports yet.
Switching the web's maintainer to them and deleting the web's TypeScript happen in
later TEAL-657 rows.

| Module                                                                                  | TypeScript it ports                                                                                         |
| --------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `core/`                                                                                 | `packages/script-api-core/src/order/enforcedRisk.ts` (gate, budgets, Auto SL pricing, entry-stop amends)    |
| `reservations.rs`                                                                       | `enforcedRiskReservations.ts`                                                                               |
| `settings.rs`, `currency.rs`, `walk.rs`, `messages.rs`, `attached_legs.rs`, `venues.rs` | the matching `enforcedRisk*.ts` / `riskCurrency.ts` leaves                                                  |
| `cli_gate.rs`, `port.rs`                                                                | `packages/cli-core/src/order/enforcedRisk/` (`admitGated`, `gateCliAlgoStart`, their book and ledger reads) |
| `js/`                                                                                   | the JSON boundary TS hosts call through the wasm engine (below)                                             |
| `host/`                                                                                 | the web host's `apps/web/src/order/enforcedRisk{Opening,AutoStop,AutoStopState,AutoStopExclusion}.ts`       |
| `host/planned_stops.rs`                                                                 | the web host's `enforcedRiskPlannedStops.ts` and `holdStopAsPlanned` (TEAL-465)                             |

`spike/` is not a port: spike triggers (TEAL-750, `docs/plans/SPIKE_TRIGGERS_v1.md` in the monorepo)
have no TypeScript, so its functional tests are the spec and the parity oracle does not cover it.
`SpikeEngine` is a step machine every host drives (the page and the CLI through the wasm, the
DELEGATED resident natively): it watches last prices, claims a firing (`Step::Record`) and sends
nothing until the host reports the claim landed, then plans one order at a time for the host's own
gated write path. A `close` after a market order waits until the position the host shows has moved.
Its orders and the host's answers count the venue's native size, contracts on some; every line it says counts coins,
an inverse order's valued at the price it was sized at.
The web page hosts it through the wasm export `SpikeEngineHost`; the resident's `SpikeFactory` is a later phase.
A host that takes the account over waits 2 s before it may fire (`TAKEOVER_SETTLE_MS`). A crossing in that time is
kept (TEAL-1331): at its end the rule fires if the move still stands on prices that still arrive, else the trader is told.
If the settings are stale then, it waits for their read as any crossing does and is judged once more when that lands.

`host::lease_key` derives the key a venue account's automation lease is held under (TEAL-750), byte
for byte what the web's `autoStopLeaseKey` returns, so a page, the CLI and the resident contend for
one key. Its tests pin keys the TypeScript produced. The TypeScript copy goes when the web calls this.

`stop_trigger::auto_stop_trigger` is the one choice of an Auto SL stop's trigger source (TEAL-755):
mark wherever the venue's exchange metadata lists it, else none, keeping the venue's default
(after safe-cex `resolveEnforcedRiskStopTrigger`). Hosts send it as `sl_trigger_type`.
KuCoin Futures is excepted (`MARK_UNMAINTAINABLE`): its mark goes stale without an open book, which a
mark stop's amend refuses. The TypeScript resolver
itself has no such exception; the web and the CLI gate each keep KuCoin on last. Coinbase lists mark only
for a USDC perpetual's symbol: its US futures refuse a named source. Auto SL prices still reference last (`ticker_last`), not the trigger source.

`decide_stop_edit` and `decide_opening_amend` judge captured stop terms and resting-entry amends.
Both preserve the TypeScript decisions, including snap prices, capped sizes, cancellation advice
and warning metadata. The `decideStopEdit` and `decideOpeningAmend` parity families exercise
seeded general books and small books with stop-limits, tied prices and partial coverage;
`decideStopLimitCross` draws wrong-side stop-limits moved closer, across their limit or still
short of it, beside an entry they already left beyond (TEAL-493). `tests/amends.rs` keeps
their functional contracts independent of the temporary oracle.

A bigger order needs its own stop to grow with it. A stop on a row of its own counts at its own size, unless the row is
part of the order itself (`follows_its_entry`), and then only while nothing of the order has filled:

| Exchange | Order not filled yet | Partly filled |
| --- | --- | --- |
| Bybit (USDT perpetuals, order and position scope) | follows, checked on the exchange | follows too, checked on the exchange: allowed with `stopFollowsPartFill` |
| Bitget Unified | follows, checked on the exchange | follows too, checked on the exchange: allowed with `stopFollowsPartFill` |
| Bitget Classic | allowed, not checked on the exchange: its stop is on the order itself, as on Unified | not allowed |
| ApeX, BloFin | follows, checked on the exchange | not allowed |
| Phemex | its stop, listed at size 0, is the whole position's, checked on the exchange | the same: allowed with `stopFollowsPartFill` |
| Weex | not allowed, not checked on the exchange | not allowed |

A bigger order also has to pass with its stop row read as any other stop.

The rows alone do not tell these exchanges apart, so a partly filled order takes the strictest answer unless the host,
which knows the exchange and account mode, sets `stopFollowsPartFill` on the edit.

Same-size closer edits also ask the exact venue listing about independent resting
reservations at one known set of terms. Beside an immediate stop, indivisible at-once
fills are interleaved with stops at the reference, preserving each world's relative
fill order, bracket scopes and flat-drop behavior. Split at-once fills, tied partial
fills, unread brackets, shared reservation identities and multi-term reservations stay
outside this proof. The `decideStopCloser` parity family and long/short functional
regressions cover admissions and the stranding refusals that must remain.

A partial stop must still be worth the venue's minimum when it fires (`Book::partial_stop_minimum`, TEAL-1424,
Hyperliquid only). `core/small_stop.rs` judges that against everything that may be open when price reaches the stop,
and the exact listing leaves such books to the walk. A gate sets it from `venues::partial_stop_minimum` on a side Auto
SL does not manage. Where Auto SL does, the maintainer places a whole-position stop, which has no minimum, and only once
a list shows it cancels its own small parts.

The maintenance pass keeps a standing stop up to 5 bps closer to the market
than the target. Clamped targets and pre-entry tightening use tick equality.

## On the engine's own account (TEAL-836)

`host/account.rs` decides an opening and prices one side's Auto SL on the store the algos' port
reads, through the `read_trade` and `cli_gate` book the resident uses. The wasm engine exports them
as `enforcedRiskOpening` and `enforcedRiskAutoStop` (`hosts/wasm/js/host.d.mts`). They decide as the
web gate's `planOpening` and the maintainer's `planSide` do.

- **Memory.** The module keeps one `RiskSession` for every engine, as the web keeps its memory per
  page. Each request refreshes the settings; a new `ownerLifetime` forgets everything else.
- **What only the host holds comes in the request**: its reservation ledger (an opening's answer
  returns it with the resting orders reserved), opening size neither shows (`extraEntries`), its
  farthest-bracket record, the terms of stops with an unsettled amend (`stopTerms`, by id and symbol),
  its in-progress rows, whether the order only opens, and the page's one ownership reader. A plan
  says when that reader's next read is due.
- **Closed trades (TEAL-1071).** Each plan follows the side's trade. The wasm store drops the dates of
  its positions lists, so the host passes `positionsRequestedAt`, `positionsUndated` and `privateLive`
  as it does to the CLI's maintainer. Without them only a position seen to leave the list ends a trade.
  The exports never ask the exchange whether a side is flat.
- **`loosensNone`** covers `SidePlan::loosens_none` and a trade that may be the next one. What else a
  pass holds (backoffs, first-stop reads, unproven fills) is the maintainer's, around the plan.
- **Stops.** A protective stop is priced from its amend record and the venue's own row, never the
  host's row, and protects nothing with neither, nor with only its record once the order list is
  complete. A row listed twice counts once; a closed or cancelled row never holds a leg.
- **Flips** get closing credit only where the web sends reduce-only markets, and a candidate names no
  hedge leg. Outside Auto SL the order's own stop folds into the side's plan (`withOrderStop`).

The caller keeps the unconfirmed-stop latch, algo admission, the wait for unread data, the wording of a
trader's stop on the wrong side (TEAL-1281), the market-minimum refusal and the preview's Full-stop check.

## An order counts once, whatever arrives first (TEAL-1150)

A send, its answer, its fills and the position frames that hold them arrive in any order. While it is unclear
whether the position holds a lot, it counts beside it: twice puts the stop too near, left out puts it past the max loss.

- **`reservations.rs`** is the ledger, matched to the TypeScript case by case. Its rules are in
  `packages/script-api-core/CLAUDE.md`, "Arrivals come in any order". `tests/order_arrivals.rs` plays every order.
- **`landed_fills.rs`** is for a host that reads its book from the store alone, the box resident. Such a book reserves
  the resting rows anew each pass, and used to count what a row showed filled beside the position until the order was
  done. `LandedFills` follows rows, fills and positions and credits a lot only when the position moved by it from a
  known start, or a complete positions read was asked for after it showed. It credits what left the list first, then the
  entries that lose least. Two things it does not prove, so they keep counting until a read: what a row already showed
  filled when the host first saw it, and anything after a gap in the private feed. A venue `fill_event_units` does not
  list is followed by its rows alone. A move or fill still unmatched 15 s after the last change is dropped from the
  match, never credited; a fill of an order that has left the list stops counting then.
  **An out-of-date positions list settles nothing (TEAL-1099)**, though it still reads complete and however long it
  lasts: no 15 s, no credit, no known start. What an order filled keeps counting when it leaves the list, and
  `count_may_be_low` holds every side. Its unfilled part counts too, on its last terms: it may have filled unheard,
  and a row that reads cancelled does not say what filled. The first current list proves what showed before it was asked for.
  Each leg ends its own wait: a row proves it, complete list or not; a missing row only on a list that covers its market, or once the
  exchange's own answer says flat (`ask_due`, `note_read`).
  What a list proves can change with no row changed, and `observe` has to see that too (`list_moved`).
  **While a lot stopped counting that the position has not moved by since it showed, the count may be low**
  (`count_may_be_low`): the side's stop may move nearer, never farther, until the position moves by it, the other
  order's fill comes, a read asked for after it lands, or the side closes. Time never ends that. The resident asks the
  exchange itself where it has such a read; elsewhere the engine's own next dated read proves it. Not covered: an equal
  order from elsewhere whose position update comes after our fill, which looks exactly like our own.
  **An inverse fill without a price keeps its size (TEAL-1448).** A stand-in price sizes it (`fill_native_size`; TS
  `fillNativeSize`), and its price stays 0. As the size is not certain, the side counts as unread until a positions read
  asked for after the fill, which also drops the stand-in's size for the row's own. With no price at all nothing counts
  for it, so the exchange is asked at once, whatever an earlier read waits for. The CLI's ledger does the same; on an
  exchange it can't ask for a fresh read (KuCoin, MEXC), the engine's own dated reads confirm it, whichever way the
  position went: `positionsRequestedAt` in the wasm host's `health()`, compared with the fill's time on the same clock
  (`engineTime()`), never `Date.now()`. That date is up to one poll old, so it takes the second poll after the fill.
  **An opening order in the CLI waits until the last fill's size is confirmed (TEAL-1450)**, 2 s at most
  (`awaitCliFillSizes`). After that the stand-in's size counts, and a fill nothing sized refuses the opening; a
  refusal or a cut then says the size is not confirmed yet. Closes, cancels, stops and take profits never wait, sent
  reduce-only or not.
- **The CLI** keeps the ledger itself, so it passes no `LandedFills`. Its gate opens a send's fill journal from the position
  the store proves (`reserve_from_proven`), and its Auto SL reads the same ledger. It holds a loosening more simply than
  the web and the box: any fill it hears holds it until the position moves by it, a read asked for after it lands, or the
  leg is flat (`unprovenFills` in the maintainer's view). That can hold a stop a second or two longer, never less.
  A list a stream gap may have outdated (`TradeRead::positions_stale`) proves no size, zero or not (`proven_legs`,
  TEAL-1180): it opens no journal and releases nothing. `cli_ledger` holds the rest of the box's out-of-date rules over
  reservations (TEAL-1099): a gap forgets every journal's starting position, an opening row that leaves in it is reserved
  for its unfilled part, and the first current list settles each leg it shows by itself, proving only what was heard before.
  The host names the held sends (`CliLedger::held`), and a refusal or a cut they cause says so (`messages::counts_held`).

An order and its fill must also be on the same ledger leg, or each counts beside the position (TEAL-1266). `is_hedged_trade`
is the one rule for both (web `isHedgedTrade`): a listed hedge row, else the leg the ledger holds on the symbol, else a listed
one-way row, else the mode the account reports (`TradeRead::account_hedged`). The gate and the CLI's live book call it, and
the CLI asks it for a fill's leg through the `isHedgedTrade` op. The resident reserves on a fresh ledger and books no fill on
a leg, so it reports no account mode.

## Parity: the TypeScript is the oracle

Until the TypeScript is deleted, every output must match it exactly: floats bit
for bit, strings byte for byte, and members present or absent exactly as TS
leaves them (JSON drops `undefined`; `null` is kept). The workspace crate `safe-cex-num` holds
the JS number semantics (`Math.max` NaN propagation, `toFixed`/`toPrecision` ties, `String(x)`)
the `@tealstreet/math` step rounding and the safe-cex `sizing.ts` conversions this crate calls;
its `Market` implements `safe_cex_num::sizing::SizingMarket` for the latter.

`tests/parity.rs` spawns `node --import tsx parity/oracle.ts` from the repo
root. The oracle draws each family's cases from a fixed seed, runs the real
TypeScript on them and prints one JSON line per case. The tests run every case
through `js::call` (what the wasm export runs) and fails on any divergence, or
on a family that one side runs and the other does not. No case or expected value
is stored anywhere: add a family to `parity/*Families.ts` and give it a runner
arm in `src/js/*.rs`, and never copy an expected value by hand. The tests hold
only the oracle spawn and the comparison (`tests/parity/diff.rs`).

The families are split over several tests by `parity!`, each with its own oracle
run, because CI stops a test after 120 s. Add a new family to one of them, and give
a slow one a test to itself. `every_family_is_compared` fails for a family the crate
runs that is in no test or in two, and `the_oracle_draws_every_family` for one the
oracle draws that the crate does not run.

The CLI gate's TypeScript is gone from cli-core (TEAL-751), so `parity/cli/` keeps
it as it shipped, as the oracle of `cliFamilies.ts` only. Change it only together
with `cli_gate.rs`, for a deliberate change of the CLI's rule. It is deleted with
the TEAL-657 TypeScript cutover, together with the rest of the TS oracle.

```
cargo test -p safe-cex-enforced-risk --test parity -- --nocapture
ENFORCED_RISK_PARITY_ONLY=autoStopPrice,autoStopOpening   # some families only
ENFORCED_RISK_PARITY_SCALE=4                              # more cases per family
ENFORCED_RISK_PARITY_SEED=1                               # another draw (default 657)
```

The oracle also reruns every case whose book has `autoStopLoss` without it
(`parity/autoStopInvariance.ts`, TEAL-615) and fails if more than the wording
changed, or if a flagged answer offers `addStopAt` or asks the trader for a stop.

When a divergence comes from an input no host can produce, fix the generator
and say why in a comment there. Never loosen the comparison.

`autoStopOpening` also draws scaled TEAL-736 books with trader brackets or partly
filled entries and large, sometimes multi-leg adds. A no-fit refusal names its
bound only if even one lot per leg fails there with every bracket tightened;
blaming the full request would misidentify a stuck bracket as an entry bound.
Diagnostic books project reserved entry brackets too and retain reservation identity;
admission never moves those reservations. Exact worlds accept repeated evidence of
one resolved bracket and reject distinct alternatives. An entry shown
only by a child stop row, or with two distinct known stops, keeps its own terms, as the
hosts' sends price it.

**The web host's oracle lives in the monorepo.** Its TypeScript (`apps/web/src/order/`) is not on this
mirror, so `tests/parity_web.rs` runs `parity/web/oracle.ts` from an NX checkout named by
`ENFORCED_RISK_NX_ROOT` and holds `host/` to the real web modules the same way: the opening decision,
ownership, `coreBookOf`, `autoStopOptionsOf`, `pastMaxLossAlone`, the owned record and the maintainer's
holds over seeded clock sequences, comparing message keys and params as well as text.

CI runs it on every SDK PR in `.github/workflows/nx-integration.yml`, against NX master with the PR
overlaid, through `harness/run-all-checks.mjs` like every CI cargo test. Elsewhere its checks are `#[ignore]`d,
and run without `ENFORCED_RISK_NX_ROOT` they fail rather than pass. There is one test per family, and the
maintainer family runs as four shards (`ENFORCED_RISK_PARITY_SHARD=k/n` in the oracle) so each stays under the
120 s per-test cap. `web.restingEntryStop` is the same maintainer drawn around resting entries, and `web.restingMaxLoss` around one on a flat side whose balance moves. `web.coinbase` is the maintainer on Coinbase alone, whose venue refuses half the cancels; each of its shards must still move, shrink, clear and take back a stop. `web_families_match` holds the oracle's family list to `FAMILIES` in both directions. `web.plannedStops`
runs 20,000 random commands (400 cases of 50) through the web's planned-stop rules and `host/planned_stops.rs`,
comparing the planned stops, closed sides and warnings on screen after each. Its frames go through the web gate's own
reconcile, on lists that may be unread, incomplete or out of date. The test holds the count at 400 and fails when the
draws stop reaching an answer to a placement or an effect of a frame (`PLANNED_REACHED`). The oracle's stderr and the full divergent cases go to files under `target/tmp/enforced-risk-web-parity/`, never to
the log, because CI runs in a public mirror's job and the oracle is private NX code. The log
lists every divergent case with where and how it first differs, never the values, so two runs can be compared. The shared core resolves
from the checkout that holds this crate, so that checkout needs its own `yarn install` as well as the NX one:

```
yarn install   # at this checkout's root, then:
ENFORCED_RISK_NX_ROOT=<nx checkout with node_modules> \
  cargo test -p safe-cex-enforced-risk --test parity_web -- --include-ignored [web_maintainer]
```

`ENFORCED_RISK_PARITY_SCALE` and `_SEED` work as for the mirror tier. Each case starts with an empty diagnostic
ring: `autoStopTelemetry` only records, but the ring re-redacts all of its entries on every write.

**The five slowest families run a sample by default (TEAL-1213).** At their full 200-600 cases, `web.maintainer`,
`web.blofinSlot`, `web.closedTrade`, `web.savedMaxLoss` and `web.lateReplacement` took 60 to over 120 s a test on slow CI runners, and
the cap then stopped the run. Each now draws its `sample` in `oracle.ts`: the first cases, plus `keep`, later ones CI has
named as divergent or that catch a broken rule. When a case outside the sample finds a difference, add its id to `keep`.
After changing `host/`, run them all, which no cap limits outside CI:

```
ENFORCED_RISK_WEB_RUNS=600 ENFORCED_RISK_NX_ROOT=<nx checkout with node_modules> \
  cargo test -p safe-cex-enforced-risk --test parity_web -- --include-ignored
```

A change to the web TS in NX is caught by the next SDK PR's run. NX's own path-filtered job for that direction
needs this crate imported there first, so it lands after the import (TEAL-657).

`host/*_tests.rs` are functional tests ported from the web suites, each naming the TS test it comes from.

### An opening is not held for its stop (TEAL-1049)

`decide_enforced_risk_opening` judges a send and a preview alike, on the book with Auto SL's stops where
they go once the order is sent, moved yet or not. A side whose first stop has not shown yet counts it as still
to come, except where the venue's engine places none by itself (Orderly), where the trader's whole stop
holds the slot, or while a stop's owner is unknown.

A move that fails is the maintainer's to finish: it warns and emits `Event::RetryAfter`, 2 s after the first
failure and doubling to 60 s, which a host keeps on a timer of its own: the side's other recheck can be 180 s away, and must neither hold a
retry back nor be lost to it. A refused first stop asks for one too, as
on the web: that pass sends nothing, since the refusal has its own backoff. The wait ends with the trade: a side seen to open or close, or a symbol with
nothing left on it, starts over from 2 s and emits `Event::CancelRetry`; so does turning Auto SL off, which a
host reports as it lands (`follow_move_retry_settings`). A trade
closed and reopened too fast to be seen flat still keeps the old wait (TEAL-1063 is that gap for a refused first
stop). Once a move lands its warning goes, and a stop still refused is warned about in its own words,
kept on its backoff. A replacement with
no answer warns `auto_move_unanswered` and keeps the warning until the stop rests or the side is flat.

**Every pass waits for a refused move, not only the retry** (`move_holds`, TEAL-1176; the web's `moveRetries.held`). The
stop whose move or resize was refused is left as it is until that move's own wait ends, while its warning stays; the side's
other stops are still moved, and none stretches another's wait. A stop's price moves and resizes are held apart (`move_key`):
a refused resize never holds back a price move. Hosts run a side's earliest `Event::RetryAfter`. A side with no stop is still sent one at once, and so is a tighter price, or a bigger size, once the
position has grown since the refused one was asked. An opening's tighten never waits.

**A refused stop says what the position is left with** (TEAL-626; the web's `stopRefusedMessage`). "The current stop is
kept" (`auto_move_failed`) is said only where one is listed, or the side is not known open. An open position with no loss
stop listed, or whose only stop the refused write took away (`FailureFields::unprotected`, or the SDK's wordings in
`says_stop_gone`), is told it has none (`auto_part_uncovered`); a send of unknown outcome says only that no new stop is
confirmed (`auto_place_unconfirmed`). A refused new stop beside a listed one was never a move, so it says the new one could not
be placed (`WriteFailure::of_placement`, `auto_place_refused`). An entry's own stop that would not move says nothing of the side's
(`WriteFailure::of_entry`). Extras not cancelled say so (`auto_extra_stops_kept`). A wait repeats the words of the
refusal it holds. A venue's reason loses its final full stop (`Param::reason`); the web's other cleaning of it for a
toast is not ported, and each host scrubs its own.

**An own stop that reads `updating` still protects its side** (`moving_stop_step`). OKX accepts a move before its row shows it, so for a
moment the list has no open stop. No other stop is placed while the updating one covers the whole position at the auto price or nearer,
judged where its accepted move put it, else where it is listed; one that covers less holds nothing. After 5 s (`MOVING_STOP_WAIT_MS`), or if its
row vanishes, the orders are read once (`Action::ReadOrders`) and that list decides. A stop it still shows updating, near enough and
whole, stands with no second wait or read until its row changes or it is moved again. If the read fails, the pass carries on: the resident,
whose executor proves no read, then still waits for its own read before a first stop. While it holds, nothing is backed off from or
recorded as unprotected.

**On BloFin, as on Bitget, a stop and take profit from one order share one size** (`pairs_share_one_size`, TEAL-1571). While the
position is open, such a stop is never resized or cancelled; what it leaves open gets a stop of its own. BloFin may leave own stops resting
after a close (`may_leave_stops_after_close`), and one would close the next position at the old price. So one that still rests 3 s on a
flat side is cancelled, but only after `Action::ReadPosition`: a host answers `Done` only where the exchange itself, asked after this,
shows the side flat, because the position list may not show one that just opened. Nothing is remembered for it, so a restart changes nothing.

**A side has one recheck, and its earliest wait wins** (`Event::RecheckAfter`, TEAL-1086). A host never lets a later one put off a
nearer one, and nothing cancels it, since another wait may rest on it. In turn every pass, as it ends, asks again for the waits it may
have returned on without asking (`rearm_waits`: the hold for a sent stop's row and the refusal backoffs), because a nearer wait may have
used the recheck up. A new kind of wait asks on every pass or joins that list.

Bybit refuses every move of a part-filled entry's stop until the entry fills further, completes or is cancelled (TEAL-1086).
After that refusal the move is not sent again until the entry's filled size or status changes; the warning stays, and the side's own
stop is still placed, moved and retried. The other half of the web's TEAL-1086, `settlesAll`, has no twin: it clears the web's records of
stop moves in flight, and no host of this crate keeps any.

An add that needs a resting entry's attached stop moved is refused where no pass can move it (TEAL-1004), since the
order would be out before its stop could follow. `venues::attached_stop_held_by` is script-api-core's `attachedStopHeldBy`, which
carries each venue's reason; the `venues` and `web.attachedStopVenues` parity families fail if a copy differs.

Some venues' engines refuse an entry that carries a stop loss (TEAL-1038): `venues::entry_stop_refused_on` and
`market_entry_stop_limit` are script-api-core's `entryStopRefusedOn` and `marketEntryStopLimit`, compared by the `venues` family. The
CLI gate sets the book's `entry_stop_refused`, so a resting opening there refuses `RestingNeedsStop` even with its own stop, and refuses a
market opening past the limit, both before anything is reserved. A book without the field decides as before.

**Coinbase refuses every stop amend, and its US futures do not enforce reduce-only** (`venues::cannot_amend_stops`, TEAL-1103,
the web's TEAL-1074). The side's own sized stops count as one (`own_parts`). Grown: one more stop for the missing size, before any
price move. Shrunk or moved: a new stop, then the old one's cancel. Closed: its own stops are cancelled, only on a side this host
saw open (ruling D4), never a resting entry's. An old stop that refuses its cancel is cancelled once more after `Action::Pause`;
then, on US futures, the new one is taken back only where `Action::ReadOrders` proves the old one covers as much, as near. A host
that cannot prove a read answers `Failed` and keeps both. With `arriving_by_id` (the resident) an old stop is cancelled only once a
current order list shows the side as covered without it, at the auto price or nearer; the web cancels on the acknowledgement.
`Action::PlaceStop::replaces` names the old stop, which the engine needs to accept a second full-size one (TEAL-1122). A host that
hears the new one fill first says so (`note_replacement_filled`): the old one is cancelled before anything else on the side, open or
flat, with no settle wait. Untested on a live account.

**Where a stop is moved by placing a new one (Hyperliquid, Bitrue), an accepted answer never proves the new one rests**
(TEAL-1087): Hyperliquid answers the same for a stop that fires at once and is never listed. The old stop is cancelled only once
the order list shows the new one, by its id, its client id, or its price and size (id match and wait shared with Hyperliquid's own
stop amend in `safe_cex_engine::stop_move`). Not shown 10 s after the send on a current
list, the old stop stays, one warning is shown, and nothing more is sent for that price and size; a changed target may send again,
at most `MAX_UNSEEN_REPLACEMENTS` per old stop. A late one still settles it. A new stop farther than both the old one and the auto
price, or covering less than the smaller of the old stop and the position, never takes its place. Shown late and farther it is
`unneeded`: never moved, counted or kept as the side's stop, and cancelled only while other listed stops, at least as near, cover
the whole position. One right by price that rests too small counts as missed and keeps its record, or it would be sent again without
end. No such cancel goes out on an out-of-date list; a refused one waits 2 s, doubling to 60 s, says so and
holds up nothing else; the wait ends when the position or the side's own stops change (`side_now`, never a status). The old stop's
own refused cancel follows the same rule (`cancel_not_taken`). One the venue answers with "no such order" warns nobody; that one, and
one of unknown outcome, is not sent again before an account order list asked for later shows the stop (`awaits_order_list`). The
resident's engine proves no orders read, so there only the next such list ends that wait. A cancel still owed is dropped if the new stop is gone: an open position keeps its old stop as any other, and
a closed trade's goes through `clear_leftovers` with its guards (`owed_cancel`). Over the max lot Bitrue's engine makes several stops
of one: all must show, their sum is compared, and they count as one when the side is sized (`engine_splits_stop`).
Of such parts, and of WOO's, one the position no longer needs is cancelled only while others at least as near the market cover it
(`surplus_parts`). A host with
`arriving_by_id` follows the same path on Coinbase too, takes a row by its price only when it already knows it as its own, and
cancels only on a current order list (`replacement_covers`). `web.lateReplacement` draws all of this: rows that land late, in parts,
too small or never, and cancels often refused.

**On Hyperliquid one whole-position stop takes the place of all Auto SL's own sized ones** (`gathers_own_stops`, TEAL-1205, the
web's `gathersOwnStops`): each buy brings its own stop, and moving them one by one took many writes. A stop that has to move is
replaced by one of size 0; while that one is on its way, or was never shown, no other old stop sends its own (`gathering_for`).
Once a current list shows it, the stop it was placed for and every other own sized stop it covers at least as tightly go in one
cancel (`gathered_with`). Never cancelled: the trader's stops; any sized one while an opening of the side is sent and not known
to have filled (`Adds`), as its own stop may be listed first; and a nearer one inside the 15 s hold, or while
the side may not be loosened (`loosens_none`, `count_may_be_low`, `may_gather`). While the positions list is out of date only
the replaced stop goes; the others wait for a current one (TEAL-1099). An algo's
rest does not count as an add, or a TWAP would hold them all. A stop already at the right price is not replaced to change its
kind. A refused or unknown placement changes nothing. `web.gatheredStops` draws several own stops beside buys on their way;
`web.repeatedAdds` plays the nine rounds the web pins, then drawn ones, against a simulated venue with late lists and answers. Its
oracle throws if the web itself leaves the side bare, cancels early, or does not end on one whole stop at the max loss.

A nearer whole stop never waits for a farther one no list shows yet (TEAL-1441, the web's `onlyFartherOnTheWay`): it goes out
beside it, three on their way at most, and a refused one waits as any refused move. So several whole stops may rest for a while.
The side keeps one (`keep_one_whole`): the farthest of those at the auto price or nearer, else the nearest. The others are extras
that go in consolidation, never moved, or each would send one more. A host that finds two at its first look holds
loosening for 15 s, since the host before it may have just placed the nearer.

A move the venue accepted and that never shows is told as well (TEAL-1080): 15 s after the side's stop is first seen past the auto
price with nothing left to send (`Event::CheckPastLossAfter`), it warns `auto_stop_past` and retries like a failed move.

A resting entry's stop never holds up the position's own (TEAL-1076). `AutoStopState::is_resting_entry_stop` is the one test
for such a row, not `parent_id`: KuCoin lists it as `<entry>__stop_loss` with the entry's client id, Hyperliquid as a sized stop
with our tag that names no entry, so every own sized stop there counts while an own entry rests. The entry counts while it is
open, creating, updating or canceling, so pass the full order list. Where `venues::leaves_entry_stops`, a pass skips the row, does the side's own stop, and
warns only while the row sits past the auto price. Elsewhere a refused move of one is raised after the side's own stop is done.
The "resting before this send" snapshots keep to `is_attached`: a row that names no entry outlives it, and must not be taken for
the stop just placed.
The reason is the venue's only where the same order goes through once those stops could move. The web applies it to a
send no row shows yet as well, and to an order with the trader's own stop; both rest on the unported parts below.

**The CLI is the one host that calls `decide_enforced_risk_opening`** (`js/`, TEAL-751), and it differs from the web on
purpose: it moves the side's stops first and sends the order only once they rest there, where the web sends the add first
and moves the stops after (TEAL-1004, TEAL-1049). A move that fails or never shows refuses the order, so no add is judged on
a stop that did not move. The order waits for the venue's answer; that is the price.

Not ported, because they rest on the web page's own memory or I/O:
deciding on the stop where it rests after a failed move (`isStopMoveFailed`, `autoMoveStuck`), a first stop held
back (`isFirstStopHeldBack`), the page's sends that no row shows yet (`isAutoStopSend`), an order with the
trader's own stop (`autoStopFollows`), the 15 s answer deadline, the orders read after an unknown answer, and
the hand-over to another session. A host that sends openings before its stops move needs the first four. The first matters most:
without it, every add after a failed or timed-out move is judged as if the stop had moved, so several adds
together can risk many times the max loss.

Host messages are `host::messages::RuntimeMessage`: the web's `trade.enforced-risk-runtime-*` key, its
params, and the English default, so a host translates them as the web does today.
Every size in them goes through `native_size_text`, the web's `nativeSizeText`: coins, the quote currency on an inverse
market, contracts only for quanto. Never print a native size on its own.

## The JSON boundary (`js/`, TEAL-751)

TS hosts run the crate through the combined wasm engine (`sdk-rs/hosts/wasm`,
feature `enforced-risk`): `enforcedRiskCall(op, input)` is `js::call`, and the
`AutoStopMaintainer` class wraps `js::maintainer::Maintainer`. Every parity family is
an op by its own name; the host ops (`cliAdmitOrder`, `cliAlgoStart`,
`cliGovernedAccount`, `reservationOp`, `legPositions`, `isHedgedTrade`, `isWorkingOpeningRow`,
`withEnforcedRiskDefaults`, `tagAutoStopClientOrderId`) and the maintainer's methods
are documented in `sdk-rs/hosts/wasm/js/engine.d.mts`. Non-finite numbers travel as
`{"$f": …}` both ways. The adapters live here so they are tested natively
(`js/tests.rs`); `hosts/wasm/js/enforced-risk.test.mjs` feeds every oracle case to the
built wasm with the same comparison.

The maintainer replays the web host's call order: an account round runs
`begin_account_round`, plans every side before any applies, then answers one write
at a time; a tighten is `tightenAutoStopBeforeOpening`'s state machine, its waits
returned to the host as `{wait}` steps. Timers, leases and the venue calls stay the
host's.

`admitOrder` prices an opening on the book as the tighten leaves it, the side's own stops already moved. A host that
ran no tighten and moves no stop (a one-shot CLI command) sends `stopsStay: true`: the admitted order must then also
fit the side's frozen max loss with every stop where it is (`fits_with_stops_as_they_are`), or it is refused.

### Auto SL telemetry (TEAL-631)

`host::telemetry` records every Auto SL decision, write, lifecycle event, unprotected window and gate
refusal, so a support engineer can say why a position had no stop or why an add was refused. It only
records: nothing in it changes what the maintainer does. The maintainer emits each record as
`Event::Record`, beside its other events, so every host reports the same records through its own
existing diagnostic path. No host builds them.

- **Shape.** An `AutoStopRecord` serializes to NX `autoStopTelemetry.ts`'s `AutoStopRecord` JSON
  (`account`, `exchange`, `symbol`, `side`, `at`, `type`, ...). `diagnostic_line()` is the one
  `auto-sl <type> key=value` text with dotted keys and no braces. A host logs that line.
- **Decision.** The plan's core answer, how its price was reached (`maxLoss`, `liquidation`,
  `venueBand`), position size and entry, max loss, committed loss (left out when unbounded), stop
  state, buffer and stop count. A decision is recorded only when it changes: a mark tick, a
  balance-driven max loss or a moving liquidation clamp is not a change.
- **Writes.** Each place, replace, amend, resize and cancel is recorded as `sent`, then `acked`
  (with ids), `rejected` or `unknown` (with `SendResult::Failed`'s `fields`: outcome, kind, SDK
  cause code, venue code), or `accountChanged`. A refusal's backoff is recorded as `retryScheduled`.
- **Lifecycle.** `tightened` and `loosened` (from and to), `resized`, `adopted` (a stop the
  maintainer did not place, once, even when it leaves the maintainer's stops and comes back),
  `stopGone` (gone without the maintainer's cancel: the venue cancelled it, it triggered or it
  filled) and `warning`. Stops are observed only on a loaded, current order list: one still
  loading or stale records nothing. A stop that closed the whole position before the next round is
  recorded gone as its side is forgotten. A resident adopts no stop it placed, restored or was
  delivered the id of (`resident_knows_own`), and a host tells the records of an amend the venue
  answered with a new order (`note_stop_replaced`), so that is neither gone nor adopted (TEAL-1036). Nor is a stop Orderly
  rebuilt that a resident followed (TEAL-1005); one that does not come back is told gone only once the
  rebuild wait (`PUT_BACK_MS`) ends.
- **Unprotected windows.** An open side with no working standalone loss stop starts a window with
  its reason: the core's, `placementRejected`, `moveFailed`, `awaitingConfirmation`, `placing` or
  `balanceUnread`. An order list not loaded, or stale and still waited on, starts none and holds back
  an open one's report until a list can be read again (TEAL-1036), so a report can come up to
  `ORDERS_WAIT_MS` (15 s) later than the 20 s below.
  It ends with `stopLive`, `flat`, `inactive`, `excluded` or `handedOver`. A window still open after
  `UNPROTECTED_REPORT_AFTER_MS` (20 s) is recorded `overdue` once per episode, carrying its decision
  and the last venue error. The crate has no clock: the host calls
  `MaintainerState::check_unprotected` from its timer (`next_unprotected_overdue`), and
  `end_unprotected_windows` when it stops maintaining an account.
- **Gate refusals.** A failed pre-entry tighten records the refusal with its candidate decision.
  A host's own gate records its refusals with `record_gate_refusal`.
- **No secrets.** Venue and warning text passes `safe_cex_engine::diagnostic::scrub` and is cut to
  300 characters before it enters a record. The account in a record is the host's label, never a
  credential. A host's Sentry event carries closed fields only.

The server's resident (`hosts/server/src/resident_auto_stop.rs`) journals every record and sends
one `resident_auto_stop.unprotected` Sentry event per overdue window. The web keeps its own
`autoStopTelemetry.ts` until it runs this crate's maintainer (TEAL-657), and then forwards these
records instead.

### Auto SL add sizing

For an add to an open position, Auto SL caps size using a stop at least
`minStopDistancePct` away from the current reference price. The field is
optional in enforced risk settings and in governed account overrides. Missing
or invalid overrides inherit the global setting, and the effective default is
0.5%. Values must be greater than zero and less than 75, Auto SL's band
(`MAX_MIN_STOP_DISTANCE_PERCENT`, TEAL-844). When the floor falls
between ticks, the stop rounds away from market. The max-loss and liquidation
checks still apply, and closes and reduce-only orders bypass add sizing.

Where no whole lot fits under the floor, and the smallest size fits without it, the
opening carries `minStopDistancePct` (TEAL-844): on `noFit`, or on the gate's
trade-room `refused` at the floor's own price, where the floor puts the open trade
past its max loss. That `refused` is still decided on the real book, the trader's
stops put back, and the host words it `auto_no_fit_distance` only where the gate
refuses there. A floor `noFit` is final and worded the same; without the field,
`auto_no_fit` and the gate's own wording stay. Either way the host first checks that
one lot fits on the real book with its stop one tick past every entry the search walks
past (`auto_stop_entry_prices`: working entries, extra entries and the order's legs),
so a resting entry deeper than the order cannot hide the floor (TEAL-858).
Where one lot fails without the floor too, `noFit` carries `blockedBy` instead (TEAL-736): the
market or the deepest entry binds, and the two fields never appear together. The host words the
floor first, then `blockedBy`.

The seeded Auto SL parity cases explicitly use the legacy tick bound. Both
harnesses (`tests/parity/legacy.rs` and the wasm test) put a positive distance
small enough to leave that bound in force on the case they hand to `call`.
`call` itself is the production op and always applies the real floor.
The `autoStopOpeningFloor` and `autoStopPriceFloor` families keep the floor live
(TEAL-828): default, configured and invalid floors, with the reference set so the
floor lands exactly on a tick or between ticks. They compare the floor price, every
result field, and `minStopDistancePct`, which is present only when the floor
lowered the admitted whole-lot count. At the default seed and scale the suite
fails if a draw stops reaching any of these: a floor-caused cap; an at-floor size
that keeps its lots; a cap on a tick or between ticks; the short-side reference
2.2 at tick 0.001, whose floor is 2.211; a floor past a learned venue band; a
floor past the liquidation buffer; or a no-fit or a refusal that names the floor
(TEAL-844).

Floors beyond the venue band or liquidation follow the TypeScript. The band
clamps to the floor. An add that fits its max loss at the floor, but whose
floor lies past the liquidation buffer, answers `liquidation` and is not sized
down. An add too large for its max loss at the floor is a `noFit` first and is
capped as usual.

### Auto SL distance refusals

A stop the venue refuses for its distance (`auto_stop_refused_for_distance`) is
re-priced as the web's TEAL-643 maintainer does (TEAL-971). The refused price is
held, warned as any refused stop, for a backoff doubling from 10 s to 180 s with its
own recheck, then sent again. A refusal that teaches a nearer band
(`auto_stop_move_after_refusal`, bps from the reference) lifts the first-stop
backoff and re-plans the same `SidePass`, at most `MAX_REPRICES_PER_PASS` (4)
times, recording `repricedToBand`. On a host that reads before a first stop (TEAL-1002),
a re-priced first stop waits on a new orders read, as the refused one used its own up. The band lives in `AutoStopState` per
account, symbol and side and rides every book through `with_frozen_max_loss`, so
the gate prices inside it too. It is memory only. The band, the refused prices and the
last sent price are forgotten when a pass finds the side flat, when Auto SL stops
managing it, or when its symbol holds nothing on complete positions and current orders
lists, since a filled stop leaves no side for a pass to see flat. The web maintainer family answers some writes
with distance refusals, so the two hosts are held together.

A whole stop the order list shows and then loses within `WHOLE_PENDING_MS` of its placing is not placed again before
that time is over, where no read can prove it gone (KuCoin, TEAL-1543; `lost_stop_left`, only with `arriving_by_id`). One
listed as ended, cancelled here or of a closed position is replaced at once. The web app's own maintainer has no such wait.

### A resting entry's max loss

While only entries rest on a side, their own stops keep the max loss the entry was placed at; a balance
move never amends them (TEAL-633). The rule and its cases are the web's (NX `apps/web/src/order/CLAUDE.md`):
a side not proven flat freezes too without touching an open trade's record, a percentage max loss is read
without the walk when the walk cannot price the entries, and an opening the live book holds, in its
`extra_entries` or its own rows, counts as an entry until the venue's list shows it.
The record is dropped only once the order list and the positions list are both loaded and up to date and show
neither the entry nor a position: never while either is out of date, and never because time passed (TEAL-1099). An
entry such a list missed is then still at its own stop when it shows again. A list can come up to date
with no row changed, so a host that wakes only on rows runs a round then too (`both_lists_current`). The web does the same.
`host/flat_side_tests.rs` holds the cases, and `web.restingMaxLoss` replays them against the web: the balance
moves, the entry is resized and repriced, positions go incomplete and the order list goes out of date (TEAL-1011).

**An out-of-date positions list proves no side flat** (`side_open` answers `None`, TEAL-1099), whether the side has no row
there or one at zero, and however long it lasts. Until the next current list an exclusion or a pending one stays, a stop
the exchange may put back is still waited for, the side's own legs stay ours, its unprotected window stays open, no
leftover stop is cancelled, and the resident keeps a held write and a side's "already told" mark (`proven_flat`).

**Nor does it prove a side open**: a position it shows is `side_open` `None` and `side_shown` true, as in the web
(NX #12522). That is enough to place a missing first stop, to move one nearer and to grow one, all at once. Nothing is
loosened (`SidePlan::loosens_none`), a working entry's own leg included since it may already protect what filled. Nothing
is sized down or cancelled as an extra. A replacement sent again is at least as large as the stop it replaces, and that
stop is not cancelled for a smaller one.
A pending exclusion is not judged, and the position freezes a max loss only on a side with no record. The first current
list runs a round, which does what waited; the resident runs one too when only the positions come up to date.

No unprotected window opens for such a position, as in the web. The log says once that it has no live stop
(`LifecycleEvent::NoStopOnStaleList`) and once that the list is current again (`PositionsCurrent`); both are Rust only.

The wait on an out-of-date order list, for everything but that record, is the web's (`staleOrdersWaited`): 15 s, counted apart while the
private connection is up and down, and started over once by an outage that long or by a drop after a
steady minute. The host tells the connection with `note_connection`; without it the wait runs on the
clock alone. A host that runs no round on every frame runs one when the wait ends
(`stale_orders_wait_ends`). It never holds BloFin's `102114` over to the next trade: that refusal ends with
its position, once the positions prove the side closed, however old the order list is (TEAL-1011): a complete list
without it, or a row for it at zero, complete or not. The next trade's own refusal then starts with no delay built up.
Nor does a stop that was sent and never listed: its 10 s wait (`WHOLE_PENDING_MS`) ends with the position it was sent
for, on the same proof (`end_closed_waits`; web: `endClosedWaits`). A stop sent for an entry is still waited for,
because its side is flat all along. A side merely missing from an incomplete positions list ends neither hold; a web
without tealstreet-next #12532 drops BloFin's there.

**Two things have the orders read at once, whatever else reads them (TEAL-1011):** a trade that begins on an out-of-date
order list, where the stop shown may be the last trade's, and BloFin's `102114`, which says a stop rests. A host that
reads orders (`reading_before_first_stop`) gets an `Event::ReadOrders`: 3 at most, 3 s apart, under one `read`, until a
list read since shows (`ask_wanted_orders`; web: `askWantedOrders`). The stop shown still counts until then.
An entry price that keeps moving never starts the 3 asks over: only a current list or a proven close does.
Each refusal may ask 3 times of its own; the refusal's backoff spaces them. A read that is covered, or that the venue
cannot prove, ends the asking early.

### A closed trade's max loss

An open trade's frozen max loss ends when its position closes, so the next trade on that side is priced from its
own balance (TEAL-1071), also on an account whose positions are never proven complete. **Only proof of a close ends
it**: never time, what was sent from here, or a failed read. Dropping an open trade's record would freeze it again at
another balance. The rule is the web's (`host/closed_trade.rs`, NX `autoStopClosedTrade.ts`).

"Complete" is per market here and in every rule above (TEAL-1258): a list that names all it misses
(`Store::positions_complete_except`) covers each listed market it doesn't name (`StoreView::positions_cover`, the web's
`listCovers`), so a position on a market the SDK doesn't list holds back no other. The proofs in full:

- A position this host saw is missing from a complete and current positions list, or shows there at zero, whatever the
  order list says. Its leaving any other list proves nothing (TEAL-1258): a list that is not complete may lack a row it
  could not read, and one that is out of date may be older than the trade (TEAL-1099). The exchange is then asked at once,
  and again when an out-of-date list is current.
- The exchange answers that the side is flat (`take_side_asks`, `note_side_answer`). It counts for the record it was
  asked about, though a row shows by the time it arrives. `Open`, `Unlisted` and a failed read keep the record; the
  host asks again after 15 s, doubling to 5 min.
- A complete list without the side, on a live connection: the private one is up and neither `ordersStale` nor
  `positionsStale` is set, since a list read across a gap can miss a trade (TEAL-1099). A record held before this engine read its first list ends with
  the first one asked for since, as after a restart. One that came later needs a list that lands 2 s or more after the
  side was first seen empty, since an exchange can lag a trade that just opened, and that was asked for after the record
  came or the row was last seen (`positions_requested_at`). A stream's list has no such date (`positions_undated`).

A list whose balance is unread counts as unread: a restarted Hyperliquid engine publishes an empty one.

Until a proof arrives, a side with no row is unsettled (`closed_trade_unsettled`): openings use the max loss set now.
Its stops may move nearer, never farther, and that hold (`may_be_next_trade`) stays after a row shows, with no time
limit, because the row may be the next trade's. A stop placed or resized meanwhile goes no farther than Auto SL's own
nearest stop there (`held_stop_price`). With none resting, the first one takes the smaller of the frozen and the
current max loss (`first_held_stop`), or the frozen one where no stop fits the current or where the current is a share
of a balance that is unread or no finite number, which prices as 0. A working entry's own leg is
not held and does not count as resting: it follows its entry. A leg that names its entry is told by that entry's row, one
that names none (KuCoin, Hyperliquid) by `is_resting_entry_stop`. The hold outlives unread lists and, through
`trade_memory` and `take_on_trades`, an account rebuilt on a new engine.

The host calls `follow_closed_trades` when the settings arrive, before any list too, on every frame that brings a
positions read or changes rows, what is loaded or the connection, and asks at `closed_trades_due`. Rust only, since a
resident shares the account with a page and cannot save settings: only the writer asks the exchange, and only where the
venue has the read; one read answers every side that waits; and a record it knows ended is dropped again from each
delivery that still carries it. `note_auto_stop_trade` and `forget_frozen_max_loss_beyond` drop resting entries'
records only.

**Known limits**, all but the last keeping the record: a venue without the read, on an account never proven complete,
keeps every trade that closed; the next trade there keeps its max loss, with its stop held as above. So does one that
opens before the next complete list, on such a venue whose list a close leaves incomplete, and one
whose next trade fills before the exchange was asked. A trade closed and reopened between two frames, or unwatched,
looks like one trade. And the hold is memory: a host that restarts and finds the row in its first list has no doubt to
hold on to, so that stop may then move to the record's max loss.

`host/closed_trade_tests.rs` holds the web's cases and the `web.closedTrade` parity family runs both on seeded frames.
Three scenes are scripted: the first complete list, asked for or not; a next trade held through an unread list and a
rebuilt engine; and a next trade's first stop. Four known differences are left out. A web pass polls through an
out-of-date order list, which this crate leaves to its host. On an unread balance the web's `noteAutoStopTrade` still
drops an open record when its side is flat. The web cannot date a list, so for a record that came later the web
takes any positions update, one row's too, that lands 2 s after the side was first seen empty. And a page counts a
record from a settings read sent before its engine asked for the list. A delivery does not say when its settings were
read, so it counts from its arrival.

### The currency of a saved max loss

A trade's saved max loss is an amount of one currency (`host/saved_max_loss.rs`, the web's TEAL-1135). A market margined
in a coin is priced in dollars while the venue lists no currencies and in the coin once it does, so the record also
stores `currency` and a number is never read in another. There is no conversion. `with_frozen_max_loss` decides it on
the book, so the maintainer, the opening decision and a pending side's verdict agree; never read the record itself.

- **Another currency:** not used, and kept: it applies again once that currency is back. Dollar currencies are one.
- **No currency, on a dollar market:** used as it is.
- **No currency, margined in a coin, the coin's balance read:** the saved or the current max loss, whichever stop is nearer
  the market, until the trade is proven closed.
  - Where only the saved one has a stop, nothing is admitted on it: the book takes the smaller of the two. The maintainer
    may place it or move a stop nearer to it, never farther, an entry's own stop included (`SidePlan::loosens_none`), and
    still says that none fits (`current_refusal`).
- **No currency, that balance not readable:** the saved number is not priced. A percentage waits (`waits_for_balance`); a
  fixed max loss prices the side itself and loosens nothing.

Where only the saved number has a stop, none is placed farther than the
last price auto stop loss wrote for that trade, though that stop was cancelled. With the market past that price none is placed, it is said,
and the side is looked at again every 10 s. The price is kept with the trade's record (`Watch::last_stop`), so it ends with the trade and goes
with `trade_memory` to a rebuilt engine. It is
memory: a host that restarts with no stop resting prices the next one from the saved max loss and the current list.

`web.savedMaxLoss` draws all of it: a coin's row that goes and comes, records in each currency or none, prices no stop
fits, and a stop that is gone. The CLI's orders and algo starts (`cli_gate.rs`) read a saved max loss by the same rule.

### Auto SL resize amounts

`host::maintainer::placement_amount_of` turns the native size a stop should have into the amount
its amend sends. On every venue that amount is the order's new native total, fills included, so the
native fills are added to the size wanted. It is never scaled by the row's `remaining`, which is
base on contract-sized venues: that sent Coinbase a base amount where it reads contracts (TEAL-866).

Fills come from the venue's native count (`filled_in_placement_units`), else from `filled`. Beside
native leaves, `filled` counts only where the two add up to `amount`: otherwise the row is in coins,
and its fills are unknown (TEAL-1161). A stop whose fills cannot be read refuses the resize. The web's `placementAmountOf` follows the same rule.

`every_sized_venue_resizes_by_native_total` runs every venue with sized auto stops through a pass,
each with rows in the form its engine writes; a new sized venue must be added to its table.
