# CLI Core Package

Shared utilities for the Tealstreet CLI and web terminal.

## Branding (`src/brand.ts`)

Runtime text that names the product — REPL `help`, `accounts` guidance, the
docs URL — reads `getCliBrand()`. The standalone CLI sets it at startup from
its build-time brand; the web CLI keeps the Tealstreet default. Never put a
product name or a `tealstreet.io` URL in a printed string directly; a
whitelabel binary greps its help for the source brand. The routing flags are
accepted as both `--proxy`/`--tunnel`/`--ws-route` and `--tealstreet-*` on
every brand; `brand.flags` only decides which spelling help shows.

## Account commands

- `accounts add` and `accounts import` must build/validate new accounts through
  `@tealstreet/safe-cex/src/accounts/buildExchangeAccountConfig` before
  persisting. Manual add supports `--proxy` (alias `--tealstreet-proxy`) / `--proxy-region` so
  standalone CLI can express the same saved account routing shape as the web
  "Use Tealstreet IPs" checkbox. Do not add CLI-local exchange credential
  schemas; derive required fields from safe-cex.

## Strategy commands

- **Swarm** (`src/commands/trading/SwarmCommand.ts`) — fires N
  concurrent market orders summing to a target size. `irregular`
  randomises slice weights in [0.5x..1.5x of mean] then renormalises
  so the sum still lands on the requested total. Uses
  `Promise.allSettled` so a single bad slice doesn't tank the rest.
  If any slice rounds to zero at the market's amount precision, the
  command errors before placing — better than firing N-k orders
  silently.
- **TWAP chase** (`src/commands/trading/TwapCommand.ts` →
  `handleChaseBuySell`) — `twap chase` parses
  `timeout <pct%> <market|next>` and `fail <market|next>`, strips
  them from argv, delegates the rest to `handleBuySell`, then patches the resulting
  `taskAction.params` with the chase policy. The runtime enforcement
  lives in `safe-cex/src/webworker/twap/TwapInstance.ts` →
  `scheduleSliceTimeout`: at `timeoutPct%` of the slice interval the
  chaser is settled by state — active gets `timeoutAction`,
  stopped-with-remaining gets `failAction`, stopped-and-filled is a
  no-op. `terminate()` cancels pending slice timers.

- **TWAP slices below the venue minimum** — `TwapCommand.handleBuySell` refuses the plan
  before it starts (TEAL-121). The CLI runs the TypeScript `TwapInstance`, which has no
  start gate and no five-refusal pause, so this is its only guard. The limits (amount step,
  minimum amount, minimum order value at the last price) come from the engine's
  `sliceMinimum`, never from raw `market.limits`, whose unit differs per venue (its
  `contracts` flag says when amounts are contracts, which `contractSize` alone does not); the sentence
  is safe-cex's shared `twapSliceMinimumError`.
- **Options** — `scale`, `swarm`, `chase` and `twap` refuse an option market
  (`src/order/optionMarket.ts`: `market.option` or `info.instrumentKind`
  CALL/PUT, never symbol text) with the same words as the Rust algos'
  `option_refusal` (TEAL-426). The standalone CLI still runs the TS chaser and
  TWAP, so this is its only guard; hosted and LOCAL also refuse in Rust.

## Preprocess pipeline (`src/preprocess/`)

Native exchanges expose an optional `syncAccountState()` read seam. Connected
commands call it before selecting orders/positions or sizing. Account-dependent
preprocess constants, loops and conditions synchronize before reading the store;
conditions repeat that read per check. This is a local native-state snapshot,
not network refresh. Session management and ticker-only predicates stay usable
without a private snapshot. Read failures follow the normal visible command
error path rather than placing against a stale mirror.

Every command string runs through `preprocessCommand` before dispatch:

1. **`expandRepeats`** — `repeat N (...)` blocks expand recursively
   into `N` `;`-separated copies. Caps: 1000 iterations, 8 levels of
   nesting.
2. **`splitChain`** — splits at top-level `;` and `&`, paren- and
   quote-aware so `repeat 5 (a; b)` and `alias x "buy 1; sell 1"`
   stay together.
3. **`tryExpandLoop`** (per-sub-segment, after alias expansion) —
   `loop <variant>: <body>` fans out into one step per matching
   position. Variants: `longs`, `shorts`, `openpos`/`open`,
   `allpos`/`all`. Symbols are appended to the body (`<body> <SYM>`)
   so the trailing-instrument convention picks them up. Aliasable.
   See `src/preprocess/loop.ts`.
   3.5 **`tryExpandIfElse`** (per-sub-segment, before loop expansion) —
   `if (<cond>) (<then>) [else (<else>)]` evaluates the condition
   once against current store state and recursively preprocesses
   the chosen branch's body. Outer chain modifiers (`retry`,
   `errorMode`) propagate to inner steps that didn't set their own.
   Condition vocab shared with `WaitCommand` via
   `src/preprocess/conditions.ts` (`parseCondition`). Throws on
   malformed if-forms; bare `if` with no parens after passes
   through as a literal command.
4. **Per-segment chain modifiers** — `set ec` (no value), `set ro`,
   `set po`, plus `unset ro` / `unset po` are detected and treated
   as chain-level flags for subsequent steps; the marker steps
   themselves aren't emitted. `set ec` makes subsequent steps'
   errors print as warnings (`errorMode: 'continue'`). `set ro` /
   `set po` inject the `reduce` / `po` keywords into subsequent
   order-placing commands via `applyChainOrderModifiers` (idempotent;
   only fires on heads in `RO_INJECT_HEADS` / `PO_INJECT_HEADS`).
   `retry N <body>` peels the prefix and attaches `retry: N` to the
   resulting step (cap N=10; out-of-range falls through to a normal
   step). `@<name> = <body>` (capture syntax) peels the prefix and
   attaches `captureTo: <name>` to every step the body produces;
   the runner awaits captured steps and writes
   `result.data.orderIds.join(',')` into the named user var via
   `setVar`. Detected BEFORE the legacy `@cmd` parallel-prefix
   strip so the capture's `@<name>` isn't lost. A bare `end`
   segment (matched AFTER alias expansion, so `alias bail end`
   works) flips a chain-level `endEarly` flag and stops emitting;
   the flag also propagates upward through the `if`-recursion so
   `if (cond) (end)` cuts the outer chain, not just the branch
   body. `PreprocessResult.endEarly` surfaces the bit for tests /
   introspection. All chain modifiers happen in `preprocess.ts`
   before alias / loop / substitution so they compose naturally
   with `repeat 5 (retry 2 buy 1$)` etc.

   **Forward-reference captures (single-chain).** preprocessCommand
   walks segments in order with a `pendingCaptures: Set<string>`.
   When a later segment's substitute layer sees `@<name>` whose
   `<name>` matches an earlier captureTo target, the token is left
   LITERAL in the emitted step and recorded in
   `step.deferredSubstitution` (sorted string[]). The runner reads
   each name from the store and string-replaces every `@<name>` in
   the command before dispatching — by then the prior capture's
   writeback has fired. This is what makes `@o1 = buy …; cancel @o1`
   work in one chain. Math operands referencing pending captures
   throw at preprocess with a clear "capture vars hold a comma-list,
   not a number" message (capture targets aren't numeric).

5. **`preprocessSegment`** → **`tryEvalMathToken`** (per token) —
   within-token arithmetic on numeric operands (literals,
   `$constants`, `@vars`). Operators `+ - * /` with standard
   precedence, left-to-right within a level. Token must have at
   least one operator between two operand-shaped chunks; tokens like
   `$entry`, `100$`, `5%`, `BTCUSDT/USDT` fall through unchanged.
   See `src/preprocess/math.ts`. The two-token `$entry +N%` shape
   still handled by the dedicated branch in `substituteTokens`
   above the math fallback.
6. **`preprocessSegment`** (per-segment) — expands a leading alias
   (recursive, capped at 8 levels), substitutes `$constants`
   (`$size`/`$lsize`/`$ssize` / `$entry`/`$lentry`/`$sentry` /
   `$bid`/`$ask`/`$last`/`$mark`/`$index` — all eight price anchors
   share the same inline `+N`/`-N`/`+N%`/`-N%` offset combining
   path) and `@vars` against the supplied
   `PreprocessStore`. UI-only constants (`$click`, `$ordersize`,
   `$quick<1-7>`) resolve through `PreprocessContext.uiResolvers`
   when present (the web CLI provides them via
   `apps/web/src/components/cli/uiTokenResolvers.ts`); when absent
   (standalone CLI), the substitute layer throws "only available in
   the web terminal".
   `@<name>` resolution checks **tracker → live → static**. Trackers
   (`track max/min @x SOURCE`) re-evaluate the source via
   `resolveTrackedVar` (in `trackedVars.ts`) AND update the stored
   extreme as a side-effect — `echo @hi` ratchets, `print @hi`
   doesn't (PrintCommand uses the read-only path). Live vars
   (`sets @x SOURCE`) re-evaluate their source via
   `evaluateLiveVarSource` (in `reactiveVars.ts`) on every
   substitute call. Cycles in the source graph
   (`sets @a @b; sets @b @a`, or trackers referencing themselves
   transitively) are caught via the `seen: Set<string>` threaded
   through `substituteTokens`, `buildSubstituteOperandResolver`,
   AND `resolveTrackedVar`. **Three-way storage mutex** (setVar /
   setLiveVar / setTrackedVar each clear the other two) guarantees
   at most one binding per name. **Inside `wait` segments**,
   `substituteTokens` is called with `keepLiveVarsLiteral: true`,
   which defers **both** live AND tracker tokens — the wait poller
   calls `parseCondition` which handles `@<name>` as a numeric LHS,
   resolves through the same precedence per tick, and the tracker
   ratchets per poll. Static @-vars STILL substitute inside wait
   args (they're frozen by design, so there's no value in
   deferring).
7. **Step classification** — `sleep ...` segments come back with
   `block: true`. **Chain separators now carry semantics:** a step
   preceded by `;` gets `awaitPrior: true` (set on the first step a
   `;`-segment emits; alias multi-statement bodies honor their own
   internal `;`/`&`; loop/if fan-outs stay parallel among themselves).
   The runner tracks in-flight fire-and-forget steps and **drains them
   before any `awaitPrior` step** (a barrier) — that's what makes
   `close all; buy $1000` wait for the close. `&` steps don't drain.
   `block` steps (`sleep`/`wait`), `retry`, and `captureTo` steps are
   awaited inline regardless. `expandRepeats` joins iterations with
   `;`, so `repeat 5 (buy 1; sleep 1m)` paces sequentially. (This
   replaced the original Phase-0 "both `;`/`&` fire-and-forget" rule —
   TSBUG-106.)

### Runner failure contract

`executeCommand` preserves `CommandResult.success` / `error` on its
`ExecuteResult`. Runners must treat `handled && success === false` as
a failed step even though no exception was thrown. This is load-bearing
for `retry`, `set ec`, `wait` timeouts, and capture writeback: command
implementations usually return `this.error(...)` instead of throwing,
so dropping this bit makes failed commands look successful.

### Special-cased commands

- `set @<name> VALUE` — preserves `@<name>` literally, substitutes
  VALUE. So `set @x $entry` snapshots the current entry price.
- `unset` / `print` / `alias` / `unalias` — full passthrough, no
  substitution. The `alias` body intentionally stays dynamic so
  `alias x "buy at $entry"` re-resolves `$entry` on every use.

### `PreprocessStore` implementations

- **`MemoryPreprocessStore`** (in this package) — used by tests and
  by the web CLI.
- **`FilePreprocessStore`** (`apps/cli/src/preprocess-store.ts`) —
  persists to `~/.tealstreet/vars.json` + `aliases.json`.

If you add a new substitution token or a new special-cased command,
add tests in `src/preprocess/*.test.ts` and update the user-facing
reference at `apps/documentation/cli/reference/commands.md` in the same commit.

## Test conventions

- **Per-command unit tests** live next to each command (e.g.
  `BuyCommand.test.ts`, `StopCommand.test.ts`,
  `ScaleCommand.test.ts`) with one mock exchange + one mock adapter
  helper per file. The mock pattern is consistent: `placeOrder` /
  `placeOrders` / `cancelOrders` are vitest spies, `markets` and
  `tickers` carry their `*BySymbol` indices so the chaser/twap
  paths don't trip on undefined hashmaps.
- **Cross-feature integration tests** live in
  `src/preprocess/preprocessIntegration.test.ts` — these exercise
  `preprocessCommand` end-to-end against the full layered pipeline
  (`repeat × aliases × vars × $constants × sleep × UI resolvers`).
- **`QUIRK:` describe blocks** mark tests that lock in _intentional_
  limitations of the current architecture, not bugs. They live in a
  dedicated `describe('QUIRK: …')` group. Each test name is prefixed
  `QUIRK:`, with a comment explaining the workaround for users and
  the unbreak-me recipe for code. **Don't delete a QUIRK test
  silently** — if you intend to flip the behavior, update the test
  to assert the new shape and update `apps/documentation/cli/` in the same commit
  so user-facing docs match.

  Current locked-in quirks: none. The two long-standing quirks
  (`$entry +1%` not combining, multi-statement alias bodies not
  re-splitting) were both flipped on 2026-05-10. The corresponding
  integration tests now lock in the _new_ shape — see the
  "$entry inline percent offset" and "multi-statement alias
  bodies splice back into the chain" describe blocks in
  `preprocessIntegration.test.ts`.

## Every order goes through `src/order/prepareCliOrder.ts`

Placement and amend calls in `src/commands/trading/` used to hand
`exchange.placeOrder` whatever the command had computed. So `buy ... at` never
rounded its price to the tick, `stop` sent an unrounded trigger AND an
`amount: 0` infinity stop to the twelve venues that do not read one, `close`
sent a raw `Math.abs(position.contracts)`, and nothing anywhere applied the
reduce-only clamp. Web, mobile and custom scripts had all of it, through
`createCoreAdapter`.

`prepareCliOrder` calls the SAME body that adapter calls —
`@tealstreet/script-api-core`'s `prepareOrder`. It could not simply take a
`CoreAdapter`, because an adapter resolves everything through an account name
and these commands run from three hosts, two of which build a `CommandContext`
with a bare exchange handle and `accountName: undefined`. The policy was
lifted out of that closure instead; see `packages/script-api-core/CLAUDE.md`.

`cliOrdersGoThroughPolicy.test.ts` enforces it **per call, not per file** — a
per-file version passed while `CloseCommand` had one wrapped write and one raw
one, which is exactly how a file with two writes loses one of them.
`NukeCommand`, `TwapCommand` and `ChaseCommand` are allowlisted because they
hand the whole operation to a lower-level manager; their entry sizes still come
from `TradingBaseCommand`.

Three consequences worth knowing before debugging one:

- **A command now refuses rather than sending an unrounded number.** "Market
  not loaded" is precisely the state that used to produce bad numbers, so it is
  the state that has to fail, already at USD sizing (`requireCliMarket`): `chase` has
  no `prepareCliOrder`, and once started ungated and sized as if a contract were a
  coin (TEAL-1250). The enforced-risk gate also refuses an opening with no market. On a global `close` the refusal is caught per
  position — one symbol that is not ready must not abort the sweep.
- **Test fixtures need a REAL venue id.** `name: 'test'` answers "unknown
  venue" to every metadata question, so round-down, infinity stops and the
  clamp all go untested. The trading fixtures use `binance`.
- **The trader's own limits are functions, not command methods** (`openingGuards.ts`: health, fatfinger, budget), and
  so is starting a chase (`startCliChase.ts`), because the CLI's spike rules (TEAL-1316) send without a command. With
  Auto SL on, an opening is sized and stopped only as it is sent: `cliOrderAsSent(prepared)` is what went out,
  and `checkCliOrderAtSend(prepared, check)` asks a last check of it after that wait; a throw sends nothing.
- **`swarm` maps with an `async` callback on purpose.** `prepareCliOrder`
  throws synchronously, and a synchronous throw inside `.map` would reject the
  whole batch — the opposite of the "a single bad slice doesn't stop the rest"
  behaviour the comment above it promises.

Rust Bybit discovery carries typed instrument labels through flush frames into
the same `Market.info` fields read by `prepareCliOrder`. The native product
semantics integration gate exercises that real preflight after buffer transfer:
equity, ETF, commodity and FX refuse; empty/innovation crypto pass; absent and
new venue labels retain their unknown classification. No additional venue read
or agreement signing occurs during preflight.

## Enforced risk mode gates openings in `prepareCliOrder` (TEAL-471, TEAL-751)

`src/order/enforcedRisk/` is the CLI HOST of the enforced-risk crate (`sdk-rs/algos/enforced-risk`, cap mode,
Sam 2026-12-11). There is no TypeScript policy here: every decision, sizing line, refusal text, reservation step
and settings default comes from the crate through `policy.ts`, the one binding to the combined wasm engine's
`enforcedRiskCall(op, input)` (ops `cliAdmitOrder`, `cliAlgoStart`, `cliGovernedAccount`, `reservationOp`,
`legPositions`, `isWorkingOpeningRow`, `withEnforcedRiskDefaults`; `$f` encodes non-finite numbers, as the parity
oracle does). Op shapes live only in `policy.ts` and follow `sdk-rs/hosts/wasm/js/engine.d.mts`. Never import
`@tealstreet/script-api-core/src/order/enforcedRisk*` or `riskCurrency` under `src/order/`, and never import the
wasm package from cli-core source (the web worker shares it): the standalone CLI registers the call with
`setEnforcedRiskPolicy`.

- Two registrations: `setCliEnforcedRiskHost` (settings, account, report, optional `autoStop`) and
  `setEnforcedRiskPolicy`. Only the standalone CLI makes them, so the web worker and `exchange-mcp` never gate here
  (web refuses a governed account's CLI line). With a host, the mode on and no policy, or a crate call that fails,
  an opening refuses NotSent (`EnforcedRiskRefusalError`) and a reduce-only order or close still passes (R3).
- The host's part: read the store into a `CliTradeSpec` (`book.ts`: balance slice, lot step, native remaining,
  ticker) plus the running chases/TWAPs; hold the per-account ledgers, the brackets this process sent, pending
  TWAP starts and flights (`ledger.ts`); apply the answer (sent amount and stop, `reserved` under the host's
  `sendId`, the `ledger` and `sentBrackets` records stored as returned, the `sizing.reason` line through
  `host.report`). A fill is journaled under the account `cliGovernedAccount` names.
- **Under a percentage max loss, a balance not read yet refuses as not loaded** (TEAL-1136, web's TEAL-1132 rule).
  `book.ts` reads a coin the venue lists no row for as NaN (`lacksMarginRow`), never as the account total; the crate
  refuses all but an order that purely closes. With no currency listed, or a dollar one missing, the total still
  stands. A fixed max loss, or Auto SL's frozen one, never waits.
- An opening whose stop the venue's engine would refuse (TEAL-1038) is refused by the crate, unreserved: a market one
  past `venues::market_entry_stop_limit`, any resting one where `entry_stop_refused_on` says so. The host only passes
  `maximumAmount`, which ApeX's limit needs.
- **Callers must read `exchange.placeOrder` after preparing**: the first reservation (or deferred admission) installs
  `installCliEnforcedRiskSettlement` (`exchange.placeOrder(prepareCliOrder(...))` reads the callee first, so the
  first send would bypass the wrapper). A prepared order that will not be sent must be released with
  `releaseUnsentCliOrders` (`prepareCliOrders` does it for a refused rung).
- Release is evidence only (answer, fills, venue reads scheduled from every gate), never a timer (a TWAP start
  stand-in also expires after 15 s). The proof is `readPositions` (fresh, only where `capabilities.freshPositions`);
  `refreshAccountOrders` is only a reconcile ask. `fetchPositions` is never evidence. A timed-out send needs a read
  issued 10 s past its timeout. The CLI has no Clear: a restart drops the ledger.
- **A counted order that leaves the list asks for that read itself** (`countedOrderLeft`, web's TEAL-1096): the reads after
  its answer stopped while it rested, so a cancelled entry counted until the next opening, which it made refuse. The read
  goes out 1.5 s later, since one update without a row is no proof; an opening typed within those 2 s still counts it.
  When to read is `script-api-core/src/order/evidenceReads.ts`, meant for every host. A failed read's wait outlives its
  loop, so an order that keeps leaving and coming back brings no read forward while reads fail.
- **The minimum a sized-down order is held to is the engine's** (`cliSmallestOrder` over `exchange.sliceMinimum`; the Rust
  hosts read the same `Venue::order_minimum`). Never `market.limits.amount.min`: OKX, BloFin and MEXC publish it in coins
  and take orders in contracts, so an order far above the minimum was refused. Read it in the gate only, never in
  `cliTradeSpec`, which store listeners call.
- **An order and its fill must be on the same leg (TEAL-1266, web TEAL-1252).** The crate's `isHedgedTrade` is the one
  rule for both: a listed hedge row, else the leg the ledger holds on the symbol, else a listed one-way row, else the
  account's reported mode (`store.options.isHedged`, the trade spec's `accountHedged`). A flat hedge account may list no
  row: its first entry was held on `net`, its fill booked on `long`, and it counted up to three times.
- A send's fill journal starts at the position the store proves (`positionsComplete`; the crate opens it with the
  reservation). Every fill is also held in `ledger.ts` as unproven until the position moves by it, a read asked for after
  it lands, or the leg is flat; Auto SL moves no stop on that symbol farther meanwhile (TEAL-1150).
- An out-of-date position list (`loaded.positionsStale`) proves no size, zero or not, in `provenLegs` and in the crate's
  `proven_legs` (the trade spec's `positionsStale`, TEAL-1180): an order first counted from one stays counted until a
  fresh read, or a restart where the venue has none.
- **A stream gap settles nothing (TEAL-1099, the box's `LandedFills` rules).** `noteCliStore` watches each tracked
  account's store, and runs before anything reads the ledger; a drop between two looks shows in
  `socketHealth.privateCloseCountTotal`. From the last current list to the next, no move proves a fill (`positionsGap`),
  an opening row that leaves stays counted for its unfilled part (`holdUnlisted`; one of unreadable size goes on refusing
  new openings, TEAL-1304), and a read's answer proves nothing if it
  was asked for before both lists were current again. The first current positions list settles each leg it shows by itself
  (`currentList`), for the fills heard before the gap. **An order is let go only once the orders list and the positions
  list have both been read since the gap and are current** (`bothSince`; loaded and not `ordersStale`/`positionsStale`):
  until then a missing row may still rest, so it counts, and an empty orders list that is loading proves nothing. A new
  exchange object for the account is a gap too, and so is every routine private-socket close; a read proves nothing until `loaded.positions` was seen. A send already counted when its row leaves (its own, or an
  earlier gate's) is held the same way.
- **A hold is told.** `noteHolds` prints one line per symbol and side once it lasted 3 s with the orders list current, and one
  when it ends. The gate passes `heldCliSends` as `held`; the crate decides again without them and names the hold only
  where the order would have been larger. `heldCliOrders` is the readable state.
- **`noteCliStore` throws when the crate refuses a step; use it only where a failure must stop the decision** (the gate's
  read, a maintainer view). Listeners and code after a send use `followCliStore`, which prints each failure once.
- Auto SL (tighten, then admit; the web now sends the add first and moves after, the CLI stays with the safer order): where `host.autoStop.active` holds for an opening's side, the gate
  does not decide synchronously. The order is marked pending; at send time the wrapper (or a script admission's
  `beforeSend`) builds the exact `cliAdmitOrder` input, awaits `autoStop.tightenThenAdmit`, and applies the answer
  as the synchronous path does. A refusal or failure is NotSent. A script's `beforeSend` admits each opening LEG the
  adapter hands it (its close already sent, so `opening: true`, priced with no closing credit) and answers the terms
  admitted, which the adapter sends: a size cut, and the bracket the crate attaches, never refuse for differing from
  the unsplit order. The CLI's one-shot commands have a host too, which admits without a tighten; without `autoStop` every opening is
  admitted synchronously. `updating` settings refuse an opening (`refuseUpdating`) except one deferred to that host,
  which waits for the read itself.
- **Only Auto SL's own stop picks its trigger source (TEAL-1163, web #11740).** `autoStopTriggers` applies where the
  admission names an `autoStopLeg`: mark where the venue offers it, KuCoin last (or its take profit's source, since it
  sends one for both). The trader's own stop, and a planned stop the crate attaches, keep the source the order names.
  Choosing it is the host's; the crate's `cli_gate` answers no source.
- Auto SL ownership (TEAL-645, as web's settle): an admission whose order carries Auto SL's own stop returns
  `autoStopLeg`; its answer (ids, a journal's placed entry legs, or none; a batch's only where it answered exactly
  one id per order, in order; a failed batch's only by the entry element carrying the order's own client id, since a
  venue may plan a batch out of input order, or every order released where the whole batch's entries surely never went) goes to `autoStop.noteOwnEntry`, which
  records the entries and the leg in the maintainer and sends the record. The crate sends an add bare where the
  side's Full stop covers it and refuses one over the trader's Full stop farther out, or any resting or triggered
  add over the trader's HyroTrader slot (its entry stop takes that slot on fill).
- The trader's size-less stop loss (`stop` with no `$` size, `breakeven`, a script's): the settlement wrapper reads it
  from the order itself and calls `autoStop.takeFullSlot` right before each send, a retry, a batch member or a
  script's fresh object included (the slot is the trader's from then on, so Auto SL never moves it), and
  `restoreFullSlot` only on a definitive refusal, and only if no later stop on the side took the slot since. It is
  refused while an own HyroTrader entry's bracket rests on the side; `gateCliOrder` asks that already while preparing
  (`fullSlotRefusal`), so `breakeven` changes nothing for an order it would refuse. Where `breakeven` edits the stop that
  covers the position (`moveStop`), `editTraderStop` hands that stop over the same way, on every venue: it may be Auto
  SL's own, which would move it back. `move` and `bump` of Auto SL's stop hand nothing over. The CLI script host
  installs the wrapper in `getExchange`. Auto SL's own stops go through the same placement marked `asAutoStopSend`,
  which skips the hand-off. Without the hooks the stop simply goes (R3).
- An opening algo on a side Auto SL runs goes to `autoStop.algoStart` (the side's frozen max loss, refused during a
  takeover or on settings that are not current); a host without it refuses such a start.
- The CLI script adapter binds `admitOpeningOrders` to `admitCliOpeningOrders`: script sends settle through the
  admission's `reserve`, not the wrapper. Its `sizing` reaches the script's result and the `[script]` audit row.
- `chase` and `twap` call `gateCliAlgoStart` (Sam, 2026-12-13): the crate gates the whole algo as one capped
  opening. A TWAP's start reservation is held until its manager shows it (or 15 s pass); then the book counts it.
  Each TWAP start claims exactly one new TWAP (`claimedTwaps`). Known gaps: a TWAP slice between leaving
  `ordersSizes` and its fill, and a chase's last fill before the position frame, are counted nowhere for that moment.
- Overrides and planned stops are keyed by the CLI's saved account name.
- Tests: `gate.test.ts` pins the plumbing against a fake call; `gate.wasm.test.ts` runs the real engine
  (`SAFE_CEX_WASM_TESTS=1`, `yarn workspace @tealstreet/cli-core test-wasm`, needs `pkg/node` built).
- Amends (`move`, `bump`) and stop edits are not gated in the CLI yet. Cross-trade copies are exempt (design Q7);
  `cross-trade run` prints that at start when the mode is on.

## Unknown position size refuses a close

`nativeCloseSize` rejects the shared helper's null result before rounding or
placement. Position percentages use the same wrapper, so neither full nor
percentage closes can turn unknown evidence into a guessed quantity.

Pass a percent size its position side through `TradingBaseCommand.sizingSide`: a hedge
account can hold both legs of a symbol, and without a side the first one listed wins.

Position percentages for close-like commands use shared `roundPercentageCloseSize`:
under 100% floors to the native step and refuses a zero result with size/step;
100% preserves the full native size. A dollar size on a closing order (`reduce`, `close`,
`stop`) floors to whole contracts on MEXC too, and is refused at 0 (TEAL-1207); a native
amount handed to shared order preparation is still kept exactly or refused. CLI's
existing over-100% close cap remains.
Both single-position and global closes validate the requested native amount
before capping it at the position size, so the cap cannot hide an invalid step.

## Order sizing: "linear" does NOT imply 1 contract = 1 base coin

`TradingBaseCommand.notionalToSize` (and the `%bal` path beside it) must divide
the base amount by `market.contractSize` via `baseToNativeContracts`. Both
handled **inverse** contracts from the start, and both assumed every _linear_
venue uses 1 contract = 1 base coin. That is true for bybit / bitget —
and false for **OKX**, whose linear swaps publish a real `ctVal`:

```
DOGE-USDT-SWAP   ctVal 1000 DOGE   $10 → 142.86 base → sent as 142.86 contracts = $10,000
BTC-USDT-SWAP    ctVal 0.01 BTC    0.0001 base → adjust(_, lotSz 0.01) → 0 → rejected
```

One bug, opposite symptoms depending on which side of 1 `ctVal` falls: an order
1000× too large (rejected `51008 Insufficient USDT margin` — on a _healthy_
account) or one that rounds to zero (`must be finite and positive after
adjustment`, which is why sub-lot positions could not be closed).

**This function is shared by three runtimes** — the terminal CLI, the **web CLI**
(`apps/web/src/components/cli/CLI.tsx` imports `cli-core` and runs it in the
browser), and the worker command executor. It is not CLI-only.

`apps/web/src/order/createMarketOrder.ts` does its own equivalent division, which
is why the web **order form** was never affected. Don't "unify" by adding the
conversion inside an exchange's `placeOrder` — the web order path would then
double-convert. `BuyCommand.test.ts` now covers both linear ctVal directions.

## Symbol resolution is safe-cex `resolveMarket`, and nothing else

Every typed symbol (order commands' `validateSymbols`, `transformSymbol`,
`symbol` and the bare-symbol prompt shorthand, `position`, `cancel`,
`whitelist`/`fatfinger`, and the `wait`/`if`/`when` conditions) goes
through `utils/resolveMarketSymbol.ts`, over safe-cex `resolveMarket` (TEAL-582)
with a USDT default for a bare base. Do not add a local matcher beside it: the
old base-prefix one took `SFPUSDT` and `stop` for `SUSDT`, and the old exact-only
check in `scale` was a second policy.

**`resolveMarket` guesses; `readTypedMarket` (`utils/typedMarket.ts`) does not.** The
resolver treats a prefix and a product as hints, swaps an unlisted quote and breaks
ties by volume. An order may not: a venue, builder DEX, product or quote the user
typed must be the market's, and several equal fits are a refusal. Such text resolves
to `undefined`, so every "unknown symbol" path already sends nothing, and
`marketRefusal` words the error with the choices. Conditions throw it, because `if not
long X` would act on a market nobody could read. **Every part of an `either`/`both`
resolves its markets (`ParsedCondition.resolveMarkets`) before the parts combine**:
`some`/`every` stop early, so a refused part that never ran used to let
`if (either (price > 1) or (long BINANCE:BTCUSDT.P)) (buy …)` send. `when` resolves at
arm time and refuses rather than arming. The bare-symbol shorthand sends a refused
token to `symbol`, so it prints the refusal rather than "Unknown command". The rule and the refused fixture
rows are the command bar's (NX `command-core` `args/typedMarket.ts`, TEAL-581):
change both together.

`resolveMarketSymbol.parity.test.ts` holds it to the shared resolver fixture and
to real listings from every venue. Test fixtures need real market `id`s and a
real venue `name`: since TEAL-676 an unknown name is refused (`unknownExchange`),
so a fixture with an invented venue resolves nothing.

## The trigger order-command allowlist (`src/order/orderCommandAllowlist.ts`)

`classifyOrderCommand(text)` turns a webhook trigger's command into typed actions
(`buy`/`sell`/`close`, sizes and prices left unconverted) or one typed refusal. The
router Worker's DO runs it at admission (REALTIME_EVENTS_v1 §13.5, TEAL-656), so:

- **Its runtime imports are import-free modules only** (`order/orderNumber.ts`, `order/orderTokens.ts`,
  `commands/parseArgs.ts`, `preprocess/tokenize.ts`), held by
  `orderCommandPurity.test.ts`. Do not import safe-cex, script-api-core or the
  registry there. `orderCommandAllowlist.workerBudget.test.ts` bundles it as the Worker does
  (esbuild, neutral platform), holds it under 16 KB (about 9 KB today), runs every TEAL-566
  example (`teal566Examples.ts`) through the bundle under the Worker's CPU limit, and fails on
  any UI phrase in it. A refusal is `{ reason, segment, token? }`: hosts word it.
- **The token grammar has one home, `orderTokens.ts`.** `parseSizeAndConvertIfUsd`,
  `processPrice`, the non-symbol filter, `CloseCommand`'s size detector and selectors,
  `BaseBuySellCommand`'s modifiers and the preprocessor's price anchors all read it.
  Change a size, price, modifier or close selector there, and both sides follow.
- **`parseOrderSize` is the one size parser**: it types `$N`, `N$`, `N%`, `N%bal` and `N%pos`,
  refuses a bare number as `plainSize`, converts nothing and returns no text; the CLI words its
  errors in `parseSizeAndConvertIfUsd`. **`buySellSymbolSlots` is the one rule for where a
  size-first buy/sell names its market** (any slot after the size but a modifier or its price,
  so `buy $100 X at 5` and `buy $100 at 5 X` are the same order); all three CLI paths and the
  classifier read it.
- **Argument placement mirrors `BaseBuySellCommand` and `CloseCommand`**, with the
  symbol taken as written (the resident resolves it). `orderCommandAllowlist.cliParity.test.ts`
  drives generated commands through `preprocessCommand` + `executeCommand` and
  fails if a classified command places different orders, or if a grammar refusal
  is one the CLI accepts. It lists markets spelled like modifiers and close selectors,
  because a keyword read as a market is the misparse it exists to catch.
- **The box runs exactly what it returns.** `orderCommandAllowlist.dispatchFixture.test.ts` keeps
  `sdk-rs/hosts/server/tests/data/automation-dispatch-v1.json` equal to its output for every
  TEAL-566 example, and the box's automation route parses and plans each one. Its `fingerprints` rows
  are the action hashes the box and the router must both compute. A changed action
  shape fails here first; regenerate with `WRITE_DISPATCH_FIXTURE=1` and change the Rust wire with it.
- **A price amount offset adds with safe-math `add` on both CLI paths**: `processPrice`
  (`at +0.005`) and the preprocessor's anchor fold (`$last +0.005`). The two forms
  share one `PriceSpec`, and float addition at a half tick rounds a whole tick away,
  so neither path, nor the resident, may add the offset with plain `+`.
- It is stricter than the CLI on purpose: no focused symbol, one market per action,
  only the `$last`/`$bid`/`$ask`/`$mark`/`$index` anchors (read from the ORDER's
  market, since a trigger has no focus), and only `;` chains. `webhook/webhookGuard.ts`
  is a different thing, the CLI REPL's denylist for relayed commands, and stays.

## Typed numbers have one reader (`src/order/orderNumber.ts`, TEAL-1156)

`parseOrderNumber` (also `BaseCommand.parseOrderNumber`) reads the whole text or answers NaN; build a new token
shape from `ORDER_NUMBER`. **Never `parseFloat`, `parseInt` or `Number` on text a trader typed**: `set @x 87,500`
then `@x*2` once placed a limit at 174. Only clear grouping is taken (`1,000,000`, `1,234.56`).

- A variable's text goes through `parseSubstitutedNumber`, which also reads the exponent `String(1e-7)` writes.
- `commaNumberHint` words a refusal as the command bar does. `refusedOrderToken` applies it to every order command
  before parsing, except to the first argument of `cancel` and `move`, which may be a comma list of numeric ids.
- `typedNumbers.test.ts` runs every slot of every command with plain, grouped and unreadable numbers. Add a row for
  a new number slot.

## Token detection gotcha — `validateSymbols` rejects size-shaped strings

Tokens like `'1000$'` (suffix-USD size) and `'5%'` (percent) must never reach
symbol resolution. Some chains list a coin with base `'1000'`, and the old
prefix matcher absorbed `1000$` as that market, so `buy 1000$` reached the
exchange with no `qty` ("orderQty is required" from Bybit).

`validateSymbols` runs a `tokenLooksLikeNonSymbol` filter first. Anything that
already parses as a size (`$N` / `N$` / `N%` / `N%bal` / `N%pos`), a
signed/unsigned numeric, or a relative percent (`+1%` / `-1.1%`) is rejected
upfront. It stays load-bearing with `resolveMarket`, which matches a venue's
numeric market id exactly (Lighter's `69`): `assertUnambiguousOrderModifiers`,
the prompt shorthand and `wait fill` apply the same refusal. Conditions memoise
their resolution per exchange and market list, because `wait` checks every 100 ms and an
unknown symbol costs about 2 ms to refuse.

**A held market decides only `pos`, and only for a bare base.**
`resolveMarketSymbol`'s `preferred` (held markets) is passed by `pos` alone,
which only displays. Conditions read a symbol exactly as orders do, or
`buy eth; wait long eth` released on a held ETHPERP while the buy traded
ETHUSDT. `preferred` is consulted only when the resolver answered by
base + quote for a plain alphanumeric base with no perp tag (`isBareBase`, not
`baseQuote(input).quote === null`: that misses `EXCHANGE:` and `.P`, so a
TradingView ticker or `BTC-PERP` read a held quarterly; a market's whole base,
`TUSD`, is bare too), and only for a held
listing of the same asset. Filtering the list to held markets first let the
stablecoin stand-in turn `BTCUSDT` into a held `BTCPERP`. `unwhitelist` and
`unfatfinger` remove an entry named exactly before the resolved one, because
those lists are shared by every account.

**`whitelist` / `fatfinger` take a market only when the focused account names
it on its own** (`resolveSharedListSymbol`: step `exact`, a bare base, or step
`tradingView` with a prefix naming this venue; the resolver reads a prefix only
as a hint). Text that reads as a market here only by translation is refused
(stored as typed it caps nothing here, as the market it may mean another
account's); text nothing here matches is kept as typed. Translating it put the guard on the wrong market:
`fatfinger 0.01 BTCUSDT` on a Hyperliquid focus capped `BTC-PERP` and left
Bybit's `BTCUSDT` uncapped, and `fatfinger 10 HYPERLIQUID:BTCUSDC.P` on Bybit
loosened the `BTCPERP` cap.

If you add a new size-shaped or price-shaped token to the user-
facing surface, also extend `tokenLooksLikeNonSymbol` so the symbol
resolver can't claim it. Tests in `BuyCommand.test.ts` (`e2e: buy
1000$ when an exchange has a base="1000" market`) lock the contract
in.

## Table Formatting System

The table system provides platform-agnostic table rendering that automatically adapts to the execution environment (real terminal vs web terminal).

### Location

`packages/cli-core/src/table/Table.ts`

### Key Exports

```typescript
import {
  renderTable,
  cell,
  separatorRow,
  setTableRenderMode,
  getTableRenderMode,
  type TableData,
  type TableColumn,
  type TableRow,
  type TableCell,
  type TextStyle,
  type TableRenderMode,
} from '@tealstreet/cli-core';
```

### Usage Example

```typescript
import { renderTable, cell, type TableData } from '@tealstreet/cli-core';

const tableData: TableData = {
  columns: [
    { header: 'Status', width: 10 },
    { header: 'Exchange', width: 10 },
    { header: 'Symbol', width: 10 },
    { header: 'Count', width: 8, align: 'right' },
  ],
  rows: [
    {
      cells: [cell('Running', 'green'), cell('bybit'), cell('BTCUSDT'), cell('1,234', 'none', 'right')],
    },
    {
      cells: [cell('Stopped', 'dim'), cell('binance'), cell('ETHUSDT'), cell('-', 'dim', 'right')],
    },
  ],
  footer: 'Total: 2 recordings',
  footerStyle: 'dim',
};

// Renders based on current mode (terminal or web)
const output = renderTable(tableData);
```

### Render Modes

The system supports two render modes:

1. **Terminal Mode** (`'terminal'`): Uses box-drawing characters for borders

   ```
   ┌────────────┬────────────┬────────────┬──────────┐
   │ Status     │ Exchange   │ Symbol     │ Count    │
   ├────────────┼────────────┼────────────┼──────────┤
   │ Running    │ bybit      │ BTCUSDT    │    1,234 │
   │ Stopped    │ binance    │ ETHUSDT    │        - │
   └────────────┴────────────┴────────────┴──────────┘
   ```

2. **Web Mode** (`'web'`): Uses ASCII characters with non-breaking spaces
   ```
   Status      Exchange    Symbol      Count
   ----------  ----------  ----------  --------
   Running     bybit       BTCUSDT        1,234
   Stopped     binance     ETHUSDT            -
   ```

### Setting the Render Mode

```typescript
import { setTableRenderMode } from '@tealstreet/cli-core';

// Set at app startup based on environment
setTableRenderMode('terminal'); // For real CLI
setTableRenderMode('web'); // For web terminal
```

The mode should be set once at application startup:

- **CLI app**: Uses the default `'terminal'` mode (no explicit call needed since `'terminal'` is the default)
- **Web terminal**: Sets `'web'` mode in `apps/web/src/components/cli/webPlatformAdapter.ts`
- **Web worker (cli-core worker-host)**: Sets `'web'` mode in `packages/cli-core/src/worker-host/WorkerPlatformAdapter.ts`

### Cell Helper

The `cell()` function creates styled cells:

```typescript
cell(value: string, style?: TextStyle, align?: 'left' | 'right' | 'center'): TableCell
```

**Text Styles Available:**

- `'green'` - Green text (success, running)
- `'red'` - Red text (error, stopped)
- `'yellow'` - Yellow text (warning, paused)
- `'cyan'` - Cyan text (info)
- `'dim'` - Dimmed text (secondary info)
- `'bold'` - Bold text (emphasis)
- `'none'` - No styling (default)

### Separator Rows

Add horizontal separators between rows:

```typescript
import { separatorRow } from '@tealstreet/cli-core';

tableData.rows = [
  { cells: [cell('Header'), cell('Value')] },
  separatorRow(2), // 2 columns
  { cells: [cell('Row 1'), cell('Data')] },
];
```

### Column Configuration

```typescript
interface TableColumn {
  header: string; // Column header text
  width: number; // Fixed width in characters
  align?: 'left' | 'right' | 'center'; // Default: 'left'
}
```

### Important Notes

1. **Always use the shared table system** - Don't create custom table formatters
2. **No emojis in tables** - Emojis render incorrectly in some terminals. Use text + color styles instead:
   - Instead of `'🟢 Running'` use `cell('Running', 'green')`
   - Instead of `'⏸️ Paused'` use `cell('Paused', 'yellow')`
3. **Web mode uses non-breaking spaces** - This prevents HTML whitespace collapse
4. **Column widths are hints** - Web mode may auto-adjust based on content

## An amend re-checks the price AFTER rounding

`bump` and `move` validate the shifted price before handing it to
`prepareCliAmendPrice`, which is not enough: rounding itself can produce zero.
An order at `0.001` on a `0.001` tick bumped by `-0.0008` is a valid `0.0002`,
and `roundOrderPrice(0.0002, 0.001)` is `0` — so the amend reached the venue as
`price: 0`. `prepareOrder` and `createCoreAdapter.updateOrder` both re-check;
this was the one copy that did not.

## Worker output is tagged with the request's `reqId`

`WorkerPlatformAdapter(exchange, reqId?)` and `commandRouter(…, reqId?)` stamp
every `exec-log` line with the `reqId` the browser sent, and safe-cex's
`CommandHandler` answers a THROWN command with a failed `exec-result` for that
reqId. Before this, output was untagged — anything listening on an account
(every CLI tab, the command bar) received everyone's lines — and a throw left
an awaiting caller to its 30s timeout. The command bar uses `cb:`-prefixed
reqIds and CLI tabs skip those lines; keep both halves if you change either.

## `be` answers the ENTRY price, and that is a data limit

`BreakevenCommand` calls the shared arithmetic in
`script-api-core/src/order/breakevenPrice.ts` and supplies **no `bankedPnl`**.

It was briefly wired to `Position.realizedPnl` behind a per-venue capability
flag. That was reverted, because three of the five entries were assertions and
one was contradicted by measurement already in the repo:

- **bitunix** — `docs/POSITION_MODEL_VENUE_EVIDENCE_v1.md` measures
  `realizedPNL` over a deliberately funding-bearing 90-day window and concludes
  it is net of fees AND funding. Captured `position` frames in
  `bitunix.ws-private.ts` show it equal to `fee` on a fresh open.
- **bybit** — `curRealisedPnl` appears in three mapper lines and nowhere else:
  no fixture, test, comment or doc says what it means. What evidence exists
  points the other way, since `bybit/CLAUDE.md` and the journal adapter both
  treat bybit's position-level realised figure as net of fees and funding.
- **paradex** — inferred from the field's NAME. That is not evidence.

And on venues that do report something: lifetime per symbol on asterdex,
surviving the close on lighter, funding and fees folded in on bitget,
base-denominated on every inverse contract, absent entirely on binance, okx,
blofin, kraken, woo, coinbase and most others.

**The web app does not read that field either.** It derives banked PnL and fees
from the user's own FILLS (`processTrades`), reconstructing each position
lifecycle itself. That is the only sound route. The CLI cannot take it yet — it
never calls `fetchHistoricalFills` — so entry is the honest answer and the user
docs say so.

**A claim about what a venue field MEANS needs a measurement or a citation.**
`exchangeMetadata.ts` briefly carried the comment "the name says the scope".
That sentence should have been impossible to commit.

**The offset is not side-aware.** `+` is up the price axis for both sides, so
`be +3%` locks a little in on a long and WIDENS a short's stop; the short
equivalent is `be -3%`.

**It never cancels first (TEAL-1171).** Break-even right after an entry sits at the
mark, so exchanges refuse it often, and a cancelled stop was then gone.
`order/moveStop.ts` edits a stop that covers the position with `updateOrder`, since
OKX, Bitunix and the Binance family hold one whole-position stop. The engine edits in
place, or cancels and places again; when it can't put the old stop back it reports
`unprotected`, and `be` then never says the stop is unchanged. BingX never puts it
back and Derive edits only limit orders, so there, and where no market stop covers the position, the new stop goes first.
An edit sends only the price, so the stop keeps its trigger type and its reduce-only flag.

**A stored row is not proof that the exchange lists an order.** Bybit and MEXC add an
accepted order themselves (`publish_local_create` in `venues/bybit/src/trading.rs`). Old
stops go only after `requestOrdersRead` + `hasOrdersReadCover`: a read sent after the
order replaces the rows. Engines without `refreshes_orders` can't prove that, so the old
stops stay. The new order is found only by its returned id (or `<id>_…`, as OKX lists it).
Bybit's whole-position stop returns none; then it must be the one row that is new since the send,
has the new price and size, and is no open entry's leg (`isOpenEntrysLeg`). Reads are cut off at
the 10 s limit, as the engine's own runs to 120 s. "Position closed" needs a fresh `readPositions`
where the venue has one, else `loaded.positionsComplete` (`order/positionProof.ts`, shared with
`close`); `loaded.positions` only means a table arrived. Every venue sets the
flag from a clean read (`sdk-rs/POSITION_COMPLETENESS.md`, Derive since TEAL-1200). OKX lists
a market stop with `conditionalOrderPrice: -1`; only a positive one is a limit.

**Beyond the mark it adds a take profit and keeps every stop.** A take profit protects
nothing, so it never replaces a stop.

**Hosted accounts differ.** `sdk-rs/algos/exec/src/protection.rs` still cancels first.

**It replaces stop losses only.** `cancel stops; stop $entry` is not the same
thing — `cancel stops` means "not a limit, not a market", which takes out every
rung of a TP ladder.

## `when` — the only primitive that outlives the prompt

`when (<condition>) (<command>)` arms a command to fire ONCE, later.
`src/triggers/triggerRegistry.ts` owns the arming; `WhenCommand` owns the
parsing. It exists because `wait` cannot do this job and cannot be made to:
`wait` holds the line it is typed on and is capped at ten minutes
(`MAX_TIMEOUT_MS`), while "move my stop when TP1 fills" is a wait of hours at a
prompt the user wants to keep using.

**The parens are the syntax, not decoration.** A condition is variable-length
(`fill BTCUSDT`, `both (A) and (B)`, `@x >= 5`) and so is a command, so no
heuristic can find the split. `if (<cond>) (<then>)` solved this first in the
preprocess layer; `when` borrows its `peelParenBlock` and parses from
**`ctx.raw`** — `parseArgs` splits on whitespace and loses the grouping.

**The two halves resolve at different times, and getting it backwards is
silent.** `preprocessSegment` has a `WHEN_COMMAND` branch modelled on
`SET_COMMAND`'s "preserve the target, substitute the value": the CONDITION is
substituted at arm time, while the position giving `$entry` and `$roe101` their
meaning is the one the user is looking at; the ACTION is kept LITERAL and
re-preprocessed when it fires, because `be +3%` must read the position as it
will be then. Substituting the action would freeze it to a price computed
before TP1 ever filled. `FULL_PASSTHROUGH_COMMANDS` is the wrong lever here —
it would keep the condition literal too, and `parseConditionText` needs numbers.

The condition is substituted with `keepLiveVarsLiteral`, same as `wait`: a
condition is re-CHECKED every poll and `parseConditionText` resolves an `@x`
LHS at check time, so freezing a live var would compare against a snapshot
taken when the trigger was armed.

Firing is SERIALIZED through a module-level promise chain, and the depth is
restored rather than zeroed. Both are one bug: `firingDepth` is module state
read by a nested `when`, and two triggers firing in the same tick interleaved
across the `await` and reset each other to 0 — so a self-arming trigger could
slip past the cap meant to stop it placing orders in a loop. The host puts a
fired command on the REPL's own `commandQueue` for the related reason: a
trigger fires from a timer, and without that it interleaves with a chain the
user is midway through.

The branch runs **after alias expansion**, at the same point `wait`'s
`keepLiveVarsLiteral` check does and for the same reason: reached through an
alias the head is the ALIAS, so a check placed earlier misses it entirely and
an aliased `when` gets both halves substituted — freezing the action to a price
computed before the trigger ever fired.

**It fires through the HOST, not through `executeCommand`.**
`CLIPlatformAdapter.runChain` is optional and its absence is load-bearing.
`executeCommand` does no preprocessing — that lives in `repl.ts`'s
`processCommand`, along with alias expansion, chain operators, the runner
failure contract, `recordWriteOp` and `taskAction` dispatch. A trigger firing
`chase` through the raw executor would return a `taskAction` nothing acts on,
and its orders would never reach the audit log. `repl.ts` assigns `runChain`
inside `startRepl` and NOT at module scope, because `runSingleCommand` shares
the same adapter and `teardownOneShot` calls `process.exit` — a trigger armed
one-shot could never fire, so `when` reads the missing hook and refuses.

**A fired command is SCOPED to where it was armed.** `runChain` takes an
optional `{ symbol, account }` and the REPL applies it through
`runWithAdapterContext` — the same per-call override the listener's `cmd:exec`
uses, which scopes a run without mutating the session the user is still typing
into. Without it a trigger armed on BTCUSDT would fire `be +3%` against
whatever symbol the session had drifted to, and move the wrong position's stop.
That override's `printSink` is now optional for this: a context can exist purely
to scope a run, and the fired command's output belongs on the terminal like any
other, so consumers guard on `ctx?.printSink` rather than on `ctx`.

**The exchange is re-resolved at fire time**, never closed over: switching
account calls `stopExchange` on the old instance, so a captured reference would
poll a dead store and send its order to an account the user has left. A null
exchange keeps polling rather than settling — an account mid-reconnect is not a
reason to stop protecting a position.

Three limits, each with a reason: it fires **once** and disarms; it **expires
after 12h**, because an invisible trigger that can live forever is one that
fires a market order next week; and it refuses past **5 levels of nesting** — a
trigger arming its next rung is a ladder, a trigger arming itself is a loop
that places orders.

**Triggers are listed FIRST by `listTasks`.** Bare `kill` takes the last active
row, which has always meant the chaser or TWAP just started; appending would
move that target onto an armed `when`. `TaskRow.side` is optional for the same
honesty reason — a trigger has no side, and reading one out of command text
would be a guess.

The poller is a self-rescheduling `setTimeout` with `unref()`, never
`setInterval` (root CLAUDE.md). The `unref` is not a nicety: a ref'd timer here
reproduces the `logger.ts` bug users reported as "the CLI never exits".

## `buy` / `sell`: two parser traps that both routed real orders wrong

**Any leftover bare number refuses, not just one >= 100.** The forgotten-`at`
guard in `BaseBuySellCommand` used to fire only above 100, a threshold that
silently assumed BTC-shaped prices. On a coin quoted in cents it never fired,
so `sell 33$ 0.051533 reduce` DROPPED the price and market-sold — reported by a
user as take-profits filling instantly at a terrible price. No reading of an
unconsumed number here means anything, so the magnitude test is gone.

**The limit path skips `stop` in its trailing-symbol scan.** The market and
`best` paths already did; this one skipped only `reduce` and `po`. So
`buy 100$ at 0.051124 stop 0.049570` walked back from the end, hit the literal
token `stop`, and the old `resolveMarketSymbol` prefix-matched `STOP` against
any base a venue lists — reproduced in a test as an entire bracket placed on `SUSDT`
instead of `BTCUSDT`. Note the reproduction needs a TICKER, not just a market:
`validateSymbol` checks `store.tickers`, which is why the default fixture hid
this.

## Structured command failures

`executeCommand` preserves actual thrown `Error` attribution as optional
`ExecuteResult.errorDetails`, using safe-cex's `src/commandOutcome` allowlist.
The worker router forwards it alongside the existing error string and
`errorReported` flag. Interrupted native writes may carry caller client IDs and
`outcome: 'unknown'`; known partial venue rejections retain accepted order IDs
without becoming unknown outcomes. Neither serialization nor timeout authorizes
a retry or reconstructs missing native-generated IDs.
A thrown failure that placed orders names them, and an entry left without its stop or target
says so (`order/placementFailureText.ts`, TEAL-1173), from the legs' `role`.
"Your position is open" needs a fill of that entry's own ID, never a position on the symbol. `errorDetails.message`
keeps the original words.
The outer executor always prints a thrown failure as the command's result, even
when safe-cex already emitted it as an exchange `'error'`: that listener filters
suppressed categories, shows auth failures once per account and dedupes repeats,
so it cannot guarantee the user sees a re-run rejection. The worker router skips
its own extra `exec-log` because the executor line already reached the stream.

This outer-executor contract covers errors that propagate from awaited order
calls. Fire-and-forget nuke logs errors internally and keeps its existing result
semantics; the outer executor cannot recover metadata it has discarded.
A full `close` succeeds only when the position is proven gone (`order/confirmClosed.ts`,
TEAL-1174): acceptance is not a close, and neither is a row missing from the store, which a
resync also empties. One rule says what the current list is, `currentPositions` in
`order/positionProof.ts`, for `close`, its confirmation and `be`. `confirmClosed` waits 5 s, up to
10 s for a read still out (Bitget holds one for up to 5 s after a fill), then fails naming what is
still open or could not be confirmed, always `unknown`: an accepted close never reads as having had
no effect. Derive never sets `positionsComplete`, so its full closes end unconfirmed. The engine keeps
`positionsComplete` when the private stream drops, so read it only through `positionProof.ts`, which also
refuses `positionsStale`. On such a list every named symbol is uncertain and a partial close reads first.
Listed positions are sent before the read that looks for missing ones (a partial close of one symbol
reads first), and what it shows is closed too. When nothing is open, `close` says "No open position
on X" and exits 0, never "Positions closed", but only on that proof. Without it, it ends `unknown`.
A close of several positions also fails when any leg was refused, `notSent` only when nothing
was accepted or in doubt. The typed `close` that runs in Rust (web terminal, hosted) is its twin
(`sdk-rs/algos/exec/src/native/close.rs`, TEAL-1180): change the proof or the words in both.
Every `prepareCliOrder` caller passes `cutNotice`, so a reduced order is always printed.
Swarm, multi-symbol `buy`/`sell` and `bump` return `errorDetails` for all their
requests (`order/orderOutcome.ts`, TEAL-1082 and TEAL-1108), the twin of
`sdk-rs/algos/exec/src/outcome.rs`, which the hosted `close` also uses: `notSent` only when every
request is proven not sent, `unknown` when any may be live. Change both together. All of them fail
when any request is `unknown`, and all but swarm when any was refused; the error names what was
accepted, what was not and what is unconfirmed, and `data.orderIds` keeps a swarm's accepted IDs.
`commandRouter` also emits an `unknown` failure as an `error` event, because a macro button reads
no reply.

`BaseCommand.error()` is for a refusal BEFORE anything was sent: it carries `notSent`, which
lets `retry` repeat the command. After sending began, return `failure()`, which keeps the
error's own outcome. The worker's reply to a `;` chain is the last step's, but it never reads
`notSent` once an earlier step went out, nor less than `unknown` after an `@` step.

## Side words and market aliases

Stop `buy`/`sell`, close `long`/`short`, and bump side selectors belong to
leading selector positions, case-insensitively. A trailing symbol such as `buy`
after a stop price resolves to its loaded market alias, without changing side
or falling back to the focused market. A modifier that also names a market
(e.g. trailing `reduce`) needs an explicit scope; otherwise order commands
refuse with `invalidInput` / `notSent`. Collision detection reads the market
catalog independently of ticker readiness; missing tickers cannot authorize
a write on the focused market. Use the full market symbol or the
command's supported leading-symbol form to disambiguate.

## Unknown position valuation

Position presence follows contracts, independent of valuation. Position cards,
position/margin tables and cross-account totals show `—` for unknown notional
and derived leverage/percentages. An incomplete scope poisons its total without
hiding a known opposite scope. `$totallongusd`, `$totalshortusd`, `$totallong`,
`$totalshort` and `$margin` refuse when their required notionals are unknown;
known zero and empty exposure sums remain zero.
