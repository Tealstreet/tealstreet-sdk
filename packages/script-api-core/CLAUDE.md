# CLAUDE.md — @tealstreet/script-api-core

Spec source of truth: [`docs/custom-scripts/SPEC.md`](../../docs/custom-scripts/SPEC.md). Update there, not here, until this package has gotchas worth documenting.

## Review notes

Property tests default to at most about 60 s per test on CI. Root `yarn test`
fails any default-run test over 120 s through the shared reporter. Preserve
assertions when lowering a default, document the old count and measured CI
time beside it, and put full sweeps behind a descriptive `*_RUNS` variable.
A full sweep needs per-test options `{ meta: { testBudget: { runsEnv, reason } } }`; only
that variable's positive integer value activates its visible exception. See
root `CONTRIBUTING.md` for the reporter, duration artifact and commands.
Default-run tests do not assert wall-clock time; the enforced-risk drag-frame
bounds run only with `DRAG_FRAME_TIMING=1`.

- **`api.exchange.runCommand` depth is a recursion guard, not a parallelism
  limiter.** The spec describes capping recursive `runCommand` dispatch
  (for example script -> runCommand -> script -> runCommand). Current
  implementation carries depth per dispatch context via
  `RunContext.runCommandDepth`; concurrent sibling calls from the same
  script all dispatch at depth 1. The internal proxy envelope carries
  `depth` to the host adapter, but the public script-facing
  `api.exchange.runCommand(command, opts)` options remain only
  `{ account?, symbol? }`.

## The order policy lives here, not in `apps/web`

`src/order/` holds the numbers every host must agree on: `rounding.ts` (the
step arithmetic), `orderPricing.ts` (the `Market`-shaped rules plus
`venueSupportsInfinityStops`), `shouldRoundSizeDown.ts` and
`downSizeReduceOrder.ts`.

**No opening order is sent larger than entered (TEAL-1400).** `sendableOrderSize(size, order, market, exchangeName)`
is the size that goes out, for a placement and an amend alike: an order that can open or grow a position is rounded
DOWN to the step on every venue, one that can only reduce (`reduceOnly`, `close`, a stop or take-profit) to the
nearest. On Spot only a stop, take profit or trailing stop that sells is one (`canOnlyReduce` in `packages/math`). `roundOrderSize` and `roundMarketOrderSize` do not know the direction and keep rounding to nearest: use
`roundOpeningSizeDown` only for a size that opens, never for a stop or a close. Compare it with the entered size to tell the trader. An amend used to round to nearest so that it never
shrank an order nobody asked to shrink; but only a NEW size is rounded, a price-only amend carries none, and
rounding a new size up made the order larger than typed. `updateOrder` answers with the size it sent
(`sentSize`), and with none for a price-only amend. The engine applies the same rule and tolerance again, so a
size rounded here goes out unchanged. A dollar or coin amount converts with `convertFromQuoteSizeToNative` or
`convertFromBaseSizeToNative` and `'down'`; without it they round to nearest, for closes.

They moved out of `apps/web` because a host-local policy is a policy only one
host obeys, and that had already happened: the CLI adapter applied none of it.
`downSizeReduceOrder` took a web `OpenOrder` (`Order & { account }`) and reads
none of the extra field, so it takes `readonly Order[]` here.

**Held size is the larger of the TP side and the SL side, never their sum**
(`locksPositionSize`, Bitget). Reduce-only limits and take profits fill on a
favourable move, stops and trailing stops on an adverse one; a close order of
unknown direction (`Conditional`, an in-flight market) is added outright.
Summing them refused closing the unprotected half of a position whose TP and
SL each covered the other half (AGT-44).
**Sized TP/SL hold size on Bitget unless `bitgetAccountMode` is a detected
`'uta'`.** A unified account freezes nothing for stops and take profits, checked
live (TEAL-1090); resting reduce-only limits freeze size there, and trailing
stops still count because Bitget refused them on the test key. **An unknown mode
counts stops**: a Classic hedge close above the free size reports success and
fills only the free part. The mode comes from the VENUE_STATE frame section
(`FrameStore.bitgetAccountMode`), never the once-only `bitget.account.mode` event.
A whole-position TP/SL reaches here with amount 0 (the Bitget venue maps it so)
and holds nothing; keep `unfilled(o) > 0` in the holding filter (AGT-70).
**A full market close is not cut where the venue was measured to fill it whole**
(`fullCloseIgnoresResting`, TEAL-1174, TEAL-1520): a position on a unified Bitget account or on
Bitunix, in hedge or one-way mode, closes entirely beside a sized stop and a reduce-only limit, and the
venue then cancels those orders itself. Bitget Classic fills only the free part and keeps the cut. Per venue: "A full close beside resting reduce-only
orders" in `docs/reduce-only-market.md`, pinned by `order/fullCloseBesideResting.test.ts`. The Rust twin, `full_close_ignores_resting` in
`sdk-rs/algos/exec/src/capabilities.rs`, serves the web terminal's wasm (typed commands, hotkey
commands, nuke) as well as the hosted server, and reads the mode from `Store::unified_account`,
which the Bitget venue sets whenever its detected mode changes (unknown reads false).
**A partial close keeps its size when that much is free** (TEAL-1534): the size is `min(requested, position − resting)`,
never `requested − resting`. Three copies hold this rule and change together: `downSizeReduceOrder`, `clamp` in
`sdk-rs/algos/exec/src/placement.rs` and `down_size_reduce_order` in `sdk-rs/safe-cex-num/src/order_policy.rs`.
TWAP slices and chases never pass it: they build their own orders in `sdk-rs/algos`.
**The closes of one call count each other**, same coin and side, at any price: they are in no order list yet. TypeScript
passes `batch` (`placeOrders`, `prepareCliOrders`, the CLI swarm), Rust uses `placement::Batch` (`swarm`, `scale`). A
close the earlier ones leave nothing for is not sent and is named. Stops and take profits neither count nor are counted,
so a bracket sent in one call keeps both sizes. `order_policy.rs` sizes single orders only and has no batch.
**In TypeScript no cut is silent**: `onLocked` fires for held size and for orders ahead
alike, `cutText` words it, and `placeOrder`/`placeOrders` results carry it as `cut`/`cuts`.
Rust says it in the same words: `close` with its result (TEAL-1180), every other typed order
just before the smaller order goes (`log_cuts` in `sdk-rs/algos/exec/src/lib.rs`, TEAL-1520).

**Spike triggers' host side is `src/order/spikeTriggers/`** (TEAL-1316). The rules run only in the Rust engine
(`SpikeEngineHost`); this folder feeds it one account's prices, orders and settings and carries out its steps.
A host supplies `SpikeOrders` (its own gated order path), a `SpikeElection`, the claim and firing calls and a
translator. Never decide here whether a rule fires: `execute.ts` only reports what the venue proved, and an order
with an unknown answer is reported `unknown`, never sent again. A host that watches a chase's start or must not reload
between a stop and its confirmation supplies `releaseChase` / `trackWrites`; `noteOutcome` tells it how far a firing got.
A close's leftover stops go only once `sideOpen` (`order/positionSideOpen.ts`) proves the side flat: **a missing position
row proves nothing** unless the list is current and covers that market. Unproven within 10 s, they stay.
**A missing order row proves nothing either**: only a current list, or the exchange's answer, says a stop is gone. A failed
cancel is sent once more only after `readOrdersAgain` still lists the stop and the side is still flat, never without that
read. Whatever stays is told with its cause (`stopsLeft.ts`): a lasting notice, and the firing's line beside its steps.
**In hedge mode only orders proven that position's go** (`closeOrdersBySide`, TEAL-1359): the row's `positionSide`, else
reduce-only or close. A plain stop without either may open the other position, so it stays and the trader is told.
**An unknown mode counts as hedge mode**: only the position row's own `positionMode` proves one-way, since the account's
flag reads false until the venue's mode is read. A later host words the saved notice from what it sees (`leftBehind.ts`).
The wait is in `saveUnfinished` from the fill on, so a host that ends meanwhile leaves the next one to tell.
`refusingUnproven` in `host.ts` is the one gate on what `engine.configure` gets: where the exchange can't
report fills, a rule with several actions never reaches the engine, however it was stored, and while the exchange is still
loading it waits. Ask `exchangeProvesFills`: `capabilities.fillHistory` reads `true` until the engine's record arrives.
`priceAge.ts` repeats the engine's stall limit, by the window of the rule that fired, for prices read outside it;
`apps/cli`'s `session.wasm.test.ts` holds the two together.
Past fills are counted in contracts through `nativeFillQty`: on inverse markets only OKX reports coins, so never
multiply another exchange's fill by its price. It answers NaN for an inverse fill without a usable price: treat the
whole count as unknown.

**Enforced risk mode's policy is here** (TEAL-452,
`docs/plans/ENFORCED_RISK_MODE_v1.md` in tealstreet-next):
`enforcedRisk.ts` (classify, the forward function, the gate decision, the
budget, the stop-edit rule and the max-loss bisection), `enforcedRiskSettings.ts`
(the stored types and defaults, here because mobile's `settings.atoms.ts` is a
permanent fork), `enforcedRiskReservations.ts` (every admitted opening send
stays reserved until evidence tied to it releases it, never on a timer) and
`riskCurrency.ts` (the pure half of web's `riskSizing.ts`). Hosts resolve inputs through the order's
captured account binding; nothing here reads a store. Rules worth knowing
before editing:

- Auto SL adds to an open side use `minStopDistancePct` (default 0.5%) as the minimum
  distance from the reference price. A valid governed account floor takes precedence over the global floor.
  The opening search applies the floor at venue ticks and
  reports the percentage only when the same request could send more size without the floor.
  Where no whole lot fits under the floor but the smallest fits without it, the opening carries
  `minStopDistancePct` (TEAL-844): on `noFit`, or on the gate's trade-room `refused` at the floor's
  own price. That `refused` stays a refusal the host decides again on the real book (the trader's
  stops put back), so the floor is named only where the gate still refuses there. A floor must be
  below `MAX_MIN_STOP_DISTANCE_PCT` (75%, the auto stop band).

- **A max loss number never crosses kinds.** `maxLossByKind` remembers the
  last value per kind (exempt overrides keep theirs); switching kinds takes
  `enforcedRiskMaxLossValueFor`, which returns that kind's own value, 1%, or
  1% of the adjusted balance in whole units, else `undefined`, never the
  other kind's number. Carrying it turned 1% into $1 and $1000 into 1000%.
- **Reducing parts return before any size check** (R3). `classifyExposure`
  runs first; a reduce-only order or close path never reaches the forward
  function.
- **One-way closing credit goes only to a market order, once, and is sent
  reduce-only** (round 10 F1, round 11). A plain opposite-side market order
  closes up to the position less what orders already working on its side may
  close first: its plain rows, every reservation on it (in-flight reduce-only
  closes included, `closeOnly`) and heard fills the position does not hold
  yet. That credited part goes out reduce-only, so nothing that closes the
  position first (its stop or take profit firing, a reduce-only close, a
  resting reduce-only order) can make it open. The rest opens and is gated as
  if from flat; sent plain, it is the only part that can open, and if it
  executes first while the position is still open it only reduces it. So
  `enforceOpeningRisk` returns `sends`: a closer wholly within its credit is
  one reduce-only order, a flip is a reduce-only close plus a plain order for
  the admitted opening part, and either may execute first. The credit needs
  `EnforcedRiskBook.reduceOnlyMarket` (required): where the venue takes no
  reduce-only market order, a plain closer gets no credit and is gated as an
  opening (refused with a message that closing the position goes through).
  From safe-cex's builders (`sdk-rs/venues/*/src/trading.rs`) that is TxFlow,
  Coinbase Advanced Trade/CFM futures (reduce-only is emulated locally, never
  sent) and Polymarket; Bitrue's OPEN/CLOSE flag cannot be shown to be strict
  reduce-only, so hosts should treat it as none until it is measured. Every
  other perp venue sends reduce-only on one-way market orders. A plain limit or
  trigger order earns no credit at all, as a resting entry earns none. An
  unreadable working size refuses (`unknownSize`); an unsized close in flight
  takes the whole position's credit. A split within float noise of the order
  is snapped, so a 1e-17 part never reads as a flip. Hedge mode is unchanged:
  an order on its leg's closing side cannot open the other leg. Host note
  (round 12, review A N2): on a venue that rejects a reduce-only order larger
  than the position instead of clipping it, a flip whose plain opening part
  executes first leaves its reduce-only part oversized, and the venue refuses
  it. That is safe (part of the old position stays open, never more opens),
  but the flip is incomplete: show the refusal, and resend the close at what
  is left rather than retrying the original size.
- **Slices are priced lot by lot, never against an averaged entry.** The walk
  is safe-cex `walkLossDirection`, shared with the chart; its arithmetic
  average is right for the chart's linear numbers and wrong on inverse, so the
  gate closes FIFO lots through `pnlInRiskCurrency` (total PnL is independent
  of the pairing).
- **The solve is a convenience; the forward function admits.** The request's
  average cost only seeds a bisection over whole lots: sized stops ahead of the
  full stop make the cost convex, so the cap can sit above the seed. Unreadable
  inputs (leg sizes, entries, working-row prices, a stop's trigger or size, a
  quanto BTC price, fee or buffer) refuse rather than price as zero or drop the
  row. A native remaining of 0 means nothing is left, never "unknown". `enforcedRisk.fixtures.ts` is not a test file on
  purpose: mobile's sync ships it, and mobile runs the shared suite
  (`enforcedRisk.*.test.ts`) against its synced copy.
- **The shared suite is split by topic because one file runs on one core
  (TEAL-1497).** As one file it took 385 s on a fast Mac and 20 minutes on a slow
  CI machine, and held up every release. Put a new slow test in the part with
  the shortest time, and a helper two parts need in
  `enforcedRisk.testHelpers.ts`. The parts share the runner's cores, so one test
  can take twice as long from one run to the next: give a heavy property test a
  limit of 300 s. CI's 120 s budget still fails a test that is really too slow.
- **A sized trailing stop protects only its native size.** Only `close: true`
  or amount 0 makes any stop, trailing or not, a whole-position stop. The gate
  hands every stop to the walk as `StopLoss`, because the walk (and the chart,
  whose numbers stay pinned) ends at any trailing stop. Binance COIN-M reports
  sized reduce-only trailing stops with `close: false`.
- **A resting entry past the last stop refuses openings.** Once the stops
  flatten the trade, price walks on: the gate keeps walking the entries and
  stops beyond, and an entry that opens a position no stop beyond it covers
  makes the loss unbounded (`beyondLastStop`). Sized and laddered stops beyond
  it count. This is gate-only; the chart's walk still ends at the stop.
- **A flat before a bracket fills remains a start for later phases.** The
  whole-position bound must retain it even when the phase never reached the
  bracketed entry. A later partial fill can install a Full bracket, a tied sized
  stop can flatten it and remove that bracket, and another entry can then fill
  without protection. Complete-fill walks alone do not bound that path.
- **An allowed risk-reducing edit can leave the trade unbounded.** Preserve the
  admission, but keep its budget at Infinity. `warning` on the budget and the
  stop-edit decision names the stranded entries. It offers only what the gate
  admits (TEAL-551 review): a resting entry is to be cancelled, and a lone one
  gets a stop (`addStopAt`, one tick past its fill, sent as an add with no
  `fromStop`) only where
  `decideEntryStopAmend(book, book, …)` admits that add. That is the book the
  host sends while the amend is unanswered (`reserveAmend` keeps a known
  stopless entry stopless until confirmed), so in practice only a proven
  order-scoped replacement within the max loss is offered. With any other cause
  left no single add bounds the trade, so the advice is the cancel alone. A
  market send in flight (`pending`) and an entry whose cancel is in flight
  (`cancelling`, a reserved layer of that order too, carrying its order's id)
  are waited on, never named to cancel; a heard fill needs a
  readable stop for the unprotected size. Stop edits offer no add, as their book
  may not show the edit, and still append the warning beside their own cancel
  advice, which may name another entry (lead decision on #4283). The check runs
  at the budget and the public opening boundary, never in the gate's probes.
  Risk-adding sends still refuse; their text and metadata carry the warning,
  after TEAL-540's verified flat-book advice, except where a checked cancel
  (TEAL-540's flat-book cancel included) or a waiting text is the refusal's
  advice: that is the one instruction for the order, so the decision and
  message omit the warning. An opening's warning offers cancellation only when
  every resting entry it names to cancel is cancellable now (an amend layer goes
  with its order); otherwise, as for an anonymous reservation, it offers only a
  stop and sets `cancellable: false`. Market sends and cancels in flight are
  waited on (`pending`, `cancelling`) as above, never offered for cancellation. An entry-stop add has no Infinity exception: one admitted past the
  max loss raised the venue from 1.80 to 5.39 where the count's Infinity was an
  over-read (review A of #4281).
- **Opening orders: every entry point caps** (Sam, 2026-12-11, superseding
  TEAL-462/TEAL-471's "programs refuse"). A UI click, hotkey, module, custom
  or hotkey script and the Agent executor all gate in `'cap'`: an order too
  big for the max loss is sized down to the largest size that fits, refused
  only when that is zero or below the market minimum, and NEVER silently —
  the host reports requested size, sent size and why (a toast, an Agent
  outcome, and `sizing` on `placeOrder` / `placeOrders` results,
  `OpeningOrderSizing`, Core API 2.1.0). Programs reach the gate through
  `HostBindings.admitOpeningOrders` for synchronous native batches. An optional
  `HostBindings.openingOrderPolicy(account)` selects acknowledged dispatch, returning
  undefined when OFF. Every close starts immediately, including the reduce-only part
  of a market flip; only the opening parts reach the policy's `admit` callback.
  Each returned `HostAcknowledgedOpening` owns its reservation and `beforeSend`
  acknowledgement. Failure or the bounded timeout withholds only that opening and
  settles it once as `notSent`. Timeout aborts the callback signal; late resolution
  never sends. Accepted, rejected, unknown and withheld parts retain separate receipts
  in `PlaceOrdersResult.results` (Core API 2.2.0), indexed by the original batch.
  A single flip exposes both receipts in `PlaceOrderResult.parts`; a failed single
  opening still rejects with its original refusal. Native uncertainty stays unknown.
  The host must price the callback's parts as openings, even while its position
  snapshot still shows the close already dispatched. Resting entries earn no closing
  credit; one-way market splitting requires the policy's proven `reduceOnlyMarket`.
  Distinct child placement intents retain the caller's timestamp across the wait,
  and account replacement withholds openings without losing earlier close receipts.
  The existing admission's optional `beforeSend` also selects partial dispatch:
  its shared hook runs once for openings, never before closes, with the opening
  legs as split (`HostOpeningLeg`: the host prices those, not the unsplit order).
  A `beforeSend` (either contract) may answer the terms admitted at the send
  (`HostAdmittedOpening`); the body checks them (same symbol, side and type,
  never larger, already rounded) and sends them, so an admission decided only at
  the send (the CLI's Auto SL) cuts size or adds its stop before the order freezes. Its shared reservation
  stays uncertain for mixed/split or multi-ID native receipts until fresh venue evidence;
  only one ID per original opening proves the shared mapping. Empty receipts stay unknown. The settlement also
  carries `results` (`HostAdmissionOutcome`: every original order's parts), so a host can settle each opening on its
  own receipt (the CLI does). A settlement that throws never changes the answer to an accepted order: on every path the
  call returns its IDs, and `onWrite` gets `ok: true` with the settling error beside them. The
  per-opening policy supplies independent settlement. Without either acknowledgement
  contract, native payloads, dispatch timing and receipts remain unchanged.
  Cancels never consult the policy. Hosts without the mode (mobile) omit it. The standalone CLI's commands gate
  in `prepareCliOrder` and its script adapter binds `admitOpeningOrders` to the same CLI gate (TEAL-471,
  `packages/cli-core/CLAUDE.md`). `'refuse'`
  survives only for re-checks that must not cap twice. On web, Chase/TWAP still
  do not START opening while the mode governs (TEAL-461: no per-child gate),
  and the web worker's CLI executor still refuses on a governed account;
  neither is a size refusal. The standalone CLI follows Sam's 2026-12-13 rule
  instead: the whole algo is gated once at start, capped (`gateCliAlgoStart`).
- **Opening amends: a larger order caps, a price change snaps or refuses**
  (TEAL-476, closing design §10.1). `decideOpeningAmend(book, { orderId,
toPrice, toNativeSize, toLimitPrice? }, mode)` judges only a working opening
  row (a stop or close refuses `notOpeningOrder`; mode off allows anything).
  It projects the row at the new terms, its reservation hooks still answering
  for it, and admits as v1 did (committed loss within `max(maxLoss, loss
before)`; an unbounded trade bounds nothing, so there only an amend that
  leaves it bounded within the max loss passes, and one that leaves it
  unbounded refuses `overRisked`, unlike v1's NX check); a smaller order at
  the same terms passes unread. Both books are read as the budget reads them
  (TEAL-525): an over-read the venue listing clears is neither headroom nor
  "already over", and an amended book the strict walk over-reads passes where
  its listed worst fits (the TEAL-491 book with its stop at 58,542 reads 98.98
  of 100, and its buy enlarged to 0.024 reads 99.33, so it passes). The
  headroom is what the venue surely lost before: the listing's worst where it
  read the book, else the strict walk's venue floor (a lower bound, as stop
  edits take it), never its over-read (round 5 of #4291: spending a strict
  146.39 as headroom let the venue go 67.08 → 118.83 past 94). Where the strict
  walk reads the trade unbounded, a finite listing bounds nothing. The
  `R525_AMEND_RUNS` property holds every admission, as asked or capped, to
  the venue at the new terms within `max(maxLoss, venue before)`. Accepted
  over-refusal: a price moved to a better fill keeps a gap fill at the old
  terms, which the listing does not model, so the strict walk alone judges it
  (budget 10.00 of 50, venue after 9.60, strict 73.37: refused). Master's
  strict headroom admitted those, and with them amends that took the venue past
  the max loss (442 in round 4's 9,000 books). Past that, a
  larger order is capped at the asked terms, from every source as openings
  are, by the opening's own `solveAvailableSize` seeded from the order at
  size 0, to whole lots within the max loss. Otherwise a price change keeps
  its size: `'snap'` (a person) pulls the price back to the farthest fitting
  tick (`searchStopTick`), `'refuse'` (a program) refuses as TEAL-464 refuses
  a program's stop edit. Inside a cancel-and-replace gap a lot may fill at the
  old terms, so the new ones pay no better than the old (`worstFillOf` on the
  projected row; review A of #4289: 0.02 @ 59,800 amended to 0.09 @ 59,500
  read 95 alone and 101 at the venue). That prices every lot at the old terms,
  not only what the old order held: fail closed. A trigger entry with a limit
  fills at its limit, so its amend must name `toLimitPrice` (`noPrice`
  otherwise), and a limit change is capped or refused, never searched. The
  host sends and `reserveAmend`s the returned terms.
- **Stop edits: a person's edit snaps, programmatic edits are refused**
  (TEAL-464): the host passes `'snap'` for a drag, a typed price in the UI or
  a configured custom hotkey, and `'refuse'` for any program's amend. Only
  loss-side protective stops go to `decideStopEdit`; a profit-side take profit
  never does (the walk does not hold it, so it would read `stopNotFound`).
- **A stop's size edits follow R5 too.** `decideStopEdit` takes
  `fromNativeSize`/`toNativeSize` (native or `'whole'`) from the host's record.
  Larger and not farther, or closer at the same size, follows the closer
  rule below; a larger
  stop passes only with `reduceOnly: true` from the same record (or `'whole'`,
  a close): one that is not could open a position with its extra size, so it
  refuses with `notReduceOnly`. Larger and farther is priced like farther. A smaller stop is judged
  on the whole committed loss (it can leave part of the position unstopped)
  against `max(maxLoss, bound before)` (below): programmatic edits refuse, UI edits
  snap to the smallest lot multiple within it at the new price, rounded up and
  never past the old size. A partially stopped trade refuses any smaller stop;
  an unreadable size refuses; data gaps follow the price-edit rules. A smaller
  stop moved past the market refuses with `pastMarket`: it fires at once, and
  what it leaves unstopped is not priced.
- **A stop at or past the market fires at once, and the walk prices it there**
  (TEAL-495). Ignored, as it was, the gate missed the flat it leaves: brackets
  go with the position and later entries fill with nothing to close them
  (stop-edit property, seed 22,100,001 run 38,971: counted 213.52 beside an
  unbounded venue), and an edit moving it back to the loss side was judged
  against a trade without it (run 36,906: 196.68 → 197.01 past a max loss of
  50, admitted). `walkTrade` walks it at the reference, before anything on
  the walk; a stop-limit then exits at the market where its limit is short of
  it, and protects nothing where its limit is beyond it. A stop exactly at the
  market is one of these (seed 55,100,001 run 6,872, short: priced at its far
  limit there, a move back to the loss side passed and took the venue from
  3.18 to 33.35 past a max loss of 20). Only a stop by type (`StopLoss`,
  `TrailingStopLoss`) fires at once: past the market any other trigger exit
  (a take profit, a direction-free conditional) may fill only on a favourable
  move, and is left out of the walk as before. A stop marks the side only where
  it closes size there: a sized one with nothing left, or a stop-limit whose
  limit is beyond the market, fires and leaves the position as it was. What fills at once
  (a market or profit-side entry, a heard fill, a candidate's at-once legs, a
  place held from the start) may fill before that stop, closed with the
  position, or after it with the stop gone: a new order is sent after it.
  The walk prices only the first, so beside any of them the model is unknown
  (`pastMarket`): the budget reads null, an opening that fills at once (a
  market add, a marketable or profit-side leg) refuses `pastMarket`, and stop
  edits follow the data-gap rules, rule B included (below). Every other edit
  beside such a stop, or moving it back, is modelled as usual against that
  trade.
- **Rule B: a stop moved closer is admitted where the model cannot judge it**
  (Sam's rule, decided on #4216). Where the decision would refuse with a data
  gap (`unknownSize`, `noPrice`, `invalidFeeOrBuffer`, `unknownBracket`) or
  `pastMarket`, `decideStopEdit` admits as-is (`{ kind: 'allow' }`, never a
  snap) a stop moved closer that is strictly risk-reducing: a working
  reduce-only (or whole) stop, toward the market on its loss side, at the same
  size, exiting at the market there (no limit, or a limit within the buffer of
  its new trigger and on its loss side; a stop-limit needs a readable market),
  across no price where an entry or reservation may fill (`isStopCloser`: each
  entry's own terms, trigger, older terms and worst fill, as one range per
  entry; an unreadable one proves nothing). In every venue world it fires
  first, at an exit no worse than any stop it now fires before, and nothing
  fills in between. One that crosses such a price may strand that entry past
  the last stop (review A of #4216, seed 2,100,001 run 2,516, long: a whole
  stop at 60,059 past the market, `far` moved 57,465 → 57,599 across a
  reservation resting at 57,548.5 takes the venue from 6.87 to unbounded), so
  it keeps the gap's refusal unless the exact listing proves the crossing safe.
  TEAL-695 lists an immediate stop beside indivisible at-once fills: stops may
  fire before, between or after those fills, preserving each world's fixed
  relative fill order. It compares the same kept entries, bracket scopes and
  flat-drop behavior before and after. At-once fills that can split, unread
  brackets and multi-term reservations remain outside this proof. A smaller
  stop, or a stop-limit whose kept limit is worse than a market exit at the new
  trigger, still needs the model. Known-model closer refusals (`beyondLastStop`,
  `exceedsMaxLoss`) also pass when the exact listing clears them. For same-size
  closer edits it now includes independent resting reservations at one known
  set of terms, with a known bracket or known absence of one; shared order/send
  identities, older terms and possible unheard fills remain unlisted. A bounded
  proof suppresses the strict walk's spurious unbounded warning on that edit.
  Cancels never reach the gate, so they are always
  admitted; reduce-only closes pass as `reducing`. An opening that fills at
  once beside a stop past the market still refuses `pastMarket`; one that rests
  on the loss side with its own stop, where nothing else fills at once, fills
  after that stop and is modelled as usual. The stop-edit property fails any such
  closer edit refused beside a stop past the market, with no budget, or with a
  gap reason, and holds every admitted edit to the venue.
- **A stop edit is judged from its own old and new price.** `decideStopEdit`
  takes `{ orderId, fromPrice, toPrice }`; `fromPrice` comes from the host's
  record of the stop, never a book row that may already hold the edit, and the
  book's copy of that stop's price is ignored.
- **Every stop edit asks the model, closer included** (TEAL-485, Luke's
  review). A closer stop can close the trade before a resting entry fills,
  and that entry then fills with nothing to close it (long 1 @ 100, a buy
  resting at 95 with no stop of its own, the stop moved from 90 to 97); with
  a farther stop left to close it, it can raise the loss (review B B1: whole
  stops at 90 and 60 beside that buy, 90 → 97 takes the loss from 15.23 to
  38.20). Fail-closed rule: with no working or reserved entry on the side, a
  closer (or larger, not farther) stop passes whatever the data, unless it is
  a stop-limit (below). At the same size, a stop that exits at the market
  (no limit worse than its buffered new trigger) moved closer across no price
  where an entry may fill, from just past the old price through the new one,
  passes whatever the walk reads (round 5): in every venue world it fires
  first, at an exit no worse than any stop it now fires before, and nothing
  fills in between, so past the old price the venue holds the same lots and
  stops having lost no more. Otherwise, with an entry, it passes only where it
  strands no entry anew and keeps committed loss within
  `max(maxLoss, bound before)`, both judged with the entries the old stop
  already left beyond set aside as if cancelled (review A B2: long 1 @ 100
  stopped at 90 with a stopless buy at 85, 90 → 97 passes). **The bound before
  is never the committed loss before** (round 5): that count may read the
  venue high, and an edit within it may raise the venue (round 4, seed
  2,100,001 run 4, short: the whole-position walk priced every lot at a
  bracket that exists only once the trade is flat, about 250; a whole stop
  moved farther past a farther one took the venue from 20.85 to 98.07 with a
  max loss of 50). It is the venue floor (`venueFloor`), never more than the
  committed loss. **Invariant: the floor is a lower bound on the venue's
  worst loss over every world the gate models** (round 6). It walks one such
  world's sequence: every entry at its own terms, as if each amend landed
  and nothing filled unheard (a `worstFill` or `latestRest` entry included),
  each entry's own bracket closing its own size from its fill (an at-once
  entry's too), the venue's stops standing once flat, and a stop firing first
  at a tie; and it charges each fill no more than that world does (its own
  fill, and a limit marketable once its trigger activates it no more than
  the market there). Its loss is then at most that world's, so at most the
  worst. It takes the worse of that and the same world with every entry
  carrying a stop cancelled, which is a world too. Round 5 walked a
  `worstFill` entry at its own price but charged it the worse fill (and a
  `latestRest` one at its older terms but charged its own): in no world, and
  above the venue (review A B2: long 0.1 @ 100, a whole stop at 96, a sized
  stop for 1 at 94.5 and a reserved stopless buy for 1 at 95 that may have
  filled unheard at 97, max loss 1: the floor read 3.05 against a venue of
  1.55, and 96 → 94.8 took the venue to 2.87). The committed loss instead
  walks every set of terms (below). Two more choices keep the floor's world
  real (TEAL-504): of an order whose amend is unanswered, which the gate reads
  as one entry per set of terms, it walks only the terms its row shows (or the
  first with neither a row nor a matching host entry; the rest carry
  `alternateTerms`). With a matching host entry (a chase or TWAP) but no row,
  or a row whose terms match no layer, every layer carries `alternateTerms`:
  the floor walks the host entry where there is one and skips every pending
  layer, which only lowers it. An entry that has
  carried more than one bracket (`knownStops`) may hold any of them, so it
  takes the least over each (past `MAX_FLOOR_BRACKETS`, 16 choices, it prices
  none: -Infinity). A property checks the floor
  against the venue over generated books with unheard fills, older terms,
  half fills, unanswered amends, stop-limits, ties, riders and review B's
  world. Where that world never
  closes the trade the venue is surely
  unbounded before, and anything passes the venue's bound; the gate still
  holds a farther edit's stopped part to its stopped part before. Farther,
  closer and smaller edits all use it. An unbounded reading after the edit
  never keeps that bound: only a trade partly stopped before and after
  passes (or unstopped before only because the edited stop-limit sat on the
  wrong side, TEAL-493), its stopped part held to it, and only where the
  venue is surely unbounded before (round 5: long 1 @ 100, stop-limits for 0.5 at 91 and 91.5,
  the second limited at 10, a buy for 1 at 92 stopped at 60, max loss 60;
  moving 91.5 to 92.5 took the venue from 81.68 to 97.14, its stopped part
  unchanged). A farther edit that leaves part of the trade unstopped likewise
  passes only where the venue is surely unbounded before, and only where its
  stopped part loses no more than before (TEAL-496, #4183 review B N3: the
  trade already risks more than the max loss, so the max loss is no headroom;
  long 0.2 @ 60,000 stopped for 0.1 at 59,500, 59,500 → 59,200 is refused
  `overRisked` in either mode, never snapped to the stopped part's max-loss
  price, though that part alone fits). The cap applies only where the strict
  count after the edit is unbounded: an edit that bounds it (a stop made whole)
  is held to `max(maxLoss, bound before)` as before, and a snap lands only
  where the strict count is bounded (reviews A and B of #4293). The over-refusal
  round 2 of #4293 (review B) accepted, a larger, still-sized stop read
  unbounded though every world is bounded within the max loss, now passes where
  TEAL-512's bracket coverage applies: the held size closes on market stops and
  every resting fill carries a known bracket, so the count is the whole-position
  bound, an upper bound (long 147.92 of 200, as the same edit to a whole stop).
  Elsewhere it still refuses. Keying on the venue floor after would clear
  more, but the floor is a lower bound, so a finite floor proves nothing
  bounded and would reopen TEAL-496. One read unbounded
  through tied prices the walk does not price (below) bounds nothing, before
  or after, for farther and smaller edits too (review B B2, round 4: past six
  tied stop and buy pairs a closer edit passed as Infinity ≤ Infinity).
  Already left beyond means on its own: walked with every other entry
  cancelled, a view that assumes no unread or replacing bracket (per order or
  flat) finds it beyond (round 3, review A B1: beside a deeper bracketed buy,
  or a second stopless one, a walk blamed entries the edit then stranded once
  the others were cancelled), and the venue floor's world never closes that
  trade (round 5, review A B1: the per-order walk never walks an entry's own
  bracket before the trade first goes flat, so it read a buy beyond that its
  own bracket closes; long 1 @ 100, stop-limits for 0.99 at 91 and for 1 at
  91.5 limited at 10, a buy for 1 at 92 stopped at 60: 91.5 → 92 was judged
  without the buy and took the venue from 91.51 to 122.11). An entry is stranded anew where
  one of the walk's views (per order, whole position, flat, or any of those
  with only the entries that carry no stop of their own) finds it beyond and
  the same view of the old stop did not, or where a view of it on its own
  finds it beyond after the edit and the same view of it on its own before
  did not, unless it was already left beyond. The whole-position view's
  reading before the edit never counts: it may over-read an entry as beyond
  (it assumes a bracket replaced the full stops before any bracketed entry
  filled), and where the venue's stops stand after a flat while brackets go
  with the position the edit can strand that entry for real (round 3b: long
  0.02 @ 60,000, whole stops at 59,100 and 58,300, a sized stop for 0.02 at
  59,200, a buy for 0.02 at 59,300 stopped at 58,400 and a stopless buy for
  0.01 at 59,050; 59,100 → 59,800 left the venue unbounded and passed). Such
  edits refuse in the strict walk, failing closed; where the venue's worlds
  can be listed, TEAL-491 admits those no world is worse for (below). One found
  beyond only through another entry's unread bracket is still judged: that
  bracket may not exist (two seeds of the stop-edit property found edits
  that stranded such an entry for real). One left beyond only because its own
  bracket cannot be read is also walked carrying that bracket at the record,
  where the record lies past its fill: that bracket may exist (TEAL-494: long
  1 @ 100, whole stop 94, sized stop for 2 at 80.25, a stopless buy for 1 at
  97.5 and an unread buy for 1 at 76.5, record 70.75, max loss 20; 94 → 99.5 took the world where the unread buy carries
  its stop from 15.60 to 23.84 and passed; it now refuses `exceedsMaxLoss`,
  naming that buy, or snaps to 97.49). Every check of the edit then holds in
  both worlds: carrying that bracket, and with the entry set aside as if it
  had none. Otherwise `'snap'` moves the stop to
  the nearest tick between the old and new price that passes (verified by
  the walk, so one tick past an entry, never at its price: a stop fires on a
  touch, before an entry at its price can fill), and `'refuse'`, or a snap
  with no such price, refuses: `beyondLastStop` where it strands an entry,
  `exceedsMaxLoss` where only the loss is over, each with
  `unknownBracketEntries` naming the entries whose cancel clears that reason
  (the fewest, checked as a fresh decision would). The message offers only
  what the gate then admits (round 3b, in the style of TEAL-482's
  `restingNeedsStop` advice): "Cancel it first" only where the cancel lets the
  edit through outright (a stop-limit's far limit can still be past the max
  loss once the entry is gone), the nearest passing price where there is one,
  and otherwise a stop moved past the market. A farther edit's
  `beyondLastStop` likewise says "Cancel it first" only where that cancel
  lets the edit through (round 6, review A N1: the cancelled book may still
  refuse over the max loss), and a lowering `exceedsMaxLoss` never names a
  heard fill or a market send in flight, which fill at once and cannot be
  cancelled. `exceedsMaxLoss` also returns
  that price as `maxLossPrice`; `beyondLastStop` carries it in the message
  only, with `maxLossPrice` null (CodeRabbit r4869130265). A property follows
  every refusal's advice and checks the gate admits each action. While the trade cannot
  be modelled it refuses with the data gap (rule B above aside); that and a stop the walk cannot
  price name the way out: cancel the side's entries or move the stop past
  the market. The farther and smaller refusals, `overRisked` included, drop
  their "moving it closer still works" hint while entries rest. A stop moved
  past the market at its size or larger still passes, whatever the model
  reads (`closeByStop`): it fires at once and closes the trade, or its size of
  it, as a close does (R3). A stop-limit whose limit is beyond the market is
  no close (review B of #4216): fired, it rests there unfilled and closes
  nothing, as it did before the edit, so the model judges it (`stopNotFound`
  with entries resting). **A close by stop with entries resting passes too,
  with a warning** (TEAL-495, decided): `{ kind: 'allow', warning: { message,
entries } }` names every entry the trader can cancel (working rows and
  reserved entries, never a heard fill, a market send in flight or a row whose
  cancel is already in flight), since any
  may fill once the trade has closed, with that stop gone; the host shows the
  message with the edit. It is never refused: a market close and a cancel of
  the stop, neither ever refused, leave the same book, so a refusal would
  block only the close. The stop-edit property checks that only those entries
  can raise the venue: where a close by stop does, the same edit with every
  entry and reservation cancelled in both books raises nothing (what may have
  filled unheard stays: a cancel cannot undo it). Farther must also cover every
  entry, and a max-loss snap that would strand one is no answer. Fully
  stopped before, a farther (or larger and farther) edit that leaves part of
  the trade unstopped refuses, rather than being priced by its stopped part
  alone.
  `decideEntryStopAmend` holds a closer entry stop to the same rule on its
  `after` book: its bracket may replace the position's stop and close the trade
  before another entry fills; it passes unless it strands an entry anew, by
  the same views. Farther is
  priced when it can be; with positions unloaded, a size unreadable, no price
  (a quanto BTC price included), or a stop the walk cannot price (missing, not
  reduce-only, being cancelled, nothing left), it refuses (`unknownSize`,
  `noPrice`, `stopNotFound`). The max-loss price is a fitting tick, never one
  past the max loss: the farthest where loss grows monotonically with distance
  (it need not, so a bisection can land on a nearer fitting tick). The search
  starts at the first tick strictly on the stop's side of the market, so an
  off-tick last price never makes it test an off-tick price first, and a
  short's far bound is rounded toward the market to the tick.
- **A stop-limit moved closer keeps its limit** (review A N2): the edit
  carries no new limit, so moved ahead of a sized stop it can exit the whole
  position at a far limit. A closer stop-limit edit is checked against the
  max loss even with no entry resting (a data gap still lets it pass there).
  An entry row or extra entry with a known zero remainder has nothing left to
  fill and is no entry here; an unreadable one still is (CodeRabbit
  r4869130326).
- **A trigger order fills no earlier than its trigger, at its own limit.** A
  working entry whose type is not `Limit` or `Market` is walked from its
  trigger (`price`); a stop-limit's `extra.conditionalOrderPrice` beyond the
  trigger rests until price reaches it, and either way it pays the limit (a
  market one pays the trigger plus the buffer). A trigger on the profit side
  activates first and is an ordinary leg. A candidate leg says the same with
  `trigger`. A protective stop of any type exits at the worse of its limit and
  a market exit at its trigger, buffer included (Bybit's protective stop-limit
  is `StopLoss`): a limit within the buffer of the trigger, or at the trigger,
  never prices less loss than a market stop there.
- **An entry with no stop of its own never relies on another entry's stop**
  (TEAL-485, found by its property test). Cancels never reach the gate, so
  the entry carrying the stop may be cancelled first. Wherever the walk covers
  every entry, `modelTrade` walks again with only the resting entries that
  carry no known stop (a resting candidate with a bracket dropped too, an
  at-once one kept, except flat with no venue stop: its own stop
  then closes only its own lot, so it goes too; review A B1, round 4: a market
  buy for 1 stopped at 85 beside a buy at 95 whose bracket cannot be read
  fitted at 25); any entry that walk finds beyond the last stop is beyond,
  named in `beyondUnknownEntries` (openings) or `unknownBracketEntries` (stop
  edits) to cancel, and the committed loss is unbounded. So is every entry it
  holds where that walk is unbounded with nothing beyond: flat with no venue
  stop, an unread entry may carry no stop (CodeRabbit r4869130293:
  a buy at 95 stopped at 85 beside a buy at 93 whose bracket cannot be read
  admitted a stopped buy at 97). An entry whose stop an amend may have
  removed (`stop: null`) carries no stop of its own here, whatever
  `knownStops` it showed before (CodeRabbit r4869130308).
- **A stop-limit whose limit is on the wrong side of its trigger protects
  nothing** (TEAL-485, Luke's review): a long's sell stop triggered at 95 with
  its limit at 96 rests above the market once it fires and never fills as
  protection. The gate walks without it, so what it would have closed prices as
  unstopped (a whole one leaves the trade `none`, a sized one is as if absent),
  rather than refusing it as a bracket: dropping it can only add loss, so it
  fails closed, and reduce-only stops never reach the gate to be refused. A
  closer (or larger and not farther) edit that leaves a stop-limit there
  passes outright (TEAL-493, #4290's residual): it was there before too, so it
  protects nothing on either side of the edit, in every venue world as in the
  walk. A farther or smaller edit that leaves it there is not priced
  (`stopNotFound`; moved farther past its own limit, the refusal says so and
  names the farthest price that passes where there is one, review A N3 of
  round 6).
  Host contract: an edit moves the trigger and keeps the limit (OKX's amend
  resends the stored limit; `UpdateOrderOpts` carries no limit). Moved closer
  across its limit (TEAL-493), it is judged like any closer edit, against the
  trade without it: its floor before is the venue's own world, since the stop
  protected nothing there. Judged against the max loss alone, safe edits of an
  over-risked trade were refused. Beside an entry the old stop already left
  beyond, some safe crossings stay refused (stop-edit property run 70): the
  strict count over-reads there, and the listing cannot prove them where an
  entry may fill in part. Never judge one on the book without that entry: a
  sized stop-limit across its limit can flatten the trade and take the bracket
  that would have closed it. A smaller edit keeps the max loss alone as
  its bound: its branch walks no stranding views, and made smaller across its
  limit such a stop can flatten the trade before an entry fills, a
  position-scoped stop going with it (reviews A and B of #4290). Within the max
  loss such an edit passed until TEAL-575: the walk now drops position-scoped
  stops past a reachable flat, so it reads unbounded and refuses. That refusal
  (`namingStranded`, TEAL-1089) is `beyondLastStop` with `stopEntriesStranded`,
  naming the entries the edit newly strands, only where cancelling them lets it
  through; otherwise it stays `exceedsMaxLoss` or `overRisked`. It is worded
  after the decision, so it never changes what is admitted or snapped. This is the gate's walk only: the chart's
  `calculateOrdersRisk` (safe-cex) is unchanged and still prices it at its
  trigger.
- **One-way: resting and reserved entries never earn closing credit.** This
  side's resting entries, running chases and TWAPs, and reserved sends
  each count as fully opening here, whatever opposite position is open. That
  position can close first (its own stop, a reduce-only close), and the entry
  would then fill as an ungated opening. They also take the closing credit
  they could use, so a later market order gets only what is left (above); its
  excess opens in full. An entry whose price or trigger cannot be read refuses
  (`noPrice`); the reducing part itself still always goes through in cap mode
  (R3). Accepted limitation: one-way: resting entries never earn closing
  credit, so an entry that would in fact close can cap or refuse an opening.
- **A waiting entry's own stop is never the position's** (`isWaitingEntryLeg`, TEAL-1404). BloFin, Bitrue, KuCoin,
  Bitunix and Phemex list it as a stop row of its own. The walk and `exactVenueWorlds` skip it, also in an edit of
  that stop itself, which is priced once, through its entry (`pricesEntryStop`). A row marked standalone is never one.
  The crate's `is_waiting_entry_leg` is the same rule.
  It says where its entry's stop rests (`listedStopOf`): an entry whose own row and reservation name none is priced at
  it, and one listed farther than they say counts there. `listedSizeOf` is its size, its
  entry's where the row is part of that entry (`followsItsEntry`: by what the row is, never by exchange name, and only until the entry starts to fill);
  `decideOpeningAmend` and `decideStopEdit` refuse with `stopCoversLess` by it.
- **Hedge mode: a working row's leg comes from the host's `legOf`** (TEAL-487).
  A Binance hedge closer (a sell on the long leg) is not reduce-only, so
  without it a long's take profit reads as a short entry and over-refuses
  the short leg. Every core reader of entries passes `book.legOf` to
  `isWorkingOpeningOrder` (the walk, the exact worlds, cancels, advice,
  reservations), whatever the position rows say. Undefined or absent reads
  the row as an entry, as before. `pendingCloseSize` is one-way only and does
  not pass it. A closer stop is still not credited as protection. A returned
  leg is trusted in any position mode, so a host returns one only from the
  row's own venue position-side field and undefined in one-way (Binance
  `BOTH`): the other leg for an opening row would drop a real entry.
- **Flat, every entry prices at the side's farthest bracket** (round 10 F2,
  round 11; round 13, review A B1, lead option 2). While flat an opening order
  is sent with its own attached stop (`attachedStop`, a script's
  `PlaceOrderOpts.stopLoss`) or, without one, the planned stop of its moment;
  the outcome names that bracket as the opening part's `bracketStop`, which
  the host sends attached. A venue may apply an attached stop to the whole
  position, so the bracket of whichever entry fills last can govern every
  lot. Every working entry, every reservation and the candidate's own legs
  therefore price at the farthest bracket among the side's entries (the
  candidate's included) and today's planned stop, and while any entry's
  bracket is unknown no nearer than `farthestBrackets`; an amend's bracket
  (`knownStops`) counts there too, even while the entry's own reads unknown
  (round 16, review B B1: a widening amend on a row that reports no stop was
  priced only at the record). The gate prices the
  candidate exactly as its reservation reads on the next book, so an admitted
  order never reads over-risked with nothing else changed (review B N2, N3).
  A planned stop applies only to new sends (TEAL-540). With no venue stop,
  an existing entry without a known bracket is unbounded even with a plan and
  a readable farthest-bracket record: that record bounds a bracket's price,
  never proves one exists. Refuse `beyondLastStop`; cancellation advice names unread entries
  only when that set is cancellable and clears the requested opening's refusal, with
  a plan or only the candidate's own attached stop. Other flat-book refusals name the
  unread blockers without promising a repair. Any cancellation or confirmed stop replacement
  offered in the message is probed against the requested opening in its gate mode. Cancellation
  probes and flat-book cancellation metadata retain market sends, heard fills and possible unheard fills
  (`worstFill`), including shared-id layers, and check the requested gate mode. An unchanged projection
  cannot clear a refusal; recursive metadata probes must remove an entry. Known
  row or reservation brackets and surviving venue-stop coverage still count.
  Known amend alternatives alone do not prove attachment. Open question for the lead (review F
  of #4245): that strand also refuses, fail-closed, a closer `decideEntryStopAmend` of another
  entry's stop on such a book, where master allowed it. Beside such an entry, a heard fill the
  position does not hold yet also refuses that amend with master's wait advice (review I): the
  unbounded walk no longer finds the fill where master did. Heard fills retain
  the explicit Clear override described below; they are not future resting fills.
  Moving the planned stop moves no bracket: tightening frees nothing an
  entry's bracket still uses, and loosening counts at once (over-risked, never
  snapped). An entry still refuses as `beyondLastStop` when it fills only
  past the farther of its own bracket and the planned stop, the candidate
  included (it used to price at its fill). Known v1 limit (lead-accepted): a
  tight-stop add next to a wide-stop resting entry is priced at the wide
  stop, where per-order stops would have allowed more. The venue-behaviour
  follow-up is TEAL-478, the per-venue attached-stop scope audit.
- **Open, the whole position prices at the farthest bracket too** (round 14,
  lead decision closing round 13's open question). The venue truth is the
  worse of per-order stops and whole-position stops: a bracket may replace
  the position's stop once its entry fills. So while any known bracket is in
  play (the candidate's `attachedStop`, a working row's `stopLoss`, a
  reservation's `bracketStop`, or any bracket an amend may not yet have
  replaced, `knownStops`), the gate also prices the whole position, its lots
  plus every working and reserved entry on the side plus the candidate, at
  the farthest of the position's stops and those brackets, and counts the
  worse of that and the per-order walk. Repro: stopped at 59,800, an add with
  an attached 59,000 used to count about 120 against a true 200 and now
  counts the 200. Sized and laddered stops read fail-closed: which of them a
  whole-position bracket replaces is venue-specific and unmeasured, so every
  lot is priced at the farthest stop of any size (Q6's sized ladder now
  refuses an add with its own nearer stop when the held position at the last
  sized stop is over the max loss, unless the venue's listed worlds fit it,
  TEAL-491 below). An entry with no bracket of its own
  (riding, unknown, or one an amend may have removed) that fills only after
  another entry's nearest possible bracket may have flattened the trade has
  nothing to close it: `beyondLastStop`, also when the candidate's bracket is
  the one that may flatten it. Once any bracket is in play it may have
  replaced the full stops, so a sized venue stop that flattens the trade
  alone, from the start or again from any flat, is such a point too,
  even when every visible stop is sized: an entry can install the Full stop
  itself (TEAL-491, edit run 1,292). In that case the flattening witness
  includes the fill that installs Full and its added size; a flat before
  that fill cannot cancel a bracket that does not exist yet. This holds
  wherever the bracketed entries rest. From each flat, a bracketed resting entry is walked both
  wholly and at its minimum fill (one lot when known), even at one set of terms:
  cancelling the rest can let a sized stop flatten it before a later stopless
  entry (TEAL-491 B2, edit run 1,250: the strict budget read 69.49 while that
  later entry was unbounded). This bounds the budget and the exact walk's
  fallback alike. From the start it closes only what is
  surely held there, the position and the fills heard: an at-once entry, a
  reserved rider or the candidate's at-once legs may fill in part or not at
  all (round 6, review B: short 0.015 beside a sized stop for 0.025 and
  stopless sells at its trigger read 51.33 with a 0.013 rider in flight,
  though the venue is unbounded if it never fills), and an entry that may
  have filled unheard (`worstFill`) may already hold part of its size, its
  bracket with it (the round-6 floor property: a stopless sell at a whole
  stop's trigger, beside a bracketed one that may have filled unheard, was
  left unbounded when that whole stop was made sized). With nothing held and
  nothing to fill at once, the start is a flat like any other, from which one
  bracketed entry fills first (round 6, review A B1: round 3 skipped the
  start on a side with no position, so beside resting stops a market opening
  stopped at 73.5 next to a sized stop-limit at 96 and a stopless buy at 88
  passed, and a sized stop made whole and moved closer left the venue
  unbounded). The opening's own attached stop is such a bracket (round 16,
  review A N1; round 3 of
  TEAL-485 reverted waiting for the first bracketed fill: a full stop may
  close the trade first, a bracket then replace the rest, and the sized
  stops close the trade again, review A's long 1 @ 100 with full stops at 95
  and 70, a bracketed buy at 93, a sized stop for 2 at 92 and a stopless buy
  at 90; with that sized stop for 1 only a walk from the flat at 95 finds
  it). A flattened trade keeps no stop. Ties: a stop
  fires on a touch, before an entry at its price can fill (TEAL-485, review
  A B1), so a stop or possible bracket at an entry's price does not cover
  it; an entry's own bracket exists only once it has filled. For loss,
  venues promise no order at one trigger: a stop may fire, an entry fill and
  another stop fire there. So the per-order walk is priced in every order of
  the events at each tied price, chosen at each price on its own, and keeps
  the worst: each order of the entries there, each stop before or after each
  of them (an entry's own bracket only after it), the stops between two
  entries worst exit first (round 4, review B B1: long 1 @ 60,000, a whole
  stop at 59,800, a sized stop for 1 and a sized stop-limit for 0.5 with its
  limit at 55,000 at 59,000, a whole stop at 58,000 and a stopless buy for 1
  at 59,000 read 2,332.53; the sized stop spent on the flat trade, the buy,
  then the stop-limit lose 2,832.03. CodeRabbit r4869130321: long 1 @ 100, a
  whole stop-limit at 96 with its limit at 80, whole stops at 90 and 70 and
  stopless buys for 1 at 96 and 90 lose 56 entry first at 96 and stop first
  at 90, where either order everywhere loses 46 or 36). Past six tied prices,
  eight events at one price or 128 orders in all, the orders are not walked
  and the trade reads as unbounded (fail closed, and no edit's bound: above).
  128 is 2 ** 7, the orders of one entry beside the seven stops a full group
  holds, so any single full group is priced; two entries beside six stops, or
  two tied prices of one entry and four stops each, are not (round 5: each
  order is a whole walk, and 256 of them took a stop-edit snap past 500 ms).
  Nor are orders past `MAX_TIE_WORK` (128 × 32) divided by the orders the
  walk holds: a full group is priced beside up to 32 working orders and
  stops (round 6, review B: a full group beside forty entries took 0.4 s per
  stop edit). A cancel list is trimmed to the fewest only up to 12 entries
  (`MAX_TRIMMED_CANCELS`); past that it names every entry found, which
  together still clear it. Both fail closed: neither ever admits more.
  The whole-position walk's sized flatten from a flat also walks the stops at
  that flat's own trigger after it, once a bracketed entry there has filled
  (round 4, review A B2: long 1 @ 100, whole stops at 95 and 70, a sized
  stop-limit for 0.9 at 95, a buy for 0.1 at 95 stopped at 60 and a stopless
  buy for 1 at 80; the whole stop at 95 closes the trade, the buy fills and
  its bracket replaces the stop at 70, the stop-limit closes it and the
  bracket goes with the position, so the buy at 80 is beyond).
  Stops at one trigger with no entry between them fire worst exit first
  (round 3, review A B2: a whole stop-limit at 96 with its limit at 88 beside
  a stopless buy at 96 exits both lots at 88, 20.14 rather than 16.18); stop
  first still decides what is stranded. Worst exit first is the worst of
  every order of such a run of stops: what they close together does not
  depend on the order, so closing it at the worst exits first costs most
  (review B N4). The
  shared walk stops only at exactly zero, so the gate ends each walk at the
  first stop that leaves the trade within `EPSILON` of flat (review B: 0.001 +
  0.017 against a stop for 0.018 leaves 3.5e-18). Hedge legs price on their own. `decideEntryStopAmend` and stop
  edits see the same pricing. In the per-order walk, an entry that fills
  once the trade has gone flat is closed by its own known bracket (round 16,
  review B F1: an admitted entry with its own stop past the position's stop
  read as unbounded on the next book). Known v1 limit (lead-accepted):
  adding to an open position with a farther attached stop prices the whole
  position at that stop.
- **A resting entry always carries a stop of its own** (round 16, review A
  B1, lead option 1 with option 2 as the fallback). A take profit or a
  manual reduce-only close, neither of which is ever gated, can flatten the
  position while an entry rests; the venue then drops the position's stops,
  and an entry with no stop of its own fills unstopped, an unbounded loss
  the gate cannot cancel. So `bracketStop: null` is legal only for an
  at-once part (every leg market with no trigger), which is part of the
  position before anything can flatten it. A resting (limit or trigger)
  part, a marketable limit included (the part it does not fill rests), that
  rides an open position's stops is sent with the farthest stop it was
  priced at: the outcome's `bracketStop` is the farthest of the venue's
  stops and every bracket in play (an unread one at the record). The host
  sends it attached, reserves it with that `bracketStop` and folds it into
  `farthestBrackets`. The gate prices the candidate as that reservation
  reads on the next book (riding the per-order walk, carrying the bracket
  on the whole position). If that bracket equals the resting limit, the
  gate moves it one price tick past the limit and re-prices the order; it
  refuses if no valid lot fits. Venue-valid orders retain admission parity.
  Otherwise it costs nothing where a single full stop bounds the trade; beside a ladder the whole position now prices at its
  farthest stop. `decideEntryStopAmend` refuses every removal
  (`removesEntryStop`) for the same reason. Host contract: the required
  `attachedStopOnResting` says whether the host can send a gate-named
  `bracketStop` attached to a resting opening order on this market,
  atomically with it, as it would the order's own `attachedStop`. False or
  unreadable (fail closed), a resting order with no `attachedStop` refuses
  `restingNeedsStop` ("This venue can't attach a stop loss to a resting
  order of this type.", then what the gate admits instead), flat as well as
  open, since a flat resting order's planned-stop bracket could not be
  attached either; a market order still goes. Round 17 (NX): the message no
  longer says to add a stop loss to the order, since the host passes no
  `attachedStop` on a resting order where it cannot attach one, so a stop on
  it can never clear it (flat with no planned stop the refusal is `noStop`,
  which advises nothing). TEAL-482: the same size at the market is refused in
  about a third of these, so `restingNeedsStopAdvice` checks every offer
  against the gate on the same book (message only, the decision is
  unchanged): the market order when it is admitted; the size that fits when
  only part is; beside sized stops, where new size at the market rides no
  stop, a whole-position stop at the farthest stop already priced, then the
  market order or the size that fits beside it; otherwise "A market order
  would not be sent either." and that refusal's own text. A
  resting rider reserved with `bracketStop: null` before round 16 is still
  read as having no stop: flat, every opening on its side refuses
  (`beyondLastStop`) until it leaves.
- **A send in flight may land late** (TEAL-801). Every walk fills a send at
  its own level before price passes it; it may instead land after price
  crossed that level and stops past it fired, then fill at its terms or
  better. Rows cannot: the matching engine fills a resting order before price
  passes it. A send with its own stop is bounded wherever it lands: the
  bracket attaches at the fill, fires at once where price already passed it,
  and the lot loses no more than in time. Every resting send carries one
  (above), so TEAL-695's independent single-term reservations need no late
  listing. The TEAL-801 properties land each send at its level, after any
  later stop or bracket, or past them all, beside closer edits, riders and
  openings: admitted edits and openings stay within the larger of the max
  loss and the worst before (`TEAL_801_EDIT_RUNS`, `TEAL_801_OPEN_RUNS`).
  A stopless at-once rider (`bracketStop: null`) rests on the at-once
  premise: landing after the stop it rides fired, nothing closes it. Listing
  that world would refuse every stopless market add, so the premise stays,
  pinned long and short; such a book is already unbounded late, and an edit
  beside it raises no late worst case.
- **The venue's listed worlds may clear what the strict walk refuses**
  (TEAL-491). The strict walk is an upper bound: the whole-position view
  prices every lot at the farthest stop or bracket and lets sized stops
  flatten the trade wherever a bracket may have replaced the full stops, and
  the per-order walk walks no entry's own bracket before the trade first goes
  flat. Where a book is simple enough, `exactVenueWorlds` lists every world
  the venue may play instead: every set of entries the trader keeps (a send
  in flight may never fill), each kept entry but a heard fill filling wholly
  or only in part (a send in flight, the opening, or a resting entry the trader
  cancels once part has filled), every order of what fills at once (the last
  one's bracket can govern every lot; `withReservations` gives reservation
  order, not execution order), each bracket scope (closing its own size, or
  replacing the whole stops, earlier Full brackets, any set of the sized stops
  and earlier Partial brackets unless it keeps them) and what a flat drops
  (nothing, position-scoped Full brackets, or every bracket), each walked in
  every order at each tied price, a fired stop
  gone. Standalone stops survive a flat. A filled entry's per-order bracket
  may survive it or go with it: Bybit cancels Partial TP/SL when the position
  closes (TEAL-587: held 1 @ 100 beside a Full stop at 90 and a stopless buy at
  88, a market add stopped at 86 was cleared at 30 by keeping that bracket past
  the flat; on Bybit the buy then fills unstopped). The oracle's
  `dropOnFlat: 'all'` is that world. Unknown scope never supplies evidence for
  cancelling a normalized stop.
  Opening property run 80 is pinned as a master/branch control under this premise. Bybit's
  normalized `extra.stopScope` carries Full and Partial TP/SL as `position`,
  preserving their whole or sized quantities, and a native standalone stop as
  `standalone` (TEAL-528). The field names lifetime, not closing quantity. A known
  position stop cancels on flat in the strict walk, exact worlds and oracle. An
  observed flat removes it before candidate or reserved market lots can supply
  any size. A resting entry may be cancelled or fill in part, so where an entry
  may fill at or past the first flat reachable from the surely held size (the
  position and heard fills, through the venue stops alone), the strict per-order
  walk lets no position stop past that flat close anything (TEAL-575: held 1 @
  100, a stop for 1.5 at 71, two position stops for 1 at 61.5 and stopless buys
  at 82 and 65 read 48.52; cancel the 82 and the 65 fills unstopped). Those
  stops then give no stopped part (`flatDroppedStops`, like `worldsUnpriced`),
  before or after an edit: a farther edit on an unbounded trade gets no headroom
  from one, and one moved past that flat still refuses (reviews A and B of
  #4302, both rounds). Nor does an opening amend take headroom past the max
  loss from such a reading (round 3), nor a closer edit credit the entries it lists
  as beyond as already stranded (`newlyBeyond`, round 4). Fail closed: the walk may over-read where only entries before that
  flat need them, and the listing can still clear a decision. Missing scope
  retains the strict fallback.
  Full80 / sized85→95 / bare90, its Partial80 variant and the standalone80 control are checked for both
  sides without an exclusion. The generated baseline stops are standalone.
  Such a book:
  venue stops (one past the market fires first, at the
  market, and only where nothing fills at once), resting limit entries on the
  loss side and market sends in flight, each entry's bracket known or known
  to be none and strictly beyond its fill; no reservation at other terms, no
  unanswered amend, unheard fill, unread bracket, trigger or chase entry. At
  most 4 entries (opening legs and heard fills included), 3 sized stops and
  60,000 walk steps per admission check or search (`MAX_EXACT_*`, a step
  counted once per fill configuration). A stop edit may check its requested
  price and then search with a separate budget; past any
  of them the strict walk decides alone. Fills in part (TEAL-491 review): each
  world is walked in every fill configuration at once, every entry that may
  fill in part filled wholly, then each alone at one lot. Where every branch
  agrees across them at every fill size, each order's loss is affine in the
  fills, so its worst is at a corner and these bound it. Where a sized stop, or
  a bracket left standing once flat, flattens some fills and not others, the
  walk splits the fills there and each part goes on alone (`ExactFills`,
  TEAL-559). Where a resting entry that may fill in part
  rests at a stop's or bracket's own price (a part may fill before it fires
  and the rest after), or on an inverse market valued in quote (the loss then
  depends on which lots a stop closes), the listing is undefined and the strict
  walk decides alone. Every bracket independently chooses its scope (the
  opening's attached stop included): Bybit's `tpslMode` is per order, and a
  Full position stop set elsewhere may sit beside our Partial brackets.
  A later Full bracket either replaces earlier Partial brackets or leaves them
  working beside it, as Bybit does (TEAL-559): the surviving Partial can
  flatten the trade and take the Full bracket with the position
  (`listExactVenueWorlds` exposes the listing to tests). A world is walked only
  where it makes a choice no walked world made the same way (`met`); it is
  charged one step otherwise.
  The listing includes every combination within the same work budget; a world
  mixing scopes can refuse what uniform scopes would admit (review A of #4223, B3:
  long 0.03 @ 60,000, a whole stop at 58,700, a sized stop for 0.06 at 58,900,
  a buy for 0.03 at 59,000 stopped at 57,900; a market buy for 0.04 stopped
  at 59,300 fit at a listed worst of 91.17, and with the opening Partial and
  the buy Full the venue loses 133.13 past a max loss of 100). The budget reads
  what the decisions act on (TEAL-525): where the strict walk reads the trade
  over the max loss or unbounded and the book's worlds can be listed,
  `readEnforcedRiskBudget`'s committed loss is their worst (`listedCommittedLoss`),
  with `overBy`, `remaining` and `restingEntriesRisk` from it, no entry beyond the
  last stop and no unbounded warning when it is bounded. Outside that scope it is
  the strict walk's, as before. Its stop state, slices and the venue floor stay
  the strict walk's, and its `availableSize`, probed through `decideEnforcedRisk`
  with an assumed market fill, follows the gate, the listing included (beside
  the TEAL-482 sized ladder with 0.01 to spare it reads 0.01 where it read 0).
  A stop edit's reading lists the book as it stands once the edit lands, its
  stop row moved, not an override: the listing declines an override of a stop
  past the market but lists that stop in place (round 7 of #4291: the budget
  read 48.99 of 50 while a farther edit refused as already over).
  The same reading decides `overRisked`: an opening, an opening amend
  (`decideOpeningAmend`, which also takes its headroom from it) or a farther or
  smaller stop edit is refused as already over only where it reads over, and otherwise
  judged as any other (a smaller stop then searches the listing for the smallest
  size it admits, `exactSmallestStop`, and a stop-limit moved past its own limit
  is offered its limit, or the farthest tick short of it, as `exactFarthestStop`
  finds). An opening's refusal carries that reading as `committedLoss`; one
  beside entries the strict walk strands, where every listed world is bounded,
  is judged by its own walk, and neither it nor a stop edit warns the trade is
  unbounded then. A stop edit whose book before cannot be listed passes where
  every listed world after is within the max loss (`exactlyAdmits`). An
  entry-stop amend refuses as already over only where the budget reads the book
  before it over too; the book after carries the amend, which the listing
  excludes, so the amend itself is judged by the strict walk. A stop edit the strict walk refuses (`beyondLastStop`,
  `exceedsMaxLoss`, `overRisked`) or snaps passes as asked where, in every
  world (the same entries kept, order of fills at once, scope and drop), the
  trade after it is bounded and, at every fill size, loses no more than the
  max loss, or no more than that world before: each outcome after (one order
  of the ties, over the fills it stands for) is matched by some outcome before
  that loses at least as much at every one of those fills. Different outcomes
  after may be matched by different ones before (TEAL-559: one outcome before
  no longer has to cover them all); a stop moved closer at
  its size (or larger and not farther) may also leave a world unbounded that
  already was, where no kept entry may fill in part, leaving no lot more open and its stops realizing no more than the
  larger of the max loss and what they realized before. A stop resized
  between sized and whole pairs with both of that world's scopes before, held
  to the less. A farther edit it cannot admit as asked snaps to, or names as
  `maxLossPrice`, the farthest tick past the strict walk's max-loss price
  that the listing admits (a bisection, the tick it returns walked).
  `maxLossStopPrice` stays the strict walk's. An opening that fills at once and the strict walk refuses
  (`beyondLastStop`, `overRisked`, `exceedsMaxLoss`, `notFullyStopped`,
  `needsAttachedStop`) or caps fits where every world with it held from the
  start (its attached stop its bracket), it and every send in flight filling
  wholly or in part in either order, is bounded within the max loss;
  otherwise it caps by bisection, each size it admits walked (the worst need
  not grow with size, so the cap may stop short of the most that fits).
  A limit resting on the loss side with a stop of its own is judged the same
  way, filling at its price on the walk or never: refused, an add beside a
  whole stop and a sized stop left farther out read 0.4991 of 0.5 once it
  rested. Under auto stop loss it must fit without its stop too (TEAL-1181);
  a trigger leg is never listed.
  Soundness: the listed worlds include every world the gate's premises name
  (and every world of the properties' oracle, `walkVenue`), so a
  world-by-world bound holds in whichever world is real; nothing is inferred
  between sizes or prices. Both counterexamples stay refused: review A's opening
  (long 1 @ 100, full stops at 95 and 70, a buy at 93 stopped at 80, a sized
  stop for 2 at 92, a stopless buy at 90) and round 3b's stop edit (above);
  the opening and stop-edit properties generate both families. The TEAL-491
  review's three are pinned as refusals, long and short, each admitted past the max loss before fills in part and
  execution orders were listed (no fee or buffer, long 1 @ 100): beside a sized
  stop for 1.5 at 98, a whole stop at 90 and a stopless buy for 1 at 95, a
  market buy for 1 stopped at 90 (max loss 100) is safe filled wholly (25) and
  unbounded filled 0.5; beside a whole stop at 90 and a buy for 1 in flight
  stopped at 80, a market buy for 1 stopped at 95 (max loss 45) loses 60 if it
  executes first; and beside a whole stop at 90, a sized stop for 1 at 92 and
  buys for 1 in flight stopped at 80 and 95, moving the sized stop to 85 takes
  the world where the one stopped at 80 executes last from 48 to 55. The
  oracle's `walkVenue` independently varies each bracket's replaced sized-stop
  subset, whether a Full bracket keeps earlier Partial brackets (`mixed`), and
  cancellation of position-scoped Full stops on flat. It fills
  each entry wholly, one lot or half (the rest
  never, or later at its price), and the opening property walks the opening
  and the send in flight wholly or in part, its brackets in every order. Both
  properties also read the budget (TEAL-525): never below the venue's worst
  case, and within the max loss right after an admission where the book can be
  listed. The opening property's books with reservations at older terms or
  unread brackets read strict, and may read over or unbounded right after an
  admission, as on master (at most 1 in 500 runs each). A farther edit the
  venue would hold is refused only where the reading of the asked book is over
  too: the listing cannot reach it (seed 5,100,001: 1 in 10,000 runs).
- **Open, an entry whose stop is unknown prices at the record too** (round
  15, lead decision closing round 14's open question, fail-closed). Unknown
  means its row shows no `stopLoss`, no reservation holds a bracket for it
  and no amend named one (placed elsewhere, or before a reload on a venue
  whose rows do not report the attached stop), or an amend removed a stop
  nobody read (the reservation's `bracketUnread`, through `bracketUnreadOf`
  or a working entry's `bracketUnread`). Such an entry may carry any bracket
  no farther than `farthestBrackets`, a nearer one, or none: it joins the
  whole-position pricing at the record, its unread stop may flatten the trade
  just past its fill (so an entry with no bracket of its own that fills after
  it is `beyondLastStop`), and with no bracket of its own it is beyond once
  another entry's bracket may have flattened the trade. With no readable
  record for the side, every opening on the side refuses `unknownBracket`, as
  when flat; reduce-only orders and closes always pass. The refusal names
  each entry (`unknownBracketEntries`: order id when known, side, price,
  native size). Its message offers an entry-stop replacement only when the
  host proves order scope and replacement, the amend is admitted, and the
  projected book admits at least part of the requested opening (TEAL-479).
  Otherwise it offers cancellation (`unknownBracketMessage`). A heard
  fill the position does not hold yet is named with `filled: true` and
  worded as a fill to wait out, not an entry to cancel (review A N4). Known
  v1 limits (lead-accepted): with a position open, a resting entry whose stop
  the gate cannot read prices the whole position at the farthest bracket on
  record; with no record, openings on that side refuse until the trader
  cancels it or a confirmed replacement makes its bracket known. An entry
  with no readable bracket of its own that fills after
  such an entry, so two such entries (riders reloaded on a venue whose rows
  do not report the attached stop), read as unbounded until one is
  cancelled or resolved by a confirmed replacement; the `beyondLastStop`
  refusal names them (below). Venues refuse a
  stop at or through a limit entry's price, so an entry filling at the same
  price as an unread one fills first and is not beyond (review B F3: pricing
  it as beyond would lock same-price ladders).
- **`attachedStop` premise: atomic AND order-scoped, as defence in depth**
  (round 12, NX; round 13; round 14; round 16). The gate does not rely on the
  stop being order-scoped: flat and open, it prices every bracket as if it
  could govern the whole position, an entry with no bracket of its own as
  stranded wherever any bracket, or a sized venue stop once a bracket may
  have replaced the full ones, could flatten the trade before it fills, and
  every resting entry it admits carries a stop of its own (above). Scope
  still matters in one place: a resting entry with no bracket of its own,
  which the gate no longer admits (a pre-round-16 rider, or one placed
  outside the gate), is stranded by a take profit or close under either
  scope. A host still passes `attachedStop` ONLY when the
  venue places that stop atomically with the entry (accepted or refused
  together) and scopes it to the order. Where the venue sends the bracket as
  separate orders after the fill, or where atomicity or scope is not known,
  the host passes no `attachedStop`, and a flat order with no planned stop
  refuses `noStop`. An `attachedStop` at or past the reference price on the
  wrong side refuses `ownStopWrongSide` (TEAL-1281), where a planned stop
  there refuses `noStop`; a
  trigger ahead of the market is judged where its order fills, so a stop
  between the market and a stop entry stays valid, attached or planned
  (`plannedAtFill`). An order that fills only at or past its own stop refuses
  `ownStopWrongSide` too, with or without an open position. That reason has no
  auto stop loss wording: waiting for auto stop loss's stop never clears it. TEAL-478 measured each venue on mainnet: the per-venue
  matrix (atomic and order-scoped) is
  `docs/plans/callers/teal-478-attached-stop-scope.md`. Only Hyperliquid was
  measured through a partial fill and a position flatten; the resting remainder
  did not fill during observation. These behaviours were not measured on the
  other venues. Bybit now sends
  `tpslMode: Partial`, so its attached stop is the order's own (without it
  one Full stop covered the position); Phemex and HyroTrader stay
  position-scoped. The admitted venues and resting kinds are
  `attachesStopOnResting` in `enforcedRiskPlannedStopVenues.ts` (TEAL-465),
  which hosts pass as the book's `attachedStopOnResting`; resting limits,
  and a trigger (stop) entry on Bybit linear only (TEAL-1286: a venue needs the
  stop order-scoped and covering a part fill). `attachedStopHeldBy` beside
  it says where auto stop loss cannot move such a stop afterwards, and why
  (TEAL-1004): a host whose stop follows the order refuses an add that needs one
  moved there. A venue admitted to the first list goes on the second until its
  rows are proven to move; the test beside them enforces it.
  `entryStopRefusedOn` (TEAL-1038) says which entries the engine refuses when
  they carry a stop: hosts pass it as the book's `entryStopRefused`, and a
  resting one refuses `restingNeedsStop` even with its own `attachedStop`.
  `partialStopMinimum` (TEAL-1424) is what a stop loss closing only part of a
  position must be worth at its trigger price: hosts pass it as the book's
  `partialStopMinimum` on a side Auto SL does not manage, and leave it off where
  it does, as Auto SL keeps a stop for the whole position there.
  `marketEntryStopLimit` bounds a market entry's; the host refuses past it. Its
  `placesRealStopWhileFlat` (design Q8) is false everywhere: no venue was
  shown to keep a real full-position stop while flat, so a stop placed while
  flat stays a planned stop. Each entry cites its mainnet evidence; an unknown
  venue reads false.
- **Brackets: the row, its reservation and the record.** A row's bracket is
  the farther of its own `stopLoss` and its reservation's (`withReservations`
  hands a deduplicated row its send's through `bracketStopOf`). An entry with
  neither (placed before a reload or elsewhere, on a venue whose rows do not
  report the attached stop) is bracket-unknown. The host keeps
  `farthestBrackets` (required) durable beside the planned stop and folds in
  every planned stop, every `bracketStop` an outcome names and every bracket
  an entry stop amend sends (a reload forgets the amend, and only the record
  then holds it; `decideEntryStopAmend` folds it itself, so the order of the
  host's fold and the decision does not matter). The record
  only grows: v1 has no automatic reset (lead decision, round 12). It comes
  down only through the trader's explicit Clear, a host-side override behind
  a confirm that bumps a server-side generation; the core never resets it and
  assumes no reset. The record fails closed except after a Clear: that is an
  accepted override, and it can under-price an entry another device has in
  flight. Because the record only grows, the host must keep the trader's
  Clear reachable wherever an over-priced side can lock openings (review B
  F2): after one wide stop, every unread entry prices the whole position at
  that width until it is cleared. With the side's value missing or unreadable, a bracket-unknown
  entry refuses every opening on the side (`unknownBracket`, also when the
  order brings its own stop) and the budget reads null; reducing orders still
  pass. With no planned stop (round 12, CodeRabbit), an order riding no stop
  has none (`noStop`): only one with its own `attachedStop` is admitted. Once
  a position is open, the venue's stop rows and every known bracket on the
  side price as above, and every unknown one at the record (round 15). A row's `knownStops` (`withReservations` supplies them
  through `knownStopsOf`) are every bracket its send and amends carried, kept
  in the reservation's `knownBrackets` once answered: a row showing one
  amend's bracket still prices at the farthest of them.
- **An amend of an entry's attached stop is gated and keeps the farther
  bracket** (round 13, review A N4). The host passes the new bracket to
  `reserveAmend` as `bracketStop` (a price, or null when the amend removes
  it). Until the reservation leaves, the entry prices at the farther of its
  old and new brackets, answered or not; a refused amend (`releaseNotSent`)
  reverts it, and an unknown old bracket stays unknown. Removed, the entry
  may have no stop: flat, the side has no bound and every opening refuses
  (`beyondLastStop`). Removing a stop nobody read keeps that stop possible
  (`bracketUnread`): open, the entry still prices at the record. Before sending, the host passes the book read without
  and with the reserved amend to `decideEntryStopAmend`: closer passes unless
  it strands an entry anew (TEAL-485, above), and otherwise refuses
  `beyondLastStop` naming the entries to cancel;
  a removal always refuses (`removesEntryStop`, round 16: a resting entry
  needs a stop of its own); farther, or added where no stop was read, passes
  only within the max loss (an over-risked book may count more than the venue
  holds, so it bounds nothing), and otherwise it refuses (never snaps), and
  the host reverts the amend and does not send it. Its message says what was
  refused ("not added" where `fromStop` is unknown, "not moved farther"
  otherwise) and offers moving it closer only where there is a stop to move. It
  prices `after` with the new stop folded into the side's readable
  `farthestBrackets` itself (round 16, NX), so it does not matter whether the
  host has folded it yet; a missing record stays missing (an unread entry
  still refuses). The host still folds the new stop into its durable record
  when it sends the amend.
  The TEAL-479/512 absent-capability digest baseline includes TEAL-736's exact-world
  correction for duplicate known-bracket evidence. Both 40k seeds were compared
  against the old core and a control containing only that correction; new admits
  were bounded by the independent venue walk before refreshing the digests.

- **An accepted replacement can resolve an unread entry stop (TEAL-479).**
  The host supplies `entryStopReplacementOf(row)` with `scope: 'order'` and
  `replacesPrevious: true` only when no older attached stop, including one
  belonging to earlier fills, can remain live. `decideEntryStopAmend` receives
  the exact venue `orderId`. Its existing allows remain unchanged; otherwise,
  an add to an unread entry may pass only if the projected known book is
  independently bounded within the max loss. It cannot pass farther than a
  readable pre-edit `farthestBrackets` record, even when the host folded the
  proposal into its later book first. A newly created record cannot bound
  unrelated unread entries; an existing record's later widening still counts.
  Owned unabsorbed fills receive the
  replacement only through their matched venue order identity; unrelated
  fills stay unread. Position-wide, mixed or unknown scope,
  or an older stop that may survive, retains the strict decision.
  After the venue accepts, `acknowledgeSend` also needs `accepted: true` and
  `confirmedBracket: { stop, scope: 'order', replacesPrevious: true }`, with
  `stop` exactly matching the pending amend. This resolves unknown and null
  brackets, retaining every older known bracket, price/size layer, prior fill
  and `olderRest` rule. Timeout, unanswered and refused amends never supply
  this evidence. An answer that arrives after a newer amend's answer already
  settled the stop amend still counts (`lateConfirmable`): only the newest
  stop amend so settled, only until a stop amend is reserved after that or
  settled, a read shows the order with no stop, or its own answer comes (any
  answer, or a `releaseNotSent`, ends it). A stop amend already pending then
  keeps layering its own stop, exactly as when the answer is on time. Its id
  stays taken meanwhile. A stop amend that timed out on its own is final, as
  before. A read issued after acceptance that explicitly reports no
  stop (`stopLoss` present but invalid/undefined) revokes the confirmation,
  independently of position-read success and later unrelated acknowledgement
  cutoffs. An omitted unread field does not. Hosts must preserve that
  distinction: a complete stop-aware order listing with no stop must report
  absence explicitly.
  The host still folds every sent bracket into its durable record.
- **Host contract (TEAL-458): a stop with no readable trigger refuses every
  opening.** A reduce-only trailing stop or take profit the walk reads as a
  stop with `price` 0 or unreadable gives `noPrice` on every opening, and a
  working trigger entry with no readable trigger does the same. That is
  deliberate fail-closed behaviour; each host must put the trigger (or a
  trailing stop's current trigger) in `price`, or venues that report trailing
  stops at 0 until activated lock openings on those accounts.
- **Host contract (TEAL-461, TEAL-469), web: every TWAP slice and chase re-price is
  its own candidate.** The standalone CLI gates the whole algo once at start
  instead (Sam, 2026-12-13; `packages/cli-core/CLAUDE.md`). Every TWAP slice and chase re-price is its own
  candidate, gated and reserved when sent; a slice that cannot carry a stop
  refuses `restingNeedsStop`. Why: a TWAP or chase gated once could fire a
  later slice after a take profit flattens the position, and that slice would
  open unstopped.
- **Refusals carry their message.** `enforceOpeningRisk`'s `send: false` and a
  refused stop edit both return `message`, so every client says the same thing.
  An `unknownBracket` refusal also carries `unknownBracketEntries`, so a host
  can point at the entry the message names. So does a `beyondLastStop`
  refusal whose cause is unread stops alone (round 16, lead item 6): the
  entries whose unread stop may close the trade before another fills, or
  that may fill after, named so cancelling them clears it ("cancel it";
  `beyondUnknownMessage`). Other causes carry no cancellation metadata; a flat-book
  message still identifies unread blockers without promising that cancelling them clears it.
  `restingNeedsStop` offers only an alternative the gate
  admits now (round 17: adding a stop to the order cannot clear it; TEAL-482,
  above).
  A refused one-way flip sends nothing; its message says a reduce-only close
  goes through.
- **Every admitted opening send reserves** (design §4.4): market, limit,
  conditional, each scaled leg, chase and TWAP. `reserveSend` must run in the
  same synchronous step as the `enforceOpeningRisk` that admitted it, with no
  await between, once per part in the outcome's `sends` (each part its own
  order: `nativeSize`, `reduceOnly`, `reserve?`, `bracketStop?`; a multi-leg
  candidate scales each part's legs by its share). Each scaled leg of a part
  is its own order and gets its own reservation, with its own id, size, price
  and trigger: one set of `ReservationTerms` cannot carry a ladder's prices,
  and a single-leg part needs one. A part's `reserve` says how:
  `'send'` for every governed opening part, with its `bracketStop`;
  `'close'` (with `closeOnly: true`) for a one-way reduce-only part or close
  path that executes at once (no trigger, market or marketable), a credited
  closing part included, which the walk never prices but which takes closing
  credit until its evidence releases it; absent, nothing. A `closeOnly`
  reservation never throws `hedgeCloser`, so a host that misreads the
  position mode never blocks a close. An unsized one (`nativeSize` 0 or
  unreadable, a close with no quantity) takes the whole position's credit and
  is released only by rule 1, 4 or 5, never by absorbing a fill. A `closeOnly`
  send without a venue id is released only when no reduce-only order is open
  on its side at all, so with a stop working it waits for the trader's Clear. A reservation holds side, `leg` (`net` one-way, its own
  side's leg in hedge mode), native size, the assumed fill and a conditional's
  `trigger`, so the walk re-prices it at the current stops. The gate reads
  `withReservations(book, state, account, symbol)`. Only openings reserve: a
  hedge-mode opening send that closes its leg (a sell on `long`, a buy on
  `short`, Binance's non-reduce-only hedge closers included) throws
  `EnforcedRiskReservationError` with code `hedgeCloser`; a duplicate id throws
  `alreadyReserved`.
- **Ids are typed.** `venueOrderIds` holds only ids the venue returns as an
  order's `id`, in its exact format (from the ack, an amend or a resting row);
  `clientIds` holds what the host minted: the client order id it sent (matched
  against a row's or fill's `clientOrderId`), a chase/TWAP algo id (matched
  against an `extraEntries` id), or a local intent id. Only a venue id proves
  an order absent from a read. `reserveRestingEntries` names a resting
  reservation `restingSendId(account, symbol, venueOrderId)` (round 12,
  CodeRabbit): the same venue id on another account or symbol is another
  reservation, and `venueOrderIds` keeps the venue's exact id.
- **Rule 2: a live row only deduplicates.** While the send's own working row (or a
  chase/TWAP entry with its algo `id`) is in the book, row and reservation
  count once, and one row deduplicates at most one reservation. A row that
  fills, shrinks or leaves releases nothing.
- **Release evidence, all tied to that send, and nothing else.** No timer, no
  elapsed time, no unattributed position growth.
  - Rule 1, `releaseNotSent`: a throw before the send, or a definitive refusal.
    A send whose own fills were heard reached the venue: rule 1 leaves it.
  - Rule 3, `absorbFills`: its own fills, matched by venue or client order id,
    once the store position certainly holds all of them. `recordFill` journals
    every fill on the trade leg, reduce-only included and whether or not a send
    is held, from the store position as it is heard; until absorbed, a fill
    counts as a filled lot at its fill price. A fill is absorbed only if it is
    in every explanation of the position's move: a subset of heard fills plus
    whatever each held send may have filled unheard (up to what its heard fills
    leave unexplained). An unsized `closeOnly` send may have closed the whole
    position (round 12, review A, CodeRabbit), so while one is held any move
    its way may be that close's alone: nothing that could explain it is
    absorbed until rule 1, 4 or 5 releases the close, and a release or Clear
    of it blinds a leg that cannot resync. Past 14 unabsorbed fills on
    a leg subsets are not enumerated: a fill is absorbed only where every fill its way explains
    the move and all the others with every unheard fill fall short of it. Hosts call it on every frame while
    the trade holds a send or a journal.
  - **Arrivals come in any order (TEAL-1150).** A fill keeps its venue `orderId`. Heard before the
    answer names its order, it counts beside the send, and `acknowledgeSend` (or `reserveAmend`, from the
    row's id) claims it once that exact id is bound, on the same leg and side; never by size, price or
    time. A venue read keeps such fills as `landedFills` while an answer is pending. Hosts call
    `openFillJournal` beside each `reserveSend`, with the store position then (null while positions are not
    loaded, and for a leg that reads zero on an incomplete list: a missing row is not flat), so a frame that
    beats the fill is not taken for the position before it, and call `absorbFills` after every fill and answer
    too, since no later frame need come. Unproven, both count, bar the accepted edge below: that puts a stop too
    near, where the opposite would put it past the max loss. `enforcedRiskReservations.test.ts` plays every
    arrival order.
    - **An order that rests leaves the early journal** (lead ruling, 2026-12-24). Once its answer, a timeout or a
      row comes and none of its fills was heard, a send that can rest (anything but a market order with no
      trigger) is `restsUnfilled` and judged from its first fill: a frame that beats that fill counts twice until
      a read. An early journal every send left on the leg rests in is dropped; beside an add still in flight it
      stays for the add, and the resting send keeps its own start (`firstFillAt`). The ledger applies this, not
      the hosts, but only to a journal opened with `openFillJournal`: one a host builds by hand gets no resting rule.
    - **Accepted edge, only for an order that fills at once** (same ruling). An unreserved order's frame that beats
      its own fill (against the premise below) and matches our heard fill makes the count LOW by our fill, until
      our own frame or the other order's fill. A host must not move a resting stop farther until the
      position moves by our fill, the other's fill comes, the exchange's own answer asked for after the fill agrees, or
      the side closes: web `countMayBeLow`, box resident `count_may_be_low`. Time alone is no proof.
  - Rule 4, `applyVenueRead`: an open-orders read issued no earlier than the send's
    `readAfter` (set by `acknowledgeSend` at the ack or timeout, at least one
    venue round trip later) that proves its order gone, applied once the
    positions read issued after it is in the store, and only when that read has
    a position for the send's leg. With a venue id: no live order carries it or
    the send's client id. Without one: no opening order is open on its side at
    all. A read issued no earlier than a journal's `baselineAt` resyncs it; a
    send it releases while its leg's journal cannot resync, and that may have
    filled unheard, blinds that leg (keyed by account, symbol and leg).
  - Rule 5, `clearReservation(state, sendId, at)`: the trader's Clear. Its heard
    fills the position does not hold keep counting (`clearedSide`) until
    absorbed. A cleared send that may have filled unheard blinds its leg until
    a read issued no earlier than `at` resyncs it (creating the journal when
    none exists), what no heard fill explains keeps counting as a filled lot at
    its worst terms until that read, and the leg's unowned fills on its side
    count too. The trader clears an order the venue shows final; its unheard
    fills are covered either way.
- **A market rider's unabsorbed fill never wedges a side, with one accepted
  edge** (round 17, lead merge requirement). The edge (review A N1): a rider
  that timed out with no venue id, sitting beside a resting entry, stays
  blocked until the trader cancels that entry; the next read then releases it.
  A market rider is an at-once opening admitted riding an
  open position's stops, reserved with `bracketStop: null`
  (`src/order/enforcedRisk.ts`). Until released, its heard fills and its
  unheard remainder are entries with `stop: null`
  (`src/order/enforcedRiskReservations.ts:1152`, `:1175`), so once the
  position is flat they read as filling past the last stop and every opening
  on the side refuses `beyondLastStop` (`src/order/enforcedRisk.ts`).
  Three evidence paths release it, each tested on its own, long and short:
  - (a) A position frame that absorbs the fill: `absorbFills`
    (`src/order/enforcedRiskReservations.ts:889`) credits fills in every
    explanation of the move, and `releaseAbsorbed` (`:416`, called at `:922`)
    drops a send once all of its size is absorbed. Under the premise that
    every fill is heard before its frame, the flat frame always releases it.
  - (b) A venue read issued no earlier than `readAfter`: `applyVenueRead`
    (`:956`) releases a send whose order the read proves gone (`:964`–`:980`,
    the `readAfter` gate at `:969`–`:970`), fill heard or not, and resyncs the
    journal (`:986`). Without a venue id (a timeout), the rider is gone only
    once no opening order is open on its side, so beside a resting entry the
    trader's cancel (never gated) comes first.
  - (c) The trader's Clear: `clearReservation` (`:583`, `:590`) drops the
    send. What the position may not hold yet keeps counting as filled lots
    with no bracket of their own (`clearedSide`, `:1095`), which are
    bracket-unknown and price at `farthestBrackets`
    (`src/order/enforcedRisk.ts`), so an opening that fits is admitted.
    With the record unreadable they refuse `unknownBracket` until
    path (a) or (b) shows the position: fail-closed, not a wedge.
  - Nothing releases on time. `acknowledgeSend` at the answer or timeout
    only sets `readAfter` (`src/order/enforcedRiskReservations.ts:494`), and
    a read issued before it proves nothing gone.
  - The core models Clear only as the ledger operation. Its three guards are
    host obligations (TEAL-469): the trader's confirm, the server-side
    generation bump, and refusing the Clear while this device has an opening
    order working on that side or a send in flight there. A send is in
    flight from when it is sent until it is resolved: by an answer, or by a
    venue read issued no earlier than its `readAfter`. A timeout alone
    resolves nothing: its outcome is unknown and the order may be working, so
    it keeps refusing the Clear until such a read. Answered as resting, it is
    a working order and refuses; answered and no longer working, it does not.
    That cannot wedge, bar the accepted edge above (a timed-out rider with no
    venue id beside a resting entry waits for the trader's cancel of that
    entry): the read that resolves a timed-out rider is path (b), which
    releases it. The reservation does not record answer against
    timeout, so the host tracks resolution (TEAL-469).
  - The round-17 property (2,000 runs, long and short, 1-3 riders answered,
    timed out or unanswered, fills heard whole, split, in part or lost,
    frames at random, a take profit flattening) ends every blocked run with
    one path and counts 0 wedged runs (the accepted edge ends in path (b)
    once the trader cancels the resting entry).
- **Journals outlive their sends.** A journal is dropped only when it holds no
  fill, is not blind and its leg holds no send, so the next send's baseline
  never misses a fill heard while nothing was held.
- **Every amend reserves, risk-adding or risk-lowering.** `reserveAmend` takes a
  host-minted `amendId`, the venue order id and the row's client order id, and
  finds its order's reservation by either (an amend sent before the ack binds
  the venue id). An order no reservation holds throws `notReserved`: the
  host runs `reserveRestingEntries` on the current book first, so every amend
  lands on its order's pre-amend terms and never creates a reservation of
  its own. If it still throws, the order is not in the book (no row, or an
  unreadable remaining, which refuses every opening anyway): the host does not
  send the amend, refreshes the orders and retries. A cancel never reserves
  and always goes through.
  It holds the order's new worst case: what it filled since reserved
  (the most of the row's filled and the heard fills) plus the new remaining.
  Amends send a new total quantity (round 12, reviews A N1 and B): on a venue
  whose amend or replace sets a new remaining instead, `nativeRemaining` must
  include what the old order can still fill before the replace lands. Host
  premise (round 13, review A N1, review B N6): the venue refuses an amend
  whose new total is below what the order has filled, and the host answers
  such an amend `accepted: false` (or `releaseNotSent`), never accepted.
  Where a venue accepts one, fills its row does not show yet are undercounted
  (a sim measured 5.48 counted against 8.30). Bybit, Binance and OKX refuse
  them.
  Each amend is a layer (`pendingAmends`, with `settled` the terms before
  them); while any is pending every layer counts on its own, less a row only
  where the row shows that layer's price and trigger. That holds for the
  settled layer too (round 11, review B B1): a row at the amend's terms, an
  optimistic `Updating` one or a venue frame alike, covers only the amend, and
  the old terms the venue may still hold count until the amend is answered.
  `reserveAmend`'s size uses the same basis as the reservation: once a resting
  reservation's earlier fills are confirmed, the row's whole filled counts
  (review B B2). Rows are never replaced: a row at other terms (the old ones
  during the amend, or on a cancel-and-replace venue the replacement not yet
  shown) counts at its own. Settle under the `amendId`:
  `releaseNotSent` reverts that amend alone, back to the terms under it, so
  a refused amend ("already filled") keeps what the order may have filled
  unheard; `acknowledgeSend` settles it and older ones, at its own size when
  `accepted`, otherwise at the largest any of them held, and then the order
  may still rest at the older terms (`settledUnaccepted`, below).
- **Lots filled under older terms keep their price.** A layer's size beyond
  its row may hold lots the order filled unheard before the amend applied. So
  that remainder pays no better than the worst fill among the terms the order
  has rested at since reserved (`priorFill` keeps the worst once an amend
  settles), buffered where that fill was a market one, and it is walked at
  every set of terms it may stand at, held from the start included (below):
  the order may still rest at its own, and a trigger past the last stop stays
  `beyondLastStop`. A later place at a worse price can price less loss, so no
  one place bounds the others (TEAL-504). The venue floor instead walks each
  entry at its own terms and fill (above). The walk entry carries it as
  `worstFill`. Heard
  fills count at their own price. A stale row's remaining can hold such lots
  too (round 11, review B's residual), so a row whose order has rested at
  worse terms than it shows (`priorFill`, or a layer) pays the worst of them
  through `worstFillOf`, walked at its own terms, until evidence proves
  otherwise: a venue read issued no earlier than the reservation's
  `readAfter`, with no amend pending, the leg's position, and the newest
  settled amend `accepted`, drops `priorFill`, since those lots executed
  before the answer and its positions hold them. Only then does a drag toward
  the stop free its budget. After an amend that was not accepted (a timeout,
  or an answer that says nothing) the order may never have applied it and may
  still rest at the older terms, which the read carries nothing to rule out
  (round 12, reviews A B1 and B B1, CodeRabbit): `settledUnaccepted` keeps
  `priorFill` until the order leaves, a later amend is accepted, or the trader
  clears it, and `olderRest`
  keeps where the walk reaches those older terms, so the settled terms are
  walked no earlier (the walk entry's `latestRest`). A later accepted amend
  clears both. Older terms that fill at once sit infinitely early on either
  side (a buy's `+Infinity`, a sell's `-Infinity`): held from the start, one
  more place the count walks (TEAL-504, below), never `noPrice` (round 13,
  review B N1: a sell's used to refuse it).
- **Every entry counts at the worst of every set of terms it may stand at**
  (TEAL-504, reviews A F1/F2 and B B1/B2 of TEAL-485 round 6). Two invariants,
  each a property over generated books:
  - **The committed loss is an upper bound** on the venue's worst loss over
    every world the gate models (`walkTrade`'s `searchWorlds`). An entry's
    places (`placeEntry`) are its own terms; older terms it may still rest at
    (`latestRest`, and while it may, the level of its worst fill); and held
    from the start, its bracket with it, where lots may have filled unheard
    (`worstFill`) or older terms fill at once. Every place pays the worst fill
    of them all. The per-order walk is walked with each entry at each place
    and at every split of its size between two places where the walk's shape
    changes (a sized stop left exactly flat, found from a split just either
    side of each), and keeps the worst: between those splits the loss is
    linear in the split. Review A F1: long 0.01 @ 100, a stop-limit for 0.5
    at 99 limited at 50, a whole stop at 80 and a stopless buy for 1 at 85
    that may have filled at 100.5 counted 21.13 against a venue of 35.80;
    walked at 85 only, the held lots never met the stop-limit. A split can
    lose more than either whole: with whole stops at 95 and 60 beside that
    stop-limit and buy, held whole loses 28.1, resting whole 25.1, half held
    37.8 (the stop at 95 fires on a flat trade). The base world, each entry
    wholly at its latest place, gives the stop state and slices. Past
    `MAX_TERM_WORLDS` (48) worlds, or `MAX_TIE_WORK` walks over the orders
    they hold (ties too many to price count as a full group), or where the
    whole placements alone number more than 48, it adds one world holding
    each such entry in full at every place, priced so no lot it holds books a
    gain. With a live position-scoped stop, extra size can prevent a flat and
    retain stops a smaller world cancels, so this fallback instead reads
    unbounded and supplies no stopped-part or prior-loss bound (TEAL-528).
    Exhaustive worlds keep cancellation on flat. Otherwise, a lot held from
    the start pays no better than the market, one filled
    on the walk no better than its place, and every stop exits no better than
    the market at its trigger, nor than the reference. Every world's size is no more
    than the bound world's at each step, so it bounds every split (fail closed).
    Own brackets are the exception the size argument does not cover: a place
    one world does not use brings its bracket into the bound world, and once
    the bound world has gone flat a sized stop may take that place's extra
    fill first, leaving the bracket to close a lot that world keeps. The count
    stays fail-closed there only because each entry's bracket is also priced
    apart, flat and open (at the record, or the farthest bracket), and that
    dominates: review A of #4195 built such a book (long, flat, stops at 94,
    92, 87.95 limited at 30 and a whole one at 79; entries at 95, at 93 with a
    bracket at 88 resting at 87.9, and at 90 resting at 80), which counts
    188.18 against a venue of 62.34 with brackets on the other entries.
    Review A B1: priced at the worst fill, a lot held from the start below the
    market gained at the stops that closed it; long, flat, whole stops at 77
    and 78, sized 0.35 at 92.125 limited at 73.5, 1.05 at 98.125 and 0.3 at
    83.375 limited at 35.5, and a reserved stopless buy for 0.8 at 81.0625
    with older terms at 85.53125 counted 15.01 against a venue of 18.85.
    Splits within 2^-36 of an entry's size are one world: split points read
    off another split's walk differ in the last bits, and keyed exactly the
    search walked each copy anew until the budget ran out. The
    whole-position walk takes each place as a flatten point for the entry's
    bracket (review A F2: an amend that landed fills at its own terms, before
    the older ones, and its bracket may flatten the trade there), starts the
    sized flatten from each place, with a part of the size as small as it may
    fill there, and prices the entry at the worst exit over its places; where
    it is stranded it reads the latest place. Cancelling an entry the advice
    names cancels its order, so every check of a cancel drops each reserved
    entry sharing its id with it (an unanswered amend's layers).
  - **The venue floor is a lower bound** (above): it prices one world the
    venue may be in, each entry at one set of its terms (its own, or the one
    its row shows while an amend is unanswered) with the least of its
    brackets, so it never exceeds the worst. It may read below the venue; it
    never takes the count's worst.
- **Resting orders nobody reserved.** `reserveRestingEntries(state, book,
account, symbol, { at, hedged })` reserves each working opening row no
  reservation holds (placed with the mode off, before a reload, or from
  another device), skipping this app's Creating placeholders. Call it at every
  gate before reading the book, the amend's gate included: it is idempotent,
  and an order placed elsewhere counts only through its row until a gate
  reserves it. It is released only by its own evidence, like a send. What the
  row shows filled may be ahead of the store position, so it counts as unheard
  fills (`filledUnconfirmed`) until a venue read issued no earlier than the
  reservation, with the leg's position, confirms it (on a leg whose journal
  that read resyncs, or with none). The confirmation keeps as many heard fills
  as could be those earlier executions, so it never shrinks below the truth
  only while premise 1 holds (below). A `Creating` row from a send made while
  the mode was off is skipped, and counts only while its ghost lives.
- **Heard fills no reservation holds count** (round 10, review A N1). An order
  placed elsewhere can fill and leave before any gate reserves it. Each heard
  fill without a reservation that opens its side (one-way, either direction; a
  hedge-mode fill that shrinks its leg opens nothing) counts as a filled lot
  until the position holds it, as a cleared send's fills do. This app's own
  reduce-only fills count the same way meanwhile: an overcount until the frame.
- **Tolerances are relative to the size**, so a reservation of any positive
  size counts until its own evidence releases it.
- **State shape:** `{ sends, journals }` from `NO_RESERVATIONS`. A send carries
  `sendId`, `venueOrderIds`, `clientIds`, trade, `side`, `leg`, terms
  (`price`, `nativeSize`, `marketFilled`, `trigger?`, `amended?`),
  `bracketStop?`, `knownBrackets?`, `closeOnly?`, `readAfter?`, `absorbedNative`,
  `filledBeforeReserved?`, `filledUnconfirmed?`, `pendingAmends?`, `settled?`,
  `priorFill?`, `settledUnaccepted?` and `olderRest?`. A
  journal per trade leg carries `baseline` (null while blind), `baselineAt`
  and the unabsorbed fills (`sendId?`, `clearedSide?`, `signedNative`,
  `price`, `heardAt`). `enforcedRisk.reservationLedger.test.ts` checks, over
  a bounded seeded sample (`RISK_LEDGER_RUNS=40000` for the full sweep), that the
  gate's book covers what the venue may still put on the trade on each side:
  in size after every step, and in committed loss at a random quarter of them
  (not for its 1e-10-lot runs: the walk reads sizes under 1e-9 as flat), and
  that no reservation leaves, other than by a Clear, while its order may
  still fill or before the store holds its fills. Its runs include
  conditional entries whose amends drag the trigger past the stop, stalls
  (lost amends, vanishing rows, missing fill events), unsized reduce-only
  closes whose fills often go unheard, and another account resting the same
  venue ids. Three smaller properties put the gate in the loop. Concurrent
  one-way closers (4,000 runs, some losing 40% of fill events), each part of
  each outcome its own venue order, raced by the position's stop and take
  profit firing and by reduce-only and unsized closes, executed in any order,
  never let the venue open more than the gate admitted or past the max loss
  at its bracket. Planned-stop moves between entries sent with their own
  brackets, farther or nearer than the planned stop and folded into the
  record, the planned stop sometimes cleared, amends moving or removing an
  entry's attached stop through `decideEntryStopAmend` (applied at once,
  later or never; answered accepted, timed out or refused; the row showing
  either bracket or none), and market buys gated beside the entries (6,000
  runs), never take the entries' loss past the max loss, per order or with
  any entry's bracket acting on the whole position. Open positions (round 14,
  3,000 runs, long and short) with a full stop the trader tightens, limit
  entries riding it or with their own nearer or farther stops, reloads,
  amends moving or removing an entry's stop (applied at once, later or never;
  accepted, timed out or refused) and market adds gated beside them, never
  take the venue past the max loss under per-order or whole-position stops
  (the last bracket to fill replacing the position's stop, a flattened trade
  keeping none), over every set of entries the trader may cancel, and the
  gate counts at least that, or no bound when there is none. Since round 15
  half its runs use a venue whose rows never report the attached stop (a
  reload leaves every stop unknown), another device places entries this one
  never reserved, the host folds every bracket into the record and one read
  in ten cannot see it, where the gate must refuse every opening
  (`unknownBracket`). Since round 16 a take profit or reduce-only close may
  flatten the position at any step of the venue walk while entries rest
  (taking the position's stop and every filled entry's bracket with it), the
  host cannot attach a stop to a resting order on 30% of runs (a resting
  entry without its own must refuse `restingNeedsStop`, a market add still
  rides), and the venue's bound is never missing: no admitted state leaves a
  resting entry without a stop. The planned-stop property amends rows whose
  stop the host cannot read (`fromStop` unknown after a reload on a venue
  whose rows do not report it) and folds the amend's bracket into the record
  before deciding or only once it sends it. A second send inside
  an amend's gap (6,000 runs), the amend pending, accepted or timed out and a
  venue read maybe issued after its answer, never takes the venue past the
  max loss under any terms the order may still hold.
- **Premises the host must keep** (accepted v1 limits). These are not
  sufficient alone; they hold only together with the journal and blinding
  rules above. Loaded position lists supply explicit zero for each absent
  or flat leg (`net`, or `long` and `short`) to `absorbFills`,
  `applyVenueRead.positions` and `recordFill`'s `positionBefore`. Omission
  or null means unknown, including before load, and never releases fills.
  A fill of an order no reservation holds reaches `recordFill`
  before the position frame or venue read that holds it, and so does every
  execution of an order from before a gate reserved it (a resting
  reservation's confirmation sets what it keeps from the fills heard by then:
  one heard only later would be credited as a fill since reservation);
  `farthestBrackets` is kept as above; `readAfter` is past the venue's
  signing window, so nothing still in flight (send or amend) lands after a
  read that released it; the venue applies an order's amends in the order
  sent; the store position never falls back to an older frame; every gate,
  the amend's included, runs `reserveRestingEntries` before reading the book,
  and a live order's row is not dropped before a gate has reserved it; the
  store's rows hold the read's open orders before `applyVenueRead` runs, and
  an optimistic row reverts to the venue's when its amend is answered or
  times out (round 12, review B), so a row still at an amend's terms after its
  timeout is the venue's own; amends send a new total quantity, or
  `nativeRemaining` covers what the old order can still fill before a replace
  lands, and the venue never accepts a new total below what the order filled;
  `attachedStop` is passed only for an atomic, order-scoped stop (defence in
  depth only since round 14); every amend of a resting entry's attached stop
  goes through `reserveAmend` with its `bracketStop` and
  `decideEntryStopAmend` (round 13); a part whose outcome names
  `bracketStop: null` is sent with no stop and reserved with null, never
  with a stop the host chose (round 14). Since round 15 no premise asks a row
  to report its attached stop: an unread stop prices at the record beside
  venue protection. Flat without venue protection, an unread resting entry
  refuses unless its own bracket is known (TEAL-540).
  Absorption
  waits while overlapping sends' possible unheard fills could explain the
  move, and the send then double-counts until rule 4 or 5 releases it. A
  timed-out amend that never applied keeps its row counting beside the
  reservation until the order leaves, a later amend is accepted, or the trader
  clears it. During an
  amend the row counts beside every layer it does not show, a brief double
  count bounded by the amend's size, and a row whose order rested at worse
  terms pays them until a read issued after an accepted amend's answer (after
  one not accepted, until the order leaves, a later amend is accepted, or the
  trader clears it): both cost availability, not safety. An amend that only
  moves an entry's attached stop double counts the same way while pending,
  which `decideEntryStopAmend` sees. The
  gate's walk reads sizes under an absolute 1e-9 as flat; native lots on
  listed venues are far larger. The risk-currency helpers round each lot's
  loss to about 1e-6 of the risk currency (round 13, review B N5): splitting
  one entry into two moved a committed loss by 1e-6, and a forward model
  differs from an exact walk by at most about 1e-5, so a knife-edge admission
  can exceed the max loss by that much. Loss comparisons tolerate 5e-7 of
  rounding noise in the risk currency; quantities keep `EPSILON` at 1e-9.
  Two client-side limits remain (lead-accepted,
  round 11): an add that rides a stop which has already fired unheard (the
  add opens a position whose stop is gone; this also covers a take profit
  that closed the position unheard), and closers sent from other tabs
  or devices (this gate never sees their credit).

**Auto stop loss (TEAL-517) is the max-loss stop price, not new math.**
`autoStopPrice(book, side)` asks the existing forward walk which stop price
keeps the trade within its max loss in the world where Tealstreet holds it:
one whole-position stop on the side at price `p`, and every resting entry
(and every candidate leg) carrying `p` as its own attached stop
(`ModelOptions.entryBracketsAt`). It searches ticks with `maxLossStopPrice`'s
own search (`searchStopTick`), from the first tick past the deepest entry
outward. Rules worth knowing:

- **A resting entry must carry the same price as its own stop.** A take
  profit or close that flattens the position drops venue position stops, and
  an entry filling after that opens unprotected (round 16). Because every stop
  sits at one price, a position-scoped attached stop (Phemex, HyroTrader) is
  equivalent to an order-scoped one for this feature.
- **Auto stop loss owns one stop per side, by tag; every other stop is the
  trader's and never moves** (Sam, TEAL-645, 2026-12-15). Hosts pass
  `ownsStop` (with `stopOrderId`), which only narrows the loss-side stops (a
  profit-side take profit it accepts is never owned, or its limit would read
  as an owned stop-limit): owned stops are dropped and the one whole
  stop walked at `p`, while the trader's stay in the walk at their own trigger
  and size, so a nearer partial one lets `p` sit farther within the max loss.
  `ownsEntryBracket` likewise limits `entryBracketsAt` to the entries auto stop
  loss sent; a trader's entry keeps its own bracket. **Omitted, every loss-side
  stop and entry is owned** (the pre-TEAL-645 rule): a closer stop walked at its
  own trigger let the search land past the max loss once the host moved it too.
  **An owned stop-limit is its own reason, `stopLimit`** (TEAL-614): the walk
  prices one market stop, while a host move changes only the trigger and keeps
  the limit. It is not `unknown`, so hosts name the stop-limit and the one
  action (cancel it) rather than "can't price until data loads", and
  `autoStopOpening` does not size down for it. `autoStopPrice` and
  `autoStopOpening` answer on the book with the stop-limit as that market stop
  (`ownedStopLimitsAsMarket`), and only a price becomes `stopLimit`: a trade no
  stop fits keeps its own answer (`pastMaxLoss`/`noFit`, with the add floor or
  `blockedBy` it names), because telling it to cancel the stop-limit would
  leave it with no stop at all.
  A trader's stop-limit is walked as one. Ownership is read in
  `autoStopOwns`/`autoStopHeld` and the walk's `modelTrade`: a merge that
  drops it there still typechecks and silently owns every stop again (CHANGES
  of 6e1398c2). An opening (`candidateLegs`) is priced on `autoStopBook`,
  which reads `ownsEntryBracket` but not `ownsStop`: it moves every looser
  guarding stop, and the host puts back what it does not own.
- **The max loss is frozen per side at trade open** (`book.frozenMaxLoss`,
  stored by the host as `trade.enforcedRiskAutoStopFrozen` through
  `frozenMaxLossFor`). A frozen value applies only while its recorded
  `from` setting still matches, so changing the setting re-freezes. Without
  this a percentage max loss would chase the balance as the trade moves.
- **The liquidation clamp keeps the stop a buffer inside liquidation**
  (`DEFAULT_AUTO_STOP_LIQUIDATION_BUFFER_BPS`, 50). It returns
  `{kind: 'none', reason: 'liquidation'}` when that bound is already past the
  deepest entry; the host warns that the max loss cannot be expressed.
- **The stop never leaves the venue band** (Sentry F9H). A max loss larger
  than the trade can lose (1000 on a 45 notional) sends the search to its far
  bound, one tick for a long, which Bybit refused ("< 10_pcnt of base") on
  every retry and left the position with no stop. The price is clamped to
  `AUTO_STOP_MAX_ADVERSE_MOVE_BPS` (a 75% adverse move from the reference,
  inside Bybit's 10% and Hyperliquid's 80% bands; metadata publishes none) and
  marked `clampedByVenueBand: true`, present only when set. Nearer only loses
  less, so it is a safe outcome and warns nothing (`clampedByLiquidation` is
  then false, so no near-liquidation warning either). An entry resting past
  the band needs its stop past it too: the price is then one tick past the
  deepest entry, the nearest the entries allow. Never `unknown`, which NX
  does not warn on, so the side would silently keep no stop.
- **A venue that refuses the band's edge teaches a nearer band** (TEAL-643). Bybit's short ceiling is unknown
  and other venues may be tighter than 75%, so `autoStopMoveAfterRefusal` (`enforcedRiskAutoStopRefusal.ts`)
  reads a refusal into the book's per-side `autoStopMaxAdverseMoveBps` (beside `frozenMaxLoss`, so the
  host's maintainer, gate and previews all price with it), which only tightens the band. It is a move from the reference, never
  a price, so it still holds after the market moves. It reads only the refusal's words: Bybit's
  `N_pcnt of base` for the side the refusal names, Hyperliquid's `N% away`, otherwise a price-distance refusal
  (not count, precision, size or liquidation) halves the refused distance, never nearer than 25%. A named bound
  needs no refused price; a refused price inside the bound itself (before headroom) teaches nothing. Every answer is
  nearer than both the band and the refused price, so learning stops in a few steps. A nearer band does not by
  itself move the stop: an entry resting past it keeps the stop one tick past that entry. So the host compares the
  final price with the refused one, never resends it, and warns that the side is unprotected while it re-plans.
- **Venue support is metadata, not a list** (`enforcedRiskAutoStopVenues.ts`):
  `supportsInfinityStops` keeps a whole stop, everything else keeps a sized
  reduce-only stop. A refusal for `reduceOrdersLockPositionSize` was removed
  (TEAL-621): its one venue, Bitget, keeps a whole stop, and a test fails if a
  venue with that flag ever falls to sized stops. Binance and AsterDEX are refused by name: one whole
  stop per side that cannot be moved in place. Add a venue to `NO_GAPLESS_REPLACE` only
  with the reason it cannot move a stop without a gap.
  `autoStopPlacesBeforeCancel` names the sized-stop venues whose amend is a
  cancel then a new order (Bitrue): the host places the new stop first and
  cancels the old one after, both reduce-only. Where the venue refuses the
  second stop the host keeps the old one and warns; it never falls back to the
  amend's cancel-then-place gap.
- **An opening order no stop fits is sized down, not refused**
  (`autoStopOpening`, the 2026-12-11 "every entry point caps" rule). Where
  `autoStopPrice` answers `noFit` for the whole order, a whole-lot bisection
  asks `autoStopPrice` itself for the largest size that fits, every leg scaled
  by one factor; the host sends that size with the price as its stop and says
  it was sized down. `liquidation` and `unknown` are never sized down: the
  first does not depend on size, the second cannot be priced. The search is
  bounded (`MAX_AUTO_STOP_CAP_PROBES`) and refuses past it. **A `noFit` or
  `pastMaxLoss` answer says why** (`blockedBy`, TEAL-736): the stop can sit no
  nearer than one tick past the market (`market`) or past the deepest entry on
  the side (`entry`, a resting one or the order's own leg), and even there the
  loss is over the max. `pastMaxLoss` takes it from the search without the
  order. No other reason carries it, so a host can word the refusal from it.
  When no smaller order fits, `noFit` takes its `blockedBy` from one lot per
  leg, not the full request: a large add can exceed the entry bound even when
  an unmoved bracket is what refuses the smallest size (TEAL-736 review).
  Under a binding add floor (TEAL-844) that lot is asked without the floor:
  where it fits, `minStopDistancePct` names the floor, and only where it fails
  too does `blockedBy` name the market or entry. The two never appear together.
  **It names the bound only where the bound binds**: with every stop and entry
  bracket on the side at that tick, the trader's and the ones the tighten
  cannot move (a partly filled, unread or removed bracket) too, the trade
  still loses more than the max. The probe always runs, owned or not
  (`autoStopBookWith(..., everyEntry)`). Where it fits, a stop or bracket left
  where it rests binds, and `blockedBy` is absent: named, it read as "move the
  entry nearer", which only made each fill nearer its unmoved bracket
  (reviews of NX #11708 and #4348).
  Reserved `extraEntries` also carry the diagnostic price, with reservation identity preserved;
  ordinary admission leaves their terms untouched. An unpriceable diagnostic names no bound.
- **An opening is priced by the gate itself (TEAL-621).** With
  `candidateLegs`, each searched price asks the gate's own decision
  (`decideOpening` with `exactOpening`) whether the order fits on
  `autoStopBook`, with the price as the order's attached stop. `autoStopBook`
  is the book the host's send reads once its tighten has landed: every open
  loss stop on the side looser than the price (an entry's attached child
  included) moved there at its own size, tighter ones left. Where every
  standalone stop on an open side is a sized position stop
  (`stopScope: 'position'`, a Bybit Partial) and they leave part of the
  position uncovered, it also holds a reduce-only stop at the price for the
  rest (`AUTO_STOP_REMAINDER_ORDER_ID`): NX's pre-entry tighten places that gap
  stop before the send (TEAL-563). **It also moves the attached stop of every
  working entry `ownsEntryBracket` admits** (all, when omitted), as the host's
  tighten amends it (TEAL-736): its stop shown on its row, unfilled, its bracket
  read and not removed, at most one distinct known stop, and carrying a bracket
  looser than the price. All but the last are
  `autoStopEntryBracketMovable`, exported so a host that prices an own entry
  at the stop its row shows moves exactly the entries this does. The moved entry answers
  `bracketStopOf` and `knownStopsOf` with the price. The exact walk counts
  duplicate known stops as the same resolved bracket;
  a distinct known price still prevents listing those worlds. An entry
  shown only by a child stop row is not moved, as the send prices the row; the
  child itself moves like any loss stop.
  Left at the old stop, the gate priced every resting entry at it and whole-position pricing took that
  farthest bracket, so an add on a side whose entries rest was refused at
  every size although the tighten moved them (a 0.919 BTC long with 1.04 BTC
  resting needed +75). Without it every add on such a side was
  refused `notFullyStopped` at every price, so the host never reached its
  gap-stop branch. A side with no stop yet, a whole stop, or a stop of any
  other scope gets nothing, as the host places nothing there.
  NX's previews decide on that same function. Entries' own brackets, unread
  brackets, the `farthestBrackets` record, reservations, a one-way order's
  closing part (`options.candidate`) and the exact rounding are therefore read
  as the gate reads them, and whatever `autoStopOpening` returns the gate
  sends unchanged, in `cap` and in the ladder re-check's `refuse`
  (`enforcedRiskAutoStop.gateParity.test.ts`, whose oracle is a copy of NX's
  tighten plus a separate loss walk). Without an order, the maintainer's price
  still walks one whole stop and every entry at the price (`entryBracketsAt`).
  - **The search asks the gate only whether an order fits**
    (`decideWithBracketOnly`'s `verdictOnly`): an order too big is
    `exceedsMaxLoss` without solving the size the gate would cap it to, a
    bisection of walks run for every price and size tried. Only a cap or
    `exceedsMaxLoss` is cut short: any other refusal the venue's listed worlds
    may clear (`EXACT_OPENING_CLEARS`) still runs the exact walk, since it can
    turn into a cap, which the search reads as "too big", not as the refusal. The size search
    probes each size at its nearest tick alone, then searches the chosen size
    in full, galloping out from that tick (where a maximised size's stop sits);
    if that full search disagrees (a fit not monotonic in distance) every size
    is searched in full. An oversized order took ~80 ms before this, on every
    render of the order form's views, against ~4 ms on master and ~2.4 ms after
    it (SDK #4321 review).
  - **A refusal no size changes is returned as the gate's**
    (`{kind: 'refused', price, reason}`): an entry with no readable stop, a
    stop past the market, a side with no stop yet. The host sends with
    `price` attached and the gate refuses with its own message and actions
    ("…Cancel it."). Turning these into `unknown` showed "data not loaded"
    forever, and into `noFit` blamed the order's size. Only `cap` and
    `exceedsMaxLoss` at the deciding price are `noFit`, which is sized down;
    `overRisked` or no stop yet with no room for the trade alone is still
    `pastMaxLoss`. An order that only closes is `flat`: it needs no stop.
  - **A one-way flip always sends its close; only its opening part is
    sized.** The size search starts at the closing part (sizes up to it are
    `flat`, which must never count as "no fit"). Where no opening size fits,
    even with the trade past its max loss, the answer is `refused`
    (`exceedsMaxLoss`) at the nearest stop: the gate decides the whole order
    there in `cap` and sends the closing part (R3), saying why the rest did
    not go. Counting `flat` as a miss refused such flips whole, close
    included, with "even the smallest size".
  - **The liquidation clamp, with an order, assumes the add posts margin at
    the position's leverage**: today's distance to liquidation as a share of
    the average entry, kept from the new average entry, never farther from the
    market than today's (a resting add's stop rests before the add fills).
    Spreading today's loss to liquidation over the larger position, which
    assumed the add brings no margin, pulled an isolated trade's stop to near
    its entry and refused adds the venue takes.
  - `readEnforcedRiskBudget(..., autoStop)` reads `availableSize` from
    `autoStopOpening`, so a host offers the size auto stop loss sends.
- **`noFit` is the order's, `pastMaxLoss` the trade's (TEAL-608).** A failed
  search is `pastMaxLoss` when the side has no stop within its max loss even
  without `candidateLegs` (the position and its working entries alone), so no
  size can fit and `autoStopOpening` does not search one; `noFit` only when
  the trade alone fits and the order is too big. Both used to be `noFit`, so
  the host refused a trade already out of room as "the smallest size of this
  order". NX's `pastMaxLossAlone` (TEAL-600) asks the same question of the
  position with its entries and stops set aside.

**`oems-core` consumes this package, never the reverse.** `rounding.ts` started
in `oems-core`; moving the policy here would have closed a cycle
(`script-api-core` -> `oems-core` -> `script-api-core`), which turbo fails the
whole build over. The arithmetic therefore sits with the policy, and
`oems-core` imports it for the preview resolver.

## Which parts of the SDK run where — the venn diagram

There are **two different questions** and conflating them has already caused
one wrong assumption. Read both rows before concluding anything runs anywhere.

### Axis 1 — what a HOST implements (`CoreAdapter` / `AdapterContext`)

| Host   | Bindings                                                        | Reads | Writes                                   |
| ------ | --------------------------------------------------------------- | ----- | ---------------------------------------- |
| web    | `apps/web/src/components/customScripts/scriptAdapter.ts`        | yes   | yes                                      |
| cli    | `apps/cli/src/script-adapter.ts`                                | yes   | yes                                      |
| mobile | `src/mobile/scripts/runtime/mobileCoreAdapter.ts` (mobile repo) | yes   | opt-in only — `allowWrites`, default off |

Those files are `HostBindings`, not adapters. The BODY is
`src/adapter/createCoreAdapter.ts` and every host runs the same one.

**Mobile's refusal is about SANDBOXED USER CODE, not about mobile.** Mobile
already trades: its order form, quick-trade and position rows call the synced
`@web/order/*` primitives directly, with no `CoreAdapter` in the path. What was
refused is this SDK's write slice — the surface custom scripts, custom modules
and an OEMS caller reach — and `createMobileHostBindings` takes `allowWrites`
(default false) to serve it. Nothing sets that yet: the two production callers
are the script and module bridges, which keep their own two locks plus the
WebView stubs. The caller it exists for is a first-party OEMS executor, and
that one must gate per METHOD (`isOemsWriteMethod`) rather than on the boolean.

So the OEMS read slice evaluates on all three hosts, and the write slice can
now evaluate on all three.

The CLI adapter USED to be thinner than web's in a way that mattered — its
`toSafeCexPlaceOrder` was a spread and a cast, applying no rounding and no
minimum-size validation, where web routed every size- and price-bearing write
through the order policy. Same contract, different numbers.

That is fixed: there is one `createCoreAdapter` body and all three hosts run
it, so the CLI now rounds, validates venue minimums, honours the infinity-stop
carve-out and applies the reduce-only clamp. A CLI script that used to send an
unrounded size below the lot step is now refused locally instead of by the
venue.

### Deferred writes retain the original account owner

`HostBindings.getExchange` returns a stable object for one connection lifetime.
A replacement under the same account name is a new owner. `runScript` captures
all known account owners before its first await and checks the selected owner
before every write; a newly connected or replaced account requires a new run.
Capture tolerates a host that throws for an account with no live connection
(the web does): that account is unbound for the run, its own writes get the
host's refusal as on master, and writes to other accounts are unaffected.
`closePosition` captures its exchange at entry and checks it between legs.
Replacement stops the remaining legs instead of transferring old positions to
the replacement exchange. A host may refuse that next leg itself (the web throws
on a retired binding); otherwise `ScriptOwnerChangedError` carries the accepted
`partialOrderIds`. `runtime/ownerFence.test.ts` pins switches during account
lookup, transpilation, script bodies and hedge closes.

The fence is pre-send only. After a write is sent, the adapter never calls
`getExchange` (or any host read that may assert a binding is current): the
web's throws once retired. It returns the venue's outcome (ids, venue error, or
`ScriptBatchOrderError`) and reports it to `onWrite`, so the CLI audit row, fill
lineage and web receipts survive; a host decides itself whether a retired owner
may publish it. The run then fails with
`ownerChangedDuringRun` (distinct from the pre-send "start a new operation").
A pre-send refusal after a write in the same run was dispatched becomes that
error too, naming the refused method, because rerunning would resend the kept
write; a host's own refusal keeps its message. The run-level check runs
before printing or returning; the CLI repeats that check after awaiting the run
and before capture-writeback.

### Web amend ownership is a host binding

`HostBindings.submitOrderAmend` is optional because optimistic aliases, wake and
engine replacement belong to the browser host. The common body still resolves
the order and applies amend rounding/minimums before calling it. Web always
supplies the binding; it is shared by scripts and Agent execution and refuses
stale or unsafe amends after id resolution. Hosts without browser lifetime
state retain the existing direct SDK send. The binding is a send boundary,
not another CoreAdapter implementation or a second sizing policy.

### `amendEntryStop` is an amend of the stop's own row (TEAL-541)

A stop attached to a resting entry is a separate order row (Bybit's
`<entry>__stop_loss`), recognised by `order/attachedLegs.ts`, whose rule the web
host's `enforcedRiskAttachedLegs.ts` repeats. `amendEntryStop` finds that row and
runs the same body as `updateOrder`, so `submitOrderAmend` and the host's
enforced-risk checks judge it like any amend. It adds no send path. An entry
with no attached stop is refused: adding one is a different write. The body
writes directly rather than calling `updateOrder` on the returned adapter, so a
host wrapping adapter methods by name (web's `countOrderWrites`) must list it.

### An order id a caller kept still finds its order (TEAL-1540)

Bitget lists a stop that shares one order with a take profit as `<order>__stop_loss`, and as `<order>` once
that take profit is cancelled. `updateOrder`, `cancelOrder` and `cancelOrders({ ids })` match with `namesOrder`
(`order/attachedLegs.ts`), never by comparing ids. The engine does the same for its own commands (`row_now`).

### A cancel by side leaves a waiting entry's stop and take profit (TEAL-1576)

A waiting short's attached stop is a buy row of its own, so a cancel by side or by reduce-only would take it and leave
the short. `ordersCancelledBySide` (`order/attachedLegs.ts`) decides which orders go, for the adapter, the web buttons, the
phone and the CLI: pass ONE account's whole list and narrow it with `among`, or the entry cannot be found. Such rows are
`kept` unless their entry goes in the same call. Ids, a whole symbol and a whole account are not filtered. A button shows
`cancelled.length`; `keptAttached` says how many stayed, so a caller that cancelled nothing can say why.

`takeAttached` is for a list or command of stops alone, where the attached ones are what was asked for. Never the default.
A Bitget row of a waiting entry stays even then: cancelling it cancels the entry (`cancel_calls` sends the entry's id).

### The policy is `order/prepareOrder.ts`, NOT the adapter closure

`toSafeCexPlaceOrder` and `clampReduceOnly` used to live inside
`createCoreAdapter`, which meant reaching them required holding an adapter —
and therefore `HostBindings`, an account name, and an account-to-exchange
resolver.

**The CLI's own trading commands have none of those.** `packages/cli-core`'s
`buy`/`sell`/`close`/`stop`/`scale`/`swarm`/`bump`/`move` run from THREE hosts
— the REPL, `apps/cli/src/script-adapter.ts`, and
`packages/cli-core/src/worker-host/router.ts`, which is the web app's
in-browser CLI worker — and two of those build a `CommandContext` carrying a
bare exchange handle with `accountName: undefined`. So the commands could not
take an adapter, and wrote to the venue raw: no tick rounding on a limit
price, no lot rounding, no minimum-size refusal, an `amount: 0` infinity stop
sent to the twelve venues that do not read one, and no reduce-only clamp
anywhere. That is a much larger surface than the `script:` path this package
had already unified, and it is the one people actually trade through.

Lifting the policy out swaps an ACCOUNT-shaped dependency for a MARKET-shaped
one, which every caller already has. `createCoreAdapter` keeps two thin
wrappers that supply the host-shaped inputs; `packages/cli-core/src/order/prepareCliOrder.ts`
supplies them from an exchange handle. `cliOrdersGoThroughPolicy.test.ts` fails
the build on a CLI placement that opens with anything else.

**`venueAutoDownsizesReduceOrders` does not throw on an unknown venue and
`venueSupportsInfinityStops` does** — deliberately opposite defaults, because
failing closed points opposite ways for the two questions. Do not "make them
consistent"; the comment on both explains which way each has to fail. The
non-throwing one runs on every reduce-only write, so a venue missing from the
metadata map used to fail the write rather than skip an optimisation.

**A size that rounds to 0 is never sent (TEAL-1165).** Venues read 0 on a stop or take
profit as the whole position, so `assertSendableOrderSize` judges the size as asked beside the
rounded one: only an explicit 0 on a stop-like order passes. Negative and non-finite sizes get their own
text ("is not a valid size"). `prepareOrder`, the adapter's amend
and the MCP server's `amend_order` all call it; do not add another copy. It cannot see a 0 the
caller already rounded, so a caller must pass the raw size.

### Axis 2 — what a PUBLISHED script may call (`RUNTIME_SURFACES`)

This is a **policy** set, not a capability set, and it is the one that surprises
people: **no runtime surface carries any `api.exchange.*` write path.**
`getApiPathAvailability('api.exchange.placeOrder', ['web','mobile','cli'])`
returns `allowed: false, excludedBy: ['web','mobile','cli']`, and
`getAllowedApiPathsForTargets(['web','mobile','cli'])` resolves to reads and
utilities only. That is deliberate — see the test literally named _"rejects
writes for cross-target marketplace scripts"_ in
`packages/script-authoring/src/validate/checkTargetSurface.test.ts`. A script
published to the marketplace runs on someone else's account, so
`checkTargetSurface` refuses a write regardless of target.

`CORE_WRITE_API_PATHS` exists and is real — the adapters implement it — but it
is only reachable through `CORE_SHARED_API_PATHS`, which no runtime surface
references. Do not "fix" that by adding writes to a surface; you would be
turning off the marketplace write refusal.

**Consequence for `OEMS_*_API_PATHS`:** they slice `CORE_*_API_PATHS`, so they
describe what the adapters SERVE (axis 1), not what a published script may call
(axis 2). The AI order path is a first-party caller with a human confirm step,
which is why it may use the write half at all.

### Two path sets, one set of rules

`RUNTIME_SURFACES` here and `MODULE_RUNTIME_SURFACES` in
`@tealstreet/module-api-runtime` are **separate path sets, on purpose**. This
one describes the SCRIPT api (`api.exchange.placeOrder`, `api.getPositions`);
that one describes the MODULE api (`api.orders.placeMarketOrder`,
`api.hooks.usePositions`, `api.antd`). Both are `api.${string}`, so merging
them would let a module path satisfy a script target check and the other way
round. Do not "unify the surfaces".

Everything AROUND the path set IS shared, because none of it is
module-specific: the target union, the runnable subset, the descriptor and
availability shapes, and `narrowToRunnableTargets`. Those were duplicated
byte-for-byte in both files — including the "an empty target list means all of
them" fallback, which is exactly the kind of rule that ends up silently
different in one copy. `moduleTargetSurface.ts` now imports them and keeps the
`Module*` names as aliases.

A third copy of the runnable list lived in
`apps/web/src/app/api/modules/marketplace/marketplaceTargets.ts` and is now the
same aliased constant. Its local membership SET stays local: it answers "is
this target runnable", where `narrowToRunnableTargets` answers "which targets
does this list mean". Swapping one for the other would turn a publish with no
runnable target from a refusal into a publish to every runtime.

### Axis 3 — where an order can ORIGINATE, and what enforces it

Axes 1 and 2 are about the SDK. This one is about the product, and it is the
one that was actually wrong: six separate places sent a price or a size that
was not what the user meant.

The set of files in the **v3 stack** that may call `exchange.placeOrder` is
closed and enumerated in `src/adapter/orderEntryPoints.test.ts`. A new one
fails the build.

`v2/` is excluded, explicitly and with the reason written in that file: it is
the vendored legacy frontend with its own chaser and TWAP instances placing
their own orders, and it consumes none of this SDK. Folding it in would mean
porting v2 onto the v3 order path — a product decision, not a guard. The claim
is about v3, and saying which is the point. Within that set, three narrower rules are enforced next to the code they
govern, because a guard in this repo cannot see the mobile repo and a guard in
one package should not reach into another:

| Rule                                                | Enforced by                                                       |
| --------------------------------------------------- | ----------------------------------------------------------------- |
| one `CoreAdapter` body, hosts supply bindings       | `src/adapter/noHandRolledAdapters.test.ts`                        |
| a chaser starts once, on web                        | `apps/web/src/order/chaseOrder.guard.test.ts`                     |
| every CLI placement goes through the shared policy  | `packages/cli-core/src/order/cliOrdersGoThroughPolicy.test.ts`    |
| the same two rules for mobile's hand-rolled screens | `src/mobile/components/orderPathGuards.test.ts` (**mobile repo**) |

**The web UI path and the headless path are two entry points on purpose, and
that is not the duplication to remove.** `apps/web/src/order/*` adds toasts,
`playOrderBeep`, optimistic order ids and the fat-finger modal; fat-finger
blocking a keystroke is right for a human at a button and wrong for a pipeline
with nobody to dismiss it. What must not be two is the NUMBER, and that is
enforced by both paths calling `order/prepareOrder.ts` —
`createStopLossOrder.test.ts` asserts its payload against `prepareOrder`'s own
output rather than a literal, so a change to the shared rule that one path does
not follow fails the build.

### The mobile sync

`tealstreet-mobile` copies `apps/web/src` into `src/web/`, copies every
`packages/*` directory except `tealchart`/`tealscript` into `src/packages/`,
and REWRITES `@tealstreet/x` specifiers — a bare barrel becomes
`@packages/x/src`, a subpath becomes `@packages/x/...`
(`tools/sync/src/transform.rs`). Both forms resolve, so a new package reaches
mobile automatically and neither import style is a hazard.

Two things that ARE worth knowing: mobile's `tsconfig.json` excludes
`src/web/order/**` and `tsconfig.mobile.json` excludes `src/web/**`, so synced
web files are not all in mobile's typecheck root set — a break there will not
surface as a mobile typecheck failure. And `src/package.json` is generated from
`apps/web/package.json`, so a dependency added there arrives on the next sync
without anyone editing the mobile manifest.

## The read surface is machine-describable — `readBindings.ts`

`CoreAdapter` says what a read IS. `src/runtime/readBindings.ts` says what a
read LOOKS LIKE to a caller that has to name it in JSON: a summary, an OpenAI
strict-mode JSON Schema for its arguments, a cost class, a **result shape**,
and an `invoke` that flattens that argument object onto the adapter's
positional signature.

`scripts/generate-manifest.ts` strips `invoke` and emits
`src/runtime/read-manifest.ts` via `yarn generate:types`, drift-tested by
`read-manifest.test.ts`. **The manifest deliberately cannot call anything** — a
shell that only DESCRIBES the surface consumes it; a shell that EXECUTES
imports the binding.

**`resultShape` is here because the alternative was measured.**
`oems-core`'s `boundReadResult` used to pick its cap by string-matching
`'getOrderbook'` and `'getCandles'` against a parameter typed `string` — the
last hand-written copy of this vocabulary, living inside the package that owns
the bounding. Renaming a read updated the manifest, the agent tool list, the
prompt block, the CLI registry and every drift test, and silently dropped the
20-level book cap: a book fell to the array branch (it is an object, so that is
false), skipped the halving loop, and rode into a prompt under the character
backstop alone. A cap that differs per read is a property OF the read, so it
belongs beside `costClass` rather than in whichever consumer needed it first.

**Why this exists at all:** `docs/custom-scripts/SPEC.md` §10 specified this
generator in Phase 6 and it shipped as a `throw`. The result was not that
nothing consumed a manifest — four surfaces hand-wrote one each and drifted.
See [`docs/plans/SDK_SURFACE_VISION_v1.md`](../../docs/plans/SDK_SURFACE_VISION_v1.md).

Three rules that are load-bearing:

- **Bindings target `CoreAdapter`, not `CoreApi`.** The caller is a host (the
  browser's agent executor) that already holds one.
  `CoreApi`'s optional-account sugar exists so a user's script can mean "the
  active account"; a _tool argument_ that silently means that is a footgun in
  an agent transcript, so `account` is required wherever it applies.
- **`objectSchema` puts every key in `required` and sets
  `additionalProperties: false`.** OpenAI strict mode has no optional property
  — an optional field is a required one whose type includes `"null"`. Building
  it into the helper means a binding cannot express a schema the provider
  rejects at request time. Same rule `packages/oems-core/src/planSchema.ts`
  documents at length.
- **No zod.** This package's dependencies are `@tealstreet/math`,
  `@tealstreet/safe-cex`, `@tealstreet/utils` and nothing else, and it is
  consumed as SOURCE by V2 and V3 under the tealchart/tealscript carveout.
  JSON Schema is what every consumer wants anyway.

## `readPath` / `writePath` are generic, and that is the point

They used to be annotated `(method: ReadMethodName): ApiPath`, which widened
every slice to `api.${string}` — so nothing downstream could check slice
membership at compile time, which is the one property the slice mechanism
exists to provide. They are now generic and the slices carry literal types:

```ts
const readPath = <M extends ReadMethodName>(method: M): `api.${M}` => `api.${method}`;
```

`RUNTIME_SURFACES` is explicitly annotated `Readonly<Record<TargetName,
RuntimeSurfaceDescriptor>>` so `apiPaths` widens back to `ApiPath[]` at that
boundary. Don't remove the annotation to "let it infer" — `.includes(path)`
against a literal-typed array stops accepting an `ApiPath`.

## `api.exchange.*` is a KNOWN path that NO target allows

Verified 2026-09-01: `isKnownApiPath('api.exchange')` is `true`, and
`getApiPathAvailability('api.exchange', t)` returns `allowed: false` for every
`t` — `['cli']`, `['web']`, `['core','cli']`, all of them. Because
`checkTargetSurface` resolves a call to its nearest KNOWN path, a script
calling `api.exchange.placeOrder` is flagged, and `validate()` composes that
check — so `validate_script`, editor diagnostics and the AI repair loop all
reject it.

`CORE_SHARED_API_PATHS` is the constant that carries `CORE_WRITE_API_PATHS`,
and **nothing in `RUNTIME_SURFACES` uses it**. Whether that is the intended
state (the write impls are marked "Phase 2" in `CoreApi.types.ts`) or an
oversight has NOT been established — do not "fix" it by adding
`CORE_SHARED_API_PATHS` to a runtime surface without deciding that
deliberately, and do not document the script write surface as usable until it
is. Order automation in the browser goes through the MODULE api, which is a
separate path set with its own surface table in
`packages/module-api-runtime/src/moduleTargetSurface.ts`.

## `RUNTIME_SURFACES` contains NO write paths

Every entry is reads plus portable utilities, plus the web extension paths for
`web`. Writes are governed by declared **capabilities**, not by runtime
narrowing — a runtime slice says "this method does not exist here", a
capability says "this script may not do that". Both apply, and they are
answered in different places. Do not "fix" a runtime surface by adding
`api.exchange.*` to it.

## `closePosition`'s fallback size is NATIVE

`opts.amount` is native by contract, and so is what `placeOrder` takes — but
the `?? position.contracts` fallback was BASE, carried over verbatim from the
old web adapter. They differ by `market.contractSize`, so a bare
`api.orders.closePosition(position)` asked for a thousandfold on OKX's
`DOGE-USDT-SWAP` and a fraction of the position on a Bybit inverse market. It
goes through `nativePositionSize` now (the SDK utility re-exported from
`src/order/positionSizing.ts`), and `createCoreAdapter.test.ts` pins
both halves — the fallback converts, an explicit `amount` does not. The shared
helper returns null for conflicting or unavailable size evidence; a default
close refuses it before rounding or submission. Never replace unknown with zero
or a maximum of native and derived quantities.

`resolveOemsPlan` routes every `close_positions` command through this verb with
its resolved native amount and optional id, including inverse and contract-sized
markets and user overrides.

## Percentage closes

`ClosePositionOpts.percent` is mutually exclusive with explicit native `amount`.
This additive contract starts at Core API 1.4.0; newly stamped scripts require
that version, so the load gate refuses them on a 1.3.3 runtime before dispatch.
`roundPercentageCloseSize` floors a known native quantity below 100%, refusing
zero with a visible size/step error; 100% keeps the full native size. CoreAdapter
and CLI share the rule, and MCP delegates its close tool to CoreAdapter. Explicit
amounts and amendments keep preserve-or-refuse; unknown native sizes refuse.

**A reduce-only market size under one lot goes out raw only when it is the whole position (TEAL-1044).**
`assertWholeSubLotClose` refuses any other as too small. On a store marked `positionsStale` nothing proves
the whole position, so it is refused as out of date until the list is current: read first, or say it was not
sent. Pass a store's `positions` and `loaded` together. The Rust `prepare_order_and_cut`
(`sdk-rs/algos/exec/src/placement.rs`, hosted and web terminal closes) has the same rule and words.

## Combined exposure requires complete valuation

`getCombinedBalance` refuses when any included position has null or nonfinite
notional, or exposure overflows. Its numeric summary never substitutes zero
or publishes a partial sum. Position reads preserve unknown valuation; native
close sizing continues through the SDK sizing helper.

Demo money never adds to real money: the sum leaves out `demoNamesOutsideTotal`
(`safe-cex/src/accounts/demoTotals.ts`), judged on the accounts named, or on the saved
active ones when none are. A demo account alone, or named alone, still sums to itself.

## Caller action identity

A close captures the optional host placement identity before its first await and
restores stable symbol/side/id child UUIDs for each actual placement. Venue client
IDs, host ownership checks, rounding and partial-result handling are unchanged.

## Host position-close policy

`HostBindings.runPositionCloses` receives one candidate batch and the common
native-sizing/send callback. Candidates match optional id AND symbol/side; a
missing id never falls back to another position. Hosts execute supplied candidates
sequentially at most once, return lock skips, and propagate failures without retry.
The callback retains the original exchange owner, checks it after a hook wait,
and audits actual order IDs even if a later leg fails. Returned IDs come from
executed placements. Custom hotkey scripts omit the hook.

Id selection does not add venue-side targeting: the send remains a reduce-only
market order with symbol, side and native amount. Hosts must skip a group with
a locked sibling when this callback cannot target a venue position by id.

## Enforced-risk message metadata

`enforcedRiskMessages.ts` defines the additive `messageInfo` contract alongside
opening refusals, stop-edit refusals and close-by-stop warnings. Hosts translate
its stable `kind` and `params`, falling back to the complete existing `message`
when metadata is absent or a kind is unknown. Nested reasons/advice retain their
own kinds; entry lists retain raw sides, sizes, prices and fill status. Optional
market-alternative sizes are the existing precision-normalized display strings.
Never select a translation by parsing English or by the broad decision reason
alone: `stopNotFound`, for example, describes several distinct stop-limit messages.
`EnforcedRiskBook.autoStopLoss` (TEAL-615) says auto stop loss manages the side the book is read for: the
same decisions, worded so no message asks the trader for a stop and no advice carries `addStopAt`. Hosts set
it per side, never on a side excluded from auto stop loss. Those messages carry `autoStop: true` in their
params, which a translating host must read before picking its text. Any new text that asks for a stop needs an
auto variant; `enforcedRisk.autoStopWording.test.ts` fails on one that asks. The parity oracle reruns every case
drawn with the flag without it (`parity/autoStopInvariance.ts`) and fails if more than the wording differs.
`autoStopUnavailableMessageInfo` provides the same contract for known venue
availability reasons; custom support records retain their existing English.
An `openingRefused` with `closing: 'none'` and an `overRisked` reason ends with
"Reducing or closing the position still works." when the order's side holds a
position (TEAL-629); a side whose risk is all resting entries has nothing to
reduce. Its metadata has no field for the sentence, so a translating host adds
it under the same two conditions.

Flat-book unread-entry blockers use `openingUnreadBlockers`, separate from verified
`riskReason` cancellation advice. A repair-only stop offer uses `openingEntryStopRepair`;
unknown nested kinds fall back to the complete English message, never an inferred cancel.
The public opening boundary chooses this flat-book advice before the general checked-advice
fallback. Both probe through the decision-only bracket path, keeping the requested gate mode
for flat-book cancellation checks without recursively building more advice. General checked
cancellation advice uses the same fill-preserving projection, including when every blocker
has a readable bracket; cancelling a remainder cannot erase its possible fill. A flat-book
cancellation the message verifies also names its entries in `unknownBracketEntries`. Where the
flat-book advice verifies none, master's checked advice offers any cancellation that admits the
whole order, and its wait advice for an in-flight market send or heard fill still applies. On a flat
side a `beyondLastStop` decision names unfilled entries only when its message offers that cancel;
heard-fill wait metadata stays. The walk's own flat metadata is rechecked on exactly the named
orders (every layer of each), all of them cancellable now.
