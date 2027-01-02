# CLAUDE.md — safe-cex/src/store

`FrameStore` is the account state implementation for LOCAL, COSIGNED and
DELEGATED. It reads SCXF through the pure-JS `@tealstreet/safe-cex-wasm/wire`
reader directly into Rust-generated `StoreData`. It imports no wasm engine.
Mobile is DELEGATED-only and uses this same reader/store on Hermes.

## State and subscriptions

`data` is the current generated snapshot; generated-field getters and cached
market/ticker ID and symbol indexes expose the same rows. State changes come
from frames, with no mutable update API, serialization transport, JSON round
trip, normalizer or per-frame deep clone.

`subscribe(listener)` observes a snapshot plus its section versions.
`subscribe(section, listener)` observes a typed value, version and snapshot.
`version(section)` advances only when the section's value changes. Equal
sections retain identity. Ticker deltas copy their array and changed rows;
other sections remain shared. Each changed row is copied once per frame, and
same-frame observations fill those unpublished copies in place: Hermes (mobile)
pays per allocation, and per-field spreads made ticker ingest twice as slow
(AGT-91). Reentrant notifications are delivered in order.
A failing listener does not prevent peers from running or trigger recovery.
ORDERS rows survive across frames (TEAL-388): an account re-sends its whole table on
any order change, so `OrderFrameReader` (wire `OrderRows`) keeps a row whose bytes and
text match the last table's, and reuses the text of a row whose numbers alone changed.
An unchanged table keeps its array. Equality is exact bytes, so rows, errors, proofs and
receipts are what a fresh read gives. **Order rows are shared across frames: replace them,
never write into them.** A caller that reorders the returned array gets a fresh copy on
the next read. `yarn bench:orders` measures it (`NODE_OPTIONS=--jitless` for Hermes).

Sparse `OPTION_TICKERS` rows carry `Ticker.option` on the ticker baseline.
A greeks-only update changes just the indexed row. A replacement ticker table
requires its own option rows.

`reset()` releases stream baselines and restores generated unloaded defaults.
Defaults never establish decoded readiness. Generated `updateIds` advance only
for actual order/position changes. Equal and empty stream sections retain IDs,
versions, row identities and UI subscription silence. Separate `observationIds`
track stream receipts, including complete empty censuses; ACCOUNT_READ and
recovery snapshots never advance those receipt counters.
`subscribeTickerReceipts` hears each delivery of a ticker named by `setTickerReceipts`, also without UI
notifications (`docs/plans/callers/ticker-interest.md`).
`subscribeAccountObservations` serves equal-census receipts to account logic
without UI subscription notifications; chaser loss confirmation uses that path.
Observation callbacks cannot suppress accepted UI updates: snapshots queue before
callbacks run, and callback failures propagate through the existing subscriber
diagnostic path after UI peers receive the queued changes. Reentrant updates
retain snapshot/version order.

## Source ownership

A Rust worker emits frames and exact native late-subscriber snapshots. There
is no worker `op: store`, serialized seed or derived state side channel.
Worker recovery creates a fresh native source; it does not ship reset objects.

A page mirror applies source frames once through `applyWorkerFrame`. Its
optional page write engine consumes those bytes for signing and write fences;
that engine's output cannot overwrite the source's account state. The page
engine keeps its own baseline: a frame whose books, candles or fills the UI
rejects (the UI still publishes its ORDERS) still feeds it, as do later deltas
while the UI waits for its snapshot. A delta a live page engine skips for want
of its own baseline returns false and asks again for a snapshot, so the host
never takes it as proven and stops re-asking. Withholding it showed Open Orders rows the
page engine refused to cancel (TEAL-290, TEALSTREET-NEXT-DZG). The mirror's own
frame-recovery snapshot also feeds the page engine. In the engine, a frame (snapshot
or delta) that fails one section still applies the rest (ORDERS above all) and then
refuses; a failed ORDERS, POSITIONS or BALANCE section clears its loaded bit, and a
failed MARKETS section still refuses the whole frame. A snapshot it cannot parse, or
whose MARKETS fails, unloads orders, positions and balance, keeping their rows and kept
lost-order copies. Page order cancels and amends
wait up to `PAGE_ORDERS_WAIT_MS` while the page engine's orders are unloaded, or once it
refused or skipped a delta carrying orders (or too malformed to tell), until its next
snapshot. A cancel then sends for the
engine to answer; an amend, which those rows would size, is refused `PAGE_ORDERS_LOADING`; symbol cancels (a nuke sends one per symbol) never wait. Public-only
mirrors accept source frames without constructing a page engine.

`bitgetAccountMode` reads the flags of the last VENUE_STATE section (TEAL-1090).
A delta carries that section only when it changed; a snapshot without it, or an
undetected flag, makes the mode unknown again. It is not `StoreData` and notifies
nobody: read it when sizing. Only ask it on a Bitget stream, since each venue
encodes its own bytes.
`secondPositions` is the same kind of read on an OKX or BloFin stream (`holdsSecondPositions`, TEAL-1317): open positions the list leaves out
because the listed one has their ID. Match them by `id`: in one-way mode they can be on the other side. Show them beside that row; never call it protected.
An older server writes nothing, so the rows are empty though there may be one, and a list that is incomplete or out of date may miss one: where a second position matters, ask `secondPositionsKnown` too.

Derived sections replace socketHealth, activeChasers, activeTWAPs, ordersRisk,
displayedPositions, displayedMargin and balance.info. Absence preserves state;
explicit empty values clear it. A connection that sent `scxfSectionDeltas: 2`
receives them as revision-2 patches (TEAL-406): FrameStore reads every section
through one `NativeSectionState`, resets it on each snapshot and on `reset()`, and
reads managed orders even when markets failed so the chain stays whole. Unchanged
rows keep their identity. A patch it cannot apply rejects the frame like any
section error, and recovery asks for a snapshot. Unknown displayed-margin values remain null.
Native subscription diagnostics retain their existing table protocol. Section 33 joins Rust-authored managed-order ownership by exact order ID; TypeScript only copies those facts and clears previous tags on empty replacement.

## Orders read covers

`ordersReadCover(symbol)` estimates when a source orders read was sent (AGT-426).
It reads SCXF `ORDERS_READ` (section 23, docs/plans/RUST_FRAME_FED_READ_COVER.md §4.2):
the send time of the source's last orders read that spoke for `symbol` (the newer of its
own and the account's; `''` is the account alone), on this realm's `Date.now()`. Covers
commit only with the ORDERS rows beside them; ORDERS or a snapshot without the section, or
`reset()`, clears them, so undefined means "unproven", never "no orders". Section 23 is read
leniently: a malformed or unknown revision withholds covers and never fails the frame.
The source clock offset is the largest recent `frame.time - Date.now()`. A read sent at
2,999 ms with 100 ms transit can project to 3,099 ms and appear to follow an ask at 3,000 ms.

For causal absence checks, call `exchange.requestOrdersRead([symbol])` after the ask and
keep its returned token. Check after the frame ingestion call returns; synchronous
store listeners run before causal proof becomes visible. Wait for `store.hasOrdersReadCover(symbol, token)` and inspect
`store.orders` in the same tick. Use an empty string to check account-wide coverage.
On a transport sequence gap or baseline loss, call `store.invalidateOrdersReadProof()`
before dropping frames. A fresh snapshot re-establishes eligibility. A throwing observer
leaves proof intact when the frame commits. Missing coverage means the result is unknown.
Phemex accepts symbol-scoped token requests and rejects account-wide token requests.
Both worker and hosted sources receive
the token through `refreshAccountOrders` and echo it beside committed ORDERS in SCXF
section 36. A frame can carry several section 36 covers. `Frame.ordersReadTokens()`
returns them newest first and `Frame.ordersReadToken()` returns the first.
A token covers only the requested scope, even when an account census supplies the
evidence. The source retains recent tokens independently across page namespaces and refuses
new tokens when its retention limit is reached.

## Baselines and recovery

`ingest(frame, { snapshot, seq })` accepts optional transport sequence metadata.
A gap refuses deltas until a snapshot establishes a new sequence domain.
Snapshots reset book baselines and decoded readiness. Authoritative replacement
position tables remove omitted rows, including every row on an empty table.
No closed exposure is manufactured. Native POSITIONS projects the generated
`positionSettings` cache by exact position ID, retaining confirmed settings
after closure and recovery snapshots; native SETTINGS updates retained rails. Explicit reset clears this cache. Row update counters remain monotonic across both snapshots and reset.

STATUS loaded bits cannot prove that a section decoded. Accepted empty tables
count as evidence. A rejected section revokes only its evidence; bad market
identity revokes indexed evidence and retains the last accepted catalogue.
Independent balance, diagnostic and derived sections still apply. Stage market
identity before committing a table; explicit execution identity remains usable
while catalogue repair is pending.

Book and candle failures retain symbol/interval recovery scopes. A rejected
book batch invalidates baselines until fresh full books arrive. Full books
replace both sides, including an empty reset. Deltas upsert absolute amounts
and delete amount-zero levels; finite zero prices remain valid. Consumers get
sorted, cumulative levels without mutating previously published books. Numeric
baselines are copied off source buffers before transfer. Delta baselines are
sorted nonzero levels, merged per section rather than copied and re-sorted; a
later row for the same price in one section wins, as with the Map it replaced.
Reset discards cached frame ingestion as well as numeric baselines, allowing a
snapshot to be reused.

**Every level carries its size three ways (TEAL-1400).** `amount` (and its running `total`) is what the exchange sent,
contracts on many markets, and stays that: baselines, the shared public feed and saved scripts depend on it.
`amountBase` (coins) and `amountQuote` (quote currency) are for showing and comparing; never multiply by
`contractSize` again. Code that copies or rebuilds levels keeps all three. They are unrounded, and they come from the
market row of the same frame, or of the last one that had markets. A book that did not come through a frame (a
queried one, a server's JSON one) is sized by `withBookSizes` in `utils/bookSizes.ts`. This runs on every book update:
measure a change to it with `yarn bench:books`, also under `NODE_OPTIONS=--jitless`.

Apply errors request bounded native snapshots. Snapshots contain no executions,
so valid original FILLS must be delivered once. FrameStore exposes book,
candle and fill readers; BaseExchange owns worker subscription dispatch and
bounded RPC recovery. Failing listeners are separate from protocol errors.
Before a recovery RPC reply reaches either FrameStore or the page engine, its
source write time must not precede the newest frame seen by either consumer,
including partially rejected frames. An older reply leaves both untouched and
re-requests through the existing bounded backoff: newer orders alone cannot
prove that every failed section recovered. Equal-time snapshots remain eligible.

## Native quantities and identity

The venue adapter and native frame writer own published SDK quantity units.
COIN-M orders carry native contract counts while positions carry base quantity.
Binance COIN-M's fixed USD contract multiplier remains in native sizing extras.
For Bybit/Bitget inverse, position notional is the native quote-contract size,
published separately as `extra.contractsNative`. Binance COIN-M computes native
position counts by dividing quote notional by market contractSize in Rust.
Copier closes consume native size, rather than rounded base contracts.

MEXC, BloFin, KuCoin futures, Coinbase and OKX preserve native placement-unit
order extras. Exact `remainingNative`, `filledInPlacementUnits`,
`remainingNotional` and `conditionalOrderPrice` values pass through unchanged.
The JS reader does not reconstruct missing quantities from rounded base sizes.
Reported zero remains distinct from the packed absent-value NaN sentinel.
Position notional decodes that sentinel to the generated nullable `null`;
finite values, including zero, pass through exactly, and infinities reject.
Order rejection and bracket trigger metadata remain beside these quantities.

OKX contract-count placement amounts remain separate from base fills and
remaining quantities. Inverse remaining notional uses counts times quote
contract value. Native position counts use base contracts/ctVal for linear
and quote notional/ctVal for inverse products. OKX already normalizes inverse
PnL to USD; do not relabel it as coin-native PnL.

Position revision 2 requires exact native position ID and symbol references,
so Cross/Isolated rows and hedge legs remain distinct. Native-contract presence
bits require finite values; invalid present values cannot select a fallback.
Unknown liquidation price remains null. Native display leverage and PnL are
finite, and the decoder validates the contract without repairing numbers.

SETTINGS retains independent buy/sell leverage rails and exact symbols.
Its replacement table is authoritative, including query results and snapshots.
Unusable/nonfinite/nonpositive cached rails remain unknown to writer preflight.

FILLS revision 2 requires the native-computed event ID and symbol. Attribution
keeps orderId separately. Optional fee/PnL NaN means absent; reported zero stays
reported. Legacy execution frames missing native identity are refused.

## Public metadata and observations

Market decoding preserves prettySymbol, quantity flags, derivative terms,
prediction metadata, underlying tokens and instrument classifications using
the generated Market contract. Native numeric zero remains published; optional
infinity is invalid. Exact position IDs scope Greeks to their current rows.

Ticker tables retain orphan symbol/ID references without manufacturing markets.
Packed delta indexes stay aligned with that table. Midpoint omission preserves
an existing value, a numeric value replaces it and explicit packed absence
clears it. TICKER_OBSERVATIONS retains independent last/mark/index receipt times;
processing or snapshot receipt does not make a cached quote fresh.

TICKER_REFERENCES (section 40) is for a frame-fed engine only, so FrameStore skips it.
That engine dates a price by the change it receives, and refuses to edit a stop against a
price older than five seconds. The section tells it, at most once a second and only for
symbols with an order or a position, that the venue sent the same price again and how long
ago. A shared price feed is not the venue: its repeats never count. It rides ordinary frames; a stopped stream sends none, so its price still turns stale.

Balance frames merge published fields while retaining omitted coins,
currencies and info. Explicit empty maps replace them; native balance.info null
clears it. No TS repair fabricates missing balance dictionaries.

Subscription diagnostics section 25 replaces native-owned groups on snapshots
and patches named topics on periodic updates. Shared-provider groups remain
independent. Shared public-provider section 34 is republished by the receiving native engine, including late snapshots; section 35 carries native HTTP requestStats counters. Row groups are public/business/futures/private; never-received
timestamps stay zero and a retired subscription has zero callbacks.

## Verification

Use package-local `yarn typecheck` and scoped vitest paths. The typecheck includes
Rust-generated shape/parity tests and the actual FrameStore dependency graph
under NX strict language options. Native-unit, nullability, transfer, sequence,
structural-sharing and recovery fixtures must exercise the real wire reader.
Test producers may encode generated DTOs as SCXF; they must not recreate a
mutable store API or bypass native decoding with object patches.

The wire reader reuses short decoded text across frames only on an exact byte match
(TEAL-391). After changing it, run `yarn --cwd sdk-rs/hosts/wasm test-wire`: its
equivalence test diffs every decode and error against the frozen pre-change reader,
`wire-reference.fixture.mjs`. `bench-wire` times both readers on the torture
harness's 200-order account stream; Hermes, not Node, is the number that matters.
