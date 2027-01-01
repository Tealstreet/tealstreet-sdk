# safe-cex Rust engine

Protective-amend guards that end before a mutation carry the closed cause
`PROTECTIVE_AMEND_REFUSED` with `notSent`. This includes a changed original,
missing protected side, crossed trigger or stale reference (TEALSTREET-NEXT-EQT,
EQQ, EYP, EZN), an OKX stop that changed while its native parameters were read
(FAH), a Bybit Partial stop no longer open when its edit is planned (FAV), and
Hyperliquid's refusal of linked TP/SL edits it cannot carry (DZG). The cause survives worker command classification and diagnostic
tags; a typed `order.rejected` notice is a warning. Command completion and journal
projection drop it for any other outcome, protection loss/restoration, partial
counts/IDs or any element that was not `notSent`, so those failures keep their existing severity.
Hosts should show an eligible refusal as a warning and leave the command terminal;
the cause grants no retry or permission to bypass a guard.

One exchange engine for the browser worker and Cloudflare Workers
(WebAssembly) and for servers (native). The design, the gates and the banned
patterns are in [`docs/plans/RUST_REWRITE.md`](../docs/plans/RUST_REWRITE.md).

The WASM host declarations import shared native capability types from
`hosts/wasm/js/capabilities.d.mts`. The wire reader re-exports those same types.
Keep the host's declaration graph independent of the wire reader's SDK store
projections so standalone Workers consumers do not inherit browser SDK sources.
`hosts/wasm/js/write-plan-contract.test.mjs` checks that boundary with strict
NodeNext declarations and no skipped library checks.

Completed market and ticker snapshots release unused parser growth capacity
before the store builds lookup tables and native UI frames. Live recovery can
still append an omitted ticker. Keeping the unused catalogue slots through frame
projection raises the WASM memory high-water mark, which cannot shrink afterward.

Lost-order cancel routing keeps the latest 64 dropped open rows for one day.
An account reset keeps its previous open rows separately until a valid `ORDERS`
section confirms which were dropped. These candidates cannot evict confirmed
lost copies, even across unreadable snapshots. Candidate storage is bounded by
the largest reset batch still pending, and all copies expire after one day.
Capacity eviction leaves one timestamp for the same retention window, so venues
can refuse a cancel that could also cancel an evicted, now-hidden sibling.

Venue-reported positive position leverage is authoritative. Market settings,
including successful settings writes, only fill unknown position leverage;
they cannot confirm a new leverage for an existing position. Fills retain each
hedged side's leverage and the selected margin-mode boundary.

Position population proof and the venue rejection audit are documented in
[`POSITION_COMPLETENESS.md`](POSITION_COMPLETENESS.md). Consumers must require
`loaded.positionsComplete` before interpreting an empty table as flat.

`positionsCompleteExcept`, beside `loaded` (section 39 `POSITIONS_COMPLETE_EXCEPT`, sent after
STATUS), names the only symbols a list that is otherwise whole can't show: positions on markets
the SDK doesn't list, by the symbol or id they would be listed under (TEAL-1258).
`positionsComplete` stays unset beside it, so a reader that knows only that flag proves nothing,
as before.

- A listed symbol with no row is flat when the list is current (`positionsStale` clear) and either
  `positionsComplete` is set, or the names are present and neither its symbol nor its market id is
  among them (`Store::positions_complete_for`). A named symbol, and any symbol the SDK doesn't
  list, proves nothing.
- Absent beside an unset `positionsComplete` means nothing is proven: a row nobody could read well
  enough to name, a row of a listed market that couldn't be read, a read that didn't hold, more
  than 64 names, or an older source.
- A venue passes what it couldn't show to `reconcile_positions_except`: the symbol or id the store
  would list the market under, only where its own market lookup found nothing, and `""` for any
  other row it couldn't map (`RowAdmission::reject_in` keeps both). It answers `readPositions` after
  such a list with `FreshPositions::unmapped`; `failed` would take the names away again.
- A market listed later ends the exception until the next list, since its row can be shown now. A
  list whose read was sent before the listing can't name anything either: the store refuses the
  names, so its list is plainly incomplete. OKX and GRVT then list again themselves
  (`Store::positions_outlisted`); the others poll.

`loaded.ordersStale` (STATUS loaded bit 6) means a socket that carries account
orders closed or reopened, and the account has not been listed whole since.
`loaded.orders` stays true and the last rows stay visible, so reads and cancels
keep working. A writer that acts on a missing order, as automatic stop loss does,
must wait for it to clear, with a limit: some venues list orders again slowly, or
not at all after a failed read. An older source never sends the bit.

- `set_orders` and `commit_orders_snapshot` end a gap, so call them only with the
  whole account's orders. For one part, or rows kept after a failed or discarded
  read, use `set_orders_part` / `commit_orders_snapshot_part`.
- `commit_orders_read` ends a gap once every key of its account scope was read by
  requests sent after it, with no market refused and no row unreadable.
  `set_orders_loaded` never does.
- A Business socket counts only where `Venue::business_carries_orders` says so
  (OKX stop orders).
- On venues without `commit_orders_read`, a list asked for before the reopen and
  answered after it still ends the gap. So does a list with an unreadable row, on
  most of them: a clear flag does not prove that an order nobody could read is absent.
- A list read while the socket is still down clears the flag until the socket
  reopens.

A working order the SDK can't read, on a venue that says so (OKX, Phemex), stales only its own
symbol (TEAL-992). `loaded.ordersStale` is still set, exactly as for a gap, and
the store's `ordersStaleSymbols`, beside `loaded` (section 42 `ORDERS_STALE_SYMBOLS`, sent after STATUS) names the only
symbols it is about. Absent beside a set flag means the whole account: a gap, a failed read, an
unreadable order on no known market, or an older source.

- Every other symbol's rows are current. A named symbol's rows prove nothing, neither that an
  order rests nor that it is gone, so keep counting its known risk and place nothing on it.
- A reader that knows only `ordersStale` keeps pausing the whole account, which is safe.
- A venue narrows with `Cx::hold_order_coverage_on` / `hold_order_coverage_only_on`; any
  `hold_order_coverage` or socket gap widens it to the account again.

`loaded.positionsStale` (STATUS loaded bit 7, TEAL-1099) says the same of positions: the
Private socket closed or reopened, and the account's positions have not been listed since.
The last rows stay visible, and `positionsComplete` keeps what the last list proved, so
neither flag stands in for the other. An older source never sends the bit.

- `reconcile_positions` ends the gap, true or false: the list was read, whatever rows it
  could not map. `set_positions` and row updates never do. A venue that commits a whole
  list must call it, or the flag stays set.
- Only a list asked for at or after the gap counts, or one a stream sent. A list built from
  several reads is as old as the oldest that landed since that part's last list, before the
  gap or after it, so any older read can keep the flag for one more list.
- A venue that lists the account in parts calls `reconcile_positions_part`; every part must
  be listed since the gap (Hyperliquid dexes, Phemex currencies, Bybit categories). A part
  whose read keeps failing keeps the whole list marked out of date, on purpose.
- A venue must list positions again while the flag is set. OKX and GRVT ask 5 s later,
  Binance through its 10 s repair throttle, and Bybit and Bitget on their account poll.
- A private spot account holds no positions: `set_no_positions` keeps the flag off.
- A read sent after the socket opens but before its position topic is confirmed clears the
  flag early. The first private open after a start counts as a reopen.

## Crates

### Hosted account stop diagnostics

The hosted server's `op:error` keeps `data[0]` as `"account stopped"` and adds
`data[1].reason`: `resume-expired`, `removed`, `replaced`, `crashed` or `unknown`.
The actor's first recorded disposal owns the reason, so later cleanup cannot
relabel it. Resume grace expiry records `resume-expired`; page removal/orphaning
and explicit DELEGATED release record `removed`; settings/public-data rebuilds and concurrent replacement
record `replaced`; repeated signer failures and unexpected actor termination
record `crashed`. An absent or unclassified cause records `unknown`.

A planned drain still uses the existing `moving` envelope only when both the
actor's first cause and the active user/box drain prove that move. Other errors
keep their original envelope. Reasons are diagnostic only: the 60-second resume
window, ownership, signing and teardown behavior are unchanged. Consumers must
keep unknown or absent reasons observable as errors.

### Host ownership observation and teardown

`EngineHost.algosRunning` is a nonterminal ownership observation: a retired or
unavailable owner returns false without failing the engine, freeing resources,
settling commands or emitting `onDead`. Normal account teardown can therefore
observe status and dispose once, without manufacturing an engine death. Retired
cleanup sends no algo cancellation; already-dispatched writes keep their unknown
outcome and identity when normal disposal settles them.

Real algo operations, nuke/stop-all, timer execution, commands and I/O still use
the strict owner guard. A retired or throwing owner prevents execution and fails
the host. Native data reads retain their execution fence; observing status is
not permission to resume work or rebind an old host.

Local worker TWAP restore ownership is optional for compatibility with existing
JS hosts. `EngineHost.algoStart(accountName, twapOwner?)` accepts a trusted
`{ ownerId: string, generation: number }` snapshot (nonempty owner and a safe,
nonnegative integer generation). It calls the additive WASM entry point
`algoStartOwned(accountName, twapOwnerJson, now, wall)`; the JSON contains exactly
`ownerId` and `generation`. Existing three-argument WASM `algoStart` remains
unchanged and retains the prior account-name-only restore behavior when the
owner parameter is absent. This compatibility exception is interim; explicit
null/invalid ownership never selects it. Bound restores require both original
persisted tags; untagged saved rows do not resume.

The native server initially binds TWAPs to the verified registry identity digest when present,
otherwise the authenticated user, with a generation derived from that binding.
Same-owner reconnects, resumes and signing handovers keep the current generation,
so the approved 60-second COSIGNED resume
window keeps running TWAPs. Fresh bindings for the same authenticated identity
use the same initial generation across account rebuilds, restarts and box moves.
An in-place authenticated owner change advances the binding's generation and
drops the old owner's pending slices, even when returning to an earlier owner;
a retired generation is never reinstated on that binding.
Bound restores refuse pre-release-8 untagged rows with a visible error; see the
[TWAP ownership contract](algos/twap/README.md) for the exact messages.

| Crate             | Purpose                                                                                                |
| ----------------- | ------------------------------------------------------------------------------------------------------ |
| `safe-cex-crypto` | Signing primitives: HMAC, Ed25519, P-256, EIP-712, Starknet SNIP-12, Lighter Poseidon2/Schnorr, zkLink |

EIP-712 venues encode their fixed domain and message words locally. Shared crypto
combines their hashes with the EIP-191 `0x1901` prefix and signs the digest; the
dynamic ABI parser is used only by independent tests.

## Position unrealized PnL (TEAL-146)

Public `Position.unrealizedPnl` is USD-valued on inverse markets. The engine's
output boundary converts settle-coin PnL at a finite positive ticker mark and
preserves the coin amount in `extra.unrealizedPnlNative`. Before that mark is
available it retains the snapshot's `abs(notional) / abs(contracts)` valuation;
if neither valuation is usable, the existing numeric display default is zero.
Zero native PnL needs no price. A last trade or entry price never overrides a
valid mark. Changes to that market's mark republish position output even if
the private position row has not changed.

| SDK product                                                                                           | Venue PnL field and unit                                  | Conversion owner                                                                                  |
| ----------------------------------------------------------------------------------------------------- | --------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| Bybit inverse perpetuals and dated futures (`bybitinverse`, plus `bybit` with `enableInverseMarkets`) | `unrealisedPnl`, settle coin                              | Engine output; internal positions and balance calculations retain native inputs                   |
| Binance COIN-M perpetuals and delivery futures (`binanceinverse`, `Variant::CoinM`)                   | REST `unRealizedProfit`, private stream `up`, margin coin | Engine output                                                                                     |
| Bitget Classic COIN-FUTURES (`bitgetinverse`)                                                         | `unrealizedPL`, margin coin                               | Engine output; inverse UTA remains unsupported                                                    |
| OKX inverse swaps and supported EEA X-Perps (`okx`, `okxdemo`, `okxeu`, `okxeudemo`)                  | `upl`, settlement currency                                | OKX's mapper already converts base-coin `upl` at mark; engine output passes its USD value through |

The other current discovery paths do not expose inverse positions: Kraken lists
only `PF_` products (excluding `PI_`/`FI_` inverse contracts); KuCoin selects
USDT-settled, non-expiring futures; Phemex selects USDT/USDC `PerpetualV2`.
Binance PM uses the USD-M catalogue. Other venue mappers do not set inverse
market metadata. These exclusions do not claim those exchanges lack inverse
products.

`Store::public_positions`, binary position frames, host display projections and
algo snapshots share this output policy. Frame-fed consumers already receive
USD PnL and republish it unchanged, even with a local catalogue and a different
mark. Do not multiply the public field by a price again. OKX's converted PnL
must not be labeled as a native coin amount.

NX's `UnrealizedPnlColumn` already reads the public USD field directly and uses
the native extra only for its coin tooltip. No NX consumer conversion is needed.
The mobile inverse-placeholder removal remains a consumer follow-up after its
SDK/host version includes this contract.

The historical `parity/MANIFEST-SPEC.md` was removed with the old JS-emulating
port in `e3c58fb1eb`. Its representation and deliberate-divergence decisions
do not require a second currency field here: AGT-391 already established this
USD/native pair. The retained TS references mirror the mark-first policy.

## Position and order places (TEAL-1263)

A position or open order keeps its place in the store's list while it is listed, whatever
order a venue, a fill handler or a frame lists it in; new rows go last. `Store::set_positions`,
`set_orders`, `commit_orders_read` and frame ingest (across `reset_account` too) enforce it, so
venues may rebuild a list in any order. A row that left the list and returns is new, and so is
an order whose id changed. A restarted host has no earlier places and starts from the venue's order.

## Commands

From `sdk-rs/`, with the toolchain pinned by `rust-toolchain.toml`:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets
cargo test --locked --workspace
cargo build --locked --workspace --target wasm32-unknown-unknown
./scripts/check-bans.sh
```

CI runs all of these (`.github/workflows/rust.yml`).

## WebSocket control and mutation frames

`Cx::send` and `Cx::send_signed` consume `ControlFrame`. Venue encoding helpers
declare subscriptions (including unsubscriptions and subscription snapshots),
session authentication or heartbeats with `ControlFrame::subscription`,
`ControlFrame::authentication` or `ControlFrame::heartbeat`. These declarations
are protocol contracts: neither the engine nor the host infers authority from
JSON method strings. Signed control recipes must preserve the declared purpose.
Raw text and `WebSocketWrite` cannot enter either control-send API.

Order and setting mutations use `Cx::websocket_write` with a live command
Mutation Context, followed by `Cx::send_websocket_write`. The host must enable
the typed write handoff and consume its single-use binding through
`Engine::claim_websocket_write` immediately before the physical send. The shared
write lifecycle reports transport-neutral timeout and unproven-outcome errors.

## Stops with a limit price (TEAL-1178)

A standalone `stop_market` or `take_profit_market` order fires at `triggerPrice` and runs at
market when `price` agrees with it or is absent. When the two differ it is a stop-limit:
fire at `triggerPrice`, rest at `price`. An adapter that reads only one of them places a
different order than the one asked for, so the engine refuses a two-price stop `NotSent`
before any venue sees it (`PlaceOrderOpts::settle_trigger`) unless the venue declares
`Venue::places_stop_limits` and formats `PlaceOrderOpts::stop_limit_price`. OKX, Phemex
perpetuals and Bitget futures do. They need a size (a whole-position stop runs at market only,
OKX 51330) and good-till-cancelled.

### Entries with a trigger price (TEAL-1194)

The same rule covers a `limit` or `market` order with a non-zero `triggerPrice`: it waits for the
trigger, then goes out at its limit or at market. Adapters that never read the trigger there put
the order straight on the book. `Venue::trigger_entries` says what a venue does instead:

| Venue                                     | Result                                                                                          |
| ----------------------------------------- | ----------------------------------------------------------------------------------------------- |
| Bybit, Binance USD-M and Portfolio Margin | sent as `conditional`, keeps `reduceOnly` and `timeInForce`                                     |
| BloFin                                    | sent as `conditional`, keeps `reduceOnly`; good-till-cancelled only                             |
| Paradex                                   | sent as `conditional`, limit only, keeps `timeInForce`; `reduceOnly` refused                    |
| OKX                                       | sent as `conditional`, good-till-cancelled only; `reduceOnly` in hedge mode, refused in one-way |
| WEEX                                      | sent as `conditional`, good-till-cancelled only; `reduceOnly` refused                           |
| Backpack                                  | sent as typed: its limit and market orders take a trigger                                       |
| Every other venue                         | refused `NotSent`                                                                               |

An order marked `close` only ever reduces a position: outside Spot the engine also marks it
`reduceOnly` before the venue sees it (TEAL-1370). A venue whose builder fee rules spare reducing
orders (Hyperliquid) therefore counts a close as one too.

`close` with a trigger is refused everywhere the order would become a `conditional`. A flag the
venue's trigger order cannot carry is refused, never dropped. A typed `conditional` with
`reduceOnly` is refused by the same rule where the table says so: OKX used to drop the flag,
and the order could open a position.

## Journal-only Unknown telemetry

Sometimes only the write journal makes a command Unknown: a released, answered
write is refused with a granted resend, and that resend is never released. In
that case the engine reports exactly one `order.outcome_unknown` event. It names
the released write's request and HTTP status, and uses the venue's
`unknown_outcome_telemetry` projection, or a closed default (`command`,
`outcome`, `request`, `status`). It is published at `drain_actions` only for a
terminal Unknown.

The journal can also project Unknown over a terminal the venue failed without
`Outcome::Unknown`: an accepted ID over the retained-ID field budget, an
unproven row, or inherited uncertainty. That report names the latest released
write and its status, if one was answered. It is published only for a venue with
its own `unknown_outcome_telemetry` projection. If the venue emitted its own `order.outcome_unknown` for that
command, the engine adds nothing. Attribution uses the event's `command` field
(a number, or a decimal suffix such as `asterdex.7`), or otherwise the delivery's
command. Engine-owned sources (transport loss, unproven replies) are recorded
with or without a hook, so the journal never names a write in their place. They
are still published only through a venue hook.

## Bybit ticker reference freshness

Bybit derivatives omit unchanged fields from ticker deltas. Only references
established by the current socket's snapshot lineage, still matching the store,
are confirmed by that symbol's subsequent deltas. Reconnects, malformed or
untyped ticker frames, and explicitly unknown references retire that proof.
REST seeds and other symbols' traffic cannot supply it. The protective-amend
freshness limit remains five seconds without confirmation; unknown prices stay
unknown. Spot, options and Hyro retain their existing snapshot/observation rules.

## Algo store reads

Algos read their own copy of an account's store. After each batch of frames the host reads
only what changed since that copy's last read (`AlgoStore::engine_read`): the ticker rows
that moved, and the markets with their order minimums only when the catalogue changed. A
replaced ticker table is read whole. Every Store change to a ticker or market must
therefore advance its revision, and `Venue::order_minimum` may read venue state only if
that state changes together with `set_markets`, or the venue calls
`Store::order_minimums_changed` (Bybit's refresh, which skips unchanged rows). Orders,
positions and balances are still read whole. So is the list of symbols whose price may be
old (`Venue::stale_tickers`, TEAL-943): a price grows old without a write, so an unchanged
row is never proof of a fresh one. `cargo run --release -p safe-cex-algos --example projection_profile` times it.

## Order book sizes (TEAL-1400)

A book level's `amount`, live or from `fetchOrderBook`, is the size the venue sent. It is in contracts
wherever `Market.contractSize` is not 1, on linear and inverse markets alike, in dollars on Bybit inverse, which
has no contract size, and in coins elsewhere and on Spot. An adapter must not multiply it by the contract size or
the lot step. The frame carries that size alone. The TypeScript frame reader (`packages/safe-cex/src/store/bookFrames.ts`)
adds the coin size as `amountBase` and the quote-currency size as `amountQuote` to every level; read those instead of
converting `amount` again. A Rust reader that wants coins multiplies by `contractSize`, and on an inverse market also
divides by the price. OKX, MEXC, Bitrue and Kraken futures used to scale first, so readers scaled twice. Tickers, candles, fills
and positions keep their own units.

The `amount` you place or change an order with uses that same unit. The `amount` of an order you read back is in
coins on OKX, MEXC, KuCoin futures, BloFin and Coinbase US futures. That a Rust reader still converts a book itself is
a gap to close, not an exception to copy. No contract count may reach a person or a script,
though some still do: see "RULE — sizes are coins or dollars, never contracts" in `packages/safe-cex/CLAUDE.md` for the rule and what
every new venue must prove.

## Ticker reference seen-times across table replacement

`Store::reference_seen_at` dates a symbol's last, mark and index price on the
engine host clock; protective-edit freshness gates read it. `Store::set_tickers`
replaces the table but keeps a surviving symbol's seen and observed times for each
of those prices whose value is bitwise unchanged (AGT-55). Market rediscovery
carries existing rows, so re-dating them passed a stale mark as fresh. New symbols
and changed values are stamped now. A REST refresh that returns an identical
price is therefore not a new observation; a venue that genuinely re-read it
reports that with `observe_ticker_fields`.

## Browser request-failure diagnostics

The JS host emits `http.request_failed` at Debug for failed managed HTTP work,
including engine deadline refusals during preparation or after release. The native
notice carries only its exact opaque request ID; the JS host joins the original
resource before cancellation, without inferring a timeout from elapsed time.
Facts contain only a closed HTTP method, phase, failure kind and a path template:
fixed API vocabulary survives, all other segments become `:segment`, at most eight
segments plus `:more`. Origins, queries, fragments, bodies and headers are excluded.
The SDK adds the actual venue; consumers may retain a bounded recent breadcrumb.
These diagnostics neither retry requests nor add a second user-facing error.
The same event carries closed preparation-stage and route-kind labels, an encoded
standard/tunnel error class (`syntax_error` denotes SyntaxError), and prepare versus
budget-wait durations capped at one hour. The routing adapter reports actual await
stages; missing provider observations stay unknown. Wire time is excluded. No raw
error name, input, account identity, credential or URL enters these fields.

Post-release JS HTTP failures retain a closed cause label in the existing engine
error string (timeout, disconnect, direct-fetch, response-decode, aborted, disposed,
tunnel or unknown). Raw errors, configs, URLs and nested causes never cross that
boundary; group failures are classified only after every physical handoff.
This diagnostic summary does not alter native error kind, retry or owner policy.

Hyperliquid `/info` quota admission tags a proven pre-send deadline refusal with
closed cause `info_admission` and fixed title `HTTP admission deadline expired`.
It retains Timeout/NotSent and the original deadline, budget, retry and delivery.
Generic relay readiness failures and errors after handoff keep their existing paths;
`phase=preparing` alone does not prove an admission failure. The host copies only
allowlisted `info_*` admission facts (bounded counts and milliseconds, closed class,
stage and storage labels) from the refusal into its `http.request_failed` fields.

## Startup discovery deadlines

Before both markets and tickers load, credential-free Background Reads using the
standard 20 s policy receive a 90 s total deadline: 60 s for discovery plus a
30 s transport-readiness allowance. The host caps readiness within that original
deadline; it never resets the clock after readiness. Credentialed reads, caller
commands, writes, explicit venue timeouts and reads after discovery keep their
existing bounds.

## HTTP request classes

The TS HOW package's `requestBudget.ts` defines the parity reference: catalogue
reads have 60 s, history pages 30 s, and order reads, writes and other reads 20 s.
Engine history queries (fills, order history and income) use 30 s. Candles,
public trades, live account/order reads and mutations use 20 s. Background
catalogue/metadata reads alone use discovery: markets, instruments, contracts,
symbol/asset/product catalogues and closed catalogue RPC kinds. Discovery keeps
60 s, or the existing 90 s startup discovery/readiness allowance.

Background issuance reserves a bounded catalogue ceiling while the semantic
request is not yet available. The shared managed-HTTP boundary resolves the
request and caps its physical deadline from the original Context issuance time.
Depth/order books, tickers/market summaries, trades, candle polls, funding/mark
prices and unknown public read kinds use 20 s on every family. Catalogue matching
uses closed path components/RPC discriminators, never query parameter values.
Explicit nonstandard venue bounds and shorter Plan/caller caps still win.
Re-preparation and retry cannot restart the original class deadline.

Native hosts query `http_request_class` only for an exact pending preparation.
Browser preparation actions carry a compact `u8` class outside signed packet
bytes (discovery 0, orderRead 1, orderWrite 2, history 3, read 4). The JS host
maps that code to a closed label and formats timeout diagnostics. Native-only
class names, legacy path classification and diagnostic formatting are excluded
from wasm; engine issuance retains numeric bounded deadlines. TS conservatively
labels non-GET methods `orderWrite` regardless of hints while honoring the
explicit remaining engine deadline. Labels grant no send or retry authority.
Timeouts name class, budget and elapsed milliseconds, including host diagnostics
when engine expiry wins the timer race. A read's expiry also gives the venue's
`request.failed` report `kind=timeout` when the venue attached none, so hosts
handle it as a transient read failure instead of an unclassified error; write
expiries stay unclassified and visible. Note `class=orderRead` covers every
credentialed background read and command reads such as candles, not only open
orders. HOW readiness remains capped at 30 s
inside the same original deadline. Legacy GET paths use exact catalogue/history/
order components; unknown paths use the 20 s read default and non-GET requests
conservatively use the short write default. Explicit transport deadlines win.
No server, retry, outcome-unknown or socket-silence policy changes are needed.

## Order spacing

An exchange with no batch call takes a scaled order one request per leg. `Venue::order_limit` states
its documented limit as one number and `engine/src/order_pace.rs` does the rest for every placement of
two or more orders (TEAL-1219): `OrderLimit::per(orders, window_ms)` sends 12% at once and the rest at
60% of the rate, `OrderLimit::counter(limit, per_second)` fits an exchange that counts orders up and
drains the count. Single orders, amends, cancels and reads never wait, but one order split into more
than three requests does from the fourth on (TEAL-1227). A placement of market orders only goes ahead
of every resting one: it may use 12% more at once, and the resting ones wait until that is paid back,
so closing positions never waits behind a scaled order. The wait comes before signing,
so a held order is not signed early. A venue that sends through `Cx::request` asks `Cx::order_turn`
itself (Orderly, Kraken Spot) and gets the timer to wait for. Do not add a second pace inside a venue, and do not read the account
after each leg: read once, after the last. `test_support::ladder` drives a long placement in tests;
`prepared_actions` does not space orders. The TS reference's copy is `reference/ladderPace.ts`.

A cancel of a whole symbol or account ends the spaced placements it covers: the engine marks them
stopped, holds the cancel until the leg in flight is answered, then runs it, so it covers that leg
too. With none in flight it runs at once: a leg waiting for its turn is woken to end
(`wake_order_turns`), and a placement that has sent nothing is not waited for. Unsent legs are never sent ("Placed N of M orders. K weren’t sent because …").
A placement of market orders only runs on, and so does one order with its stop and target, up to its
third request. A placement past
its caller's deadline stops the same way. Managed legs are refused at `prepare_http_signing`; a venue
that asks `Cx::order_turn` gets `OrderTurn::Stop`. A venue that runs one job at a time (Kraken Spot,
Orderly, Derive, Bitrue) must also let every other command run between two legs (`Cx::is_ladder`),
end the ladder when one of its orders is cancelled by id (`Cx::stop_ladder`), and refuse a queued job
whose `Cx::command_deadline` has passed. `test_support::interrupted` drives all of this in tests.

A venue that needs no spacing but sends a placement in several requests (Lighter) declares
`OrderLimit::UNSPACED`: a cancel of everything then ends it in the same way, unless it only closes.

A command whose plan is reserved whole (Backpack, Binance, ApeX with room for one resend each) holds
at most `MAX_PLANNED_ORDERS`; past it `too_many_orders` refuses the whole command `NotSent`.

## Host entropy

Core construction is explicit: `Engine::new(venue, Some(entropy))` returns a
`Result`, and `None` is a typed `InvalidInput` error before startup. Registry
`build` takes the same provider argument. Native production callers use
`safe_cex_native::production_entropy()`; the frame server supplies it automatically.
Replay hosts can replace identity using `Host::with_entropy` before startup.

WASM construction binds WebCrypto without new crypto dependencies. `EngineHost`
uses the same secure defaults in browser workers, Cloudflare Workers, and the
Node/Bun SDK paths used by CLI and exchange-mcp. Its optional fourth argument
accepts `entropy: (length: number) => Uint8Array`; the host copies and validates
those bytes for client IDs, jitter and receipt sessions. `signingEntropy` is a
separate, explicit test override. Seeding identity never changes Lighter signing
nonces, Coinbase JWTs or other request-signing randomness. No provider or seed is
serialized into account options or commands. Both raw WASM setters and native
setters reject replacement after startup. Provider failures stop ID/signature
creation before send; retry jitter alone uses the nominal delay on failure.
Before startup, replacing or removing the signing provider retires its queued
signing and unclaimed signed packets with `notSent`; old completions cannot
release them. Reinstalling the same provider handle preserves pending work.

Rust correctness and performance replays each install an isolated identity
stream from the exact tape SHA-256. The landed Bitget SHA/domain/counter byte
stream and full raw-ID comparisons are retained. Production crypto globals are
never patched, and signing stays cryptographic unless a test explicitly supplies
its separate source. Test fixtures deliberately inject both sources through the
`test-support` feature; production constructors have no implicit seeded mode.

## Builder-fee exemption (TEAL-571)

The registry resolves `EngineOptions::builder_fee_exempt` (`builderFeeExempt`, default false)
with the venue and effective account mode using the `builderFee` table in
`construction-rules.json`. Web approval callers use the same table. LOCAL, COSIGNED and
DELEGATED engines share the trading policy. Public-only engines have no builder fees.

The decision covers Hyperliquid (including spot), Lighter (including Robinhood),
AsterDEX V3 and GRVT. Venue adapters consume it before assembling orders or requesting
approval. Orderly broker identity, Paradex partner data and Derive referral attribution
are separate venue fields. Hosted servers take the exemption from the verified proxy
token (`hosts/server/DESIGN.md`, Authentication). `registry/tests/builder_fee_policy.rs`
covers the decision matrix.

## Account transport routing

Hosted local setup captures `TrustedSignerState` after the registry consumes
signing material. Required public wallet metadata remains in account options;
opaque non-JSON setup facts travel with native `ServerConfig` and refuse a
different venue. Client JSON cannot assert trusted derived-key facts. The same
state accompanies both the admission probe and resident construction.

Venues emit real URLs and logical socket roles; the core never chooses a proxy.
`RustEngineExchange` applies the registered safe-cex transport through
`createEngineTransport`, reusing TS routing, proxy authorization and HOW/relay.
Explicit headless/direct options stay direct. `createEngineObject` accepts the
same factory as `createTransport` for account-backed Workers deployments and
refuses proxy/tunnel flags when no factory is configured. Deployments must also
supply `accountToken(state, env)`, resolving a deployment-managed token unique to
that object/account; upgrades require `Authorization: Bearer <token>` and fail
closed when the resolver is absent. Never select an account or token from the
first client’s start message. Clients sharing that token share account access;
start cannot replace a running or pending engine. The returned
transport's credential-free `engineOptions` carry protocol choices derived from
those same routes. SDK and Workers constructors apply them after caller options;
GRVT therefore uses first-frame session auth on its proxy and cookie upgrade
headers on a direct connection.

Native launchers serialize the TS-resolved, token-free routing policy and supply
a context token callback to `NetworkTransport::with_routing`; see
[`hosts/native/README.md`](hosts/native/README.md). No routing table is compiled
into the native host. Secondary signing keys remain unsupported and fail before
engine startup, so the host cannot silently bypass their distinct read egress.

From the repository root, `corepack yarn rust:build-wasm` builds the combined
host under `hosts/wasm/pkg/{web,node}`. Node (servers, the CLI, MCP and tests)
and React Native load it for every venue. `corepack yarn rust:build-wasm
--families` builds one package per venue family under
`hosts/wasm/pkg/{web,node}/<family>`. The default browser/Workers loader
(`@tealstreet/safe-cex-wasm/engine`) fetches only the family of the account's
venue (`js/venues.mjs` maps every venue name to its family), and a bundler
emits one chunk per family. Any browser or Metro bundle that includes safe-cex
resolves all 28 family imports, so run `--families` before bundling. A family
package is about a tenth of the combined engine's bytes and cold-load CPU
(`docs/plans/RUST_WASM_FAMILIES.md`).
`--venue hyperliquid` (or any venue name) builds that venue's family in place
of the combined bindings, for replay gates. CI applies the 1.2 MB budget to
every family package.

## Replay tapes

From the repository root, `corepack yarn rust:test-harness` checks the tape
transport. `rust:private-tape-mexc` generates a synthetic MEXC futures account
tape; `rust:gate --venue mexc --tape <path> --books ''` compares its private
state and command results with TypeScript.

For faster private replay iteration, download a recent matching CI engine:

```bash
gh run download RUN_ID --name ci-wasm-binance --dir /tmp/binance-ci-wasm
corepack yarn -s rust:gate:record --ci-wasm /tmp/binance-ci-wasm \
  --venue binance --tape sdk-rs/harness/tapes/binance-private.jsonl --runs 5 --books ''
```

The `ci-wasm-<suite>` artifacts expire after three days. The gate checks the
fixed Rust/build-input tree against HEAD, requires clean covered inputs and
validates the family, pinned tool versions, build flags and all package hashes.
It refuses missing or mismatched artifacts with no fallback to another wasm
build. Harness-only clock/declaration edits can reuse the same engine. Reports
record its provenance. Local replays help iteration; full green CI on the PR
head is still required before merge. Existing replay reports retain fourteen
days of history, without a second copy of the wasm binaries.

Socket routing memoizes successful default URL identities per replay, for both
engines. Caller IDs and custom URL/query rules bypass this cache; socket state,
subscriptions and reconnect generations are always checked live. HTTP request
identity, validation and the gate's measurement windows remain independent.

An optional `meta` record sets `private` and an epoch in milliseconds. Socket
records identify their connection with a zero-based `socket` ordinal per URL,
including reconnects. This distinguishes MEXC's public and private sockets on
the same URL. HTTP records may include `requestBody`: object keys are compared
canonically, preserving large IDs and ignoring generated `externalOid` only.
Every mutation consumes a recorded response; only reads may reuse their last
snapshot. Public replay advances timers by tape timestamps; private replay is
paced from the epoch after startup. Trimming keeps every HTTP anchor inside the
selected time window so later depth resynchronizations remain reproducible.

## Phemex perpetuals

`phemex` supports PerpetualV2 USDT/USDC contracts through the real-value g-API.
Legacy contract families stay filtered as in TypeScript. `Triggered` displays
as Closed but remains nonterminal; a later native New update can reopen it.
Public books request full depth and replace periodic snapshots.
Kline subscription snapshots replay only wire rows 1 then 0, matching the legacy
TS `listenOHLCV` callback; the remaining history is not replayed. Explicit
incremental frames continue streaming; unclassified/backfill frames are refused.
Candle timestamps remain in seconds.
Each public frame parse failure emits a `stream.malformed` warning with
the raw frame's byte count and wire `type` (`unknown` for unreadable JSON).

Fills and order history use bounded symbol-scoped reads (up to 200 rows), public
trades up to 1000; they do not claim exhaustive range history. Generic income
returns an explicit unsupported error pending verified ledger scope and amount
semantics. Rust remains opt-in; live private-account validation and subsequent
TypeScript retirement are separate adoption work.

`rust:private-tape:phemex` generates the account/trading tape. Its explicit
`bootstrap: true` auth/snapshot records are delivered before startup readiness.
Older tapes classify public/private sockets sharing a URL from authentication;
explicit connection ordinals take precedence. Request matching preserves caller
IDs and JSON wire types; only generated IDs and documented volatile fields vary.

## Live execution financials

FILLS writes revision 2: existing rows and symbol references, optional `Fill.id`
execution references, then aligned realized-PnL and fee f64 columns. Missing IDs
use the wire NONE reference; missing financials are NaN and zero is retained.
Venues use `fill_with_financials` for authoritative per-execution values.
`fillId`, `realizedPnl` and `fee` expose those columns in JavaScript. The reader
also accepts legacy revision 0/1, including revision 1 with or without financial
tails. SDK event `id` uses execution identity when present, while `orderId`
retains attribution. Account snapshots never consume these events. Synthetic or
cumulative-order fills do not invent execution IDs or financial values.
A venue whose live row is one execution passes that row's native trade/execution
ID as `Fill.id` (AGT-83), so equal partial fills of one order stay distinct from
a replay; host and algo consumers attribute fills by `order_id` only. Where the
TypeScript reference emits the order ID instead, the replay gate's
`executionId` divergence is declared in `harness/accepted-differences.json`.

Financial conventions remain those of each live venue event. Hyperliquid close
events report net realized PnL (`closedPnl - fee`) and the execution fee; opening
fills omit both. MEXC and WEEX retain their live realized-PnL fields and absolute
fees. This does not change the separate gross realized-PnL convention used by
historical execution queries.

Private account-read dispatchers may call `Cx::tag_account_read` after selecting
the signer. The pure `Venue::account_auth_outcome` hook returns only definitive
final evidence, respecting typed validity, existing retry admission and session
generation fences. Core preserves captured slot/scope through streamed and
buffered continuations, suppresses recovery on missing lists, and emits ordered
`Notice::AccountAuth` context to the host. Public/unsigned/trading requests remain
untagged; generic HTTP or business success is not credential evidence.

## Orders decided after the placement answer (TEAL-1172)

Some venues answer a placement before they accept or refuse the order. Such a venue
reports each decision from its account stream: `Cx::order_accepted` emits an Info
`order.accepted` event and `Cx::exchange_cancelled` the Error `order.rejected`, both with
`fields.orderId` (the id the placement returned), the latter also with `orderType`, `filled` and
the other facts listed under TEAL-1190 below. A leg that ended only because its entry did is the
same `order.rejected` at `info` (`Cx::leg_dropped`): the user is told once, about the entry. A row that is still undecided emits neither, and
an order's acceptance is reported once. `Cx::order_stream_live` emits `orders.stream_live` when
the account's order stream has subscribed. Emission does not depend on any host option.

A host that sets `ExchangeOptions.confirmPlacements` has `RustEngineExchange` hold the
placement's result for those decisions (`placementConfirmation.ts`), up to 5 seconds. It
first waits up to 3 seconds for `orders.stream_live`, because a decision made before the
stream subscribes is never sent again; the order is sent either way. A refusal overrides an
earlier acceptance unless part of the order filled. A fill counts as an acceptance, because
Paradex reports none for an order first seen open and partly filled; a stop's or take profit's
fill doesn't end the wait. The list gives how long an unfilled order must stay accepted on
venues that show an order as open and then cancel it. A stop or take profit is refused even
when part of it filled, since the rest of the position has none.

A frame-fed page engine (Local and Cosigned) has no order stream of its own, so it takes the
decisions its account's source engine relays as `engine-event` (TEAL-1283). `CONFIRMED_ON_PAGE`
in that file lists the venues this is on for: Paradex. It needs no host option and no extra
request. The source must be a build that emits `order.accepted`: with an older exchange server
every good placement reads as unknown after 5 seconds, so roll the servers before the page.

TWAP slices, chase orders and DELEGATED placements are sent from Rust, where that file cannot
run, so `safe_cex_algos::decisions` holds them by the same rules and the same 5 seconds
(TEAL-1287), on Paradex. An algo places through `AlgoCx::place`; a DELEGATED client's answer is
held in the server's `session/late_decisions.rs`, which also drops the separate error for a
refusal the receipt tells; one for an order that filled in part is still sent. Another order's
refusal goes out at once, or, while a placement is still unanswered and so could be its own, with
that answer or after 5 seconds. A batch that failed part-way also waits, for the orders that got
through. An automation's orders are independent, so all are sent first and then share one wait
(`run_automation_orders`). Audit lines of all of these record the decided result. A slice refused
late counts as not traded, one never decided halts the TWAP as unknown, and a chase stops with the
venue's reason or prices a post-only refusal again. Exec's own orders and Auto SL's writes do not
wait. Change both files together: both test suites read
`algos/runtime/tests/fixtures/placement-decisions.json`. The Cargo feature `late-decisions` keeps
the code out of every other venue's WASM.

It applies only to venues in that file's list: Paradex, ApeX, KuCoin, MEXC, BloFin and
Lighter. Add one only when its stream is known to decide every order: elsewhere a good
placement would read as unknown.

| Venue   | Undecided     | Refused                                                                                   |
| ------- | ------------- | ----------------------------------------------------------------------------------------- |
| Paradex | `NEW`         | `CLOSED` with a reason                                                                    |
| ApeX    | `PENDING`     | `CANCELED` with a reason                                                                  |
| KuCoin  | no event      | the order's first event is an unfilled `canceled`, which gives no reason                  |
| MEXC    | state 1       | `errorCode` on an unfilled cancel, a few ms after the order showed as open                |
| BloFin  | no row        | an unfilled `canceled` within 5 s of `live`: reduce-only, or a source other than the user |
| Lighter | `in-progress` | a `canceled-*` refusal status on a grouped leg; other placements are proven by the venue  |

Paradex, ApeX, BloFin, KuCoin and MEXC were checked live. Lighter follows its documented
rows and earlier captures.

## Expected order refusal causes (TEAL-208)

`VenueError.causeCode` adds two closed values without changing `kind`, `outcome`,
legacy message text, or the meaning of `venueCode`:

- `REDUCE_ONLY_NO_POSITION`: native evidence says there is no position to close.
- `POST_ONLY_WOULD_TAKE`: native evidence says post-only would take liquidity.

The optional field reaches WASM `done.detail`, `ExchangeError`, worker command
serialization, and the public error-event classification. Background
`order.rejected` events carry it in `fields.causeCode`. The host declaration
exports `OrderRefusalCause`; TS command classification accepts only those two
values. Unknown codes remain untyped, even if their messages contain those words.
The UI chooses warning colour; SDK error levels and write authority stay unchanged.

### An order the exchange ended by itself (TEAL-1190)

`Cx::exchange_cancelled` (`engine/src/exchange_cancel.rs`) is the one way a venue reports it, once
per order. The event stays `order.rejected` at `error` with its usual message, and adds
`fields.exchangeCancel` (a `CancelReason` word), `orderId`, `clientOrderId`, `symbol`, `side`,
`orderType`, `price`, `amount`, `filled` and `remaining`; `amount`, `filled` and `remaining` share
one unit, a market order has no `price`, and `filled` is there only when some of it filled, because
hosts waiting on a placement take its presence for a fill. Apps build their own text from the fields and show the venue's (`venueCode`,
`venueMessage`) when the word is `other` or unknown to them.

- The venue crate decides what counts, in its own `exchange_cancel.rs` where it has one: never a
  cancel somebody asked for, an IOC or FOK ending as its terms say, or a stop, target or reduce-only
  order that ended with its position or partner. A row that disappears without a terminal status
  (reconnect, fresh list) proves nothing and raises nothing.
- A feed can replay an old terminal row. A venue that feeds `observe_protocol_time` drops it with
  `Cx::is_fresh`, which reads the calibrated clock; never compare venue time with `cx.now`, which
  is wrong on a computer with a wrong clock. A venue that does not calibrate asks its own store
  instead: tell only an order still open there.
- An order a chase or TWAP placed is lowered to `info` by both hosts (`ManagedOrders`): the algo
  tells the port through `AccountPort::manages` before it sends. A stop is never lowered.
- The hosted server still sends the message as an `error` op for apps that predate the fields, with
  `{ "exchangeCancel": true }` beside it, so an app that reads the event drops the repeat. Neither
  side has to ship first.

### A stop the exchange refused as it triggered (TEAL-1318)

The position stays open without its stop, so this is not one more cancel. A venue that can tell
calls `Cx::trigger_refused` (`engine/src/refused_trigger.rs`) where it would report the cancel. Open
pages get the same notice, with `fired`, `refusal` (`belowMinimum`, `insufficientMargin` or `other`),
`reduceOnly` and, if published, `minimumValue` added; a server reads them with `RefusedTrigger::read`.

- Pass `closes: false` for a trigger that opens a position. In hedge mode the position side decides.
- Never leave one out because the venue says there was nothing to close: OKX answers `51169` beside an
  open position too. The server checks the position.
- Only a status that proves the order had triggered counts. A plain cancel or reject does not.
- Hyperliquid keeps its own `child_leg.failed` notice and adds the same mark (`refused_trigger::mark`).

No-position command mappings cover OKX 51169, Bitget Classic 22002/31008 and UTA
25227/25601, BingX 101205, Bitunix 30004/30018, GRVT's captured 2400,
KuCoin's captured 300009, and Paradex REDUCE_ONLY_NO_POSITION. The existing exact
captured text/status guards on GRVT and KuCoin remain in force. Post-only mappings
cover Binance -5022 placements, BingX 101215, BloFin 102060 amends, Crypto.com
43005, Coinbase derivatives 11054, Hyperliquid BadAloPx rows and Kraken
postWouldExecute sends. Native post-only cancellations also carry the cause for
Bybit EC_PostOnlyWillTakeLiquidity, Bitget post_only_cancel, OKX cancelSource 31,
Lighter canceled-post-only, Paradex POST_ONLY_WOULD_CROSS and Backpack PostOnlyTaker.
Backpack StopWithoutPosition carries the no-position cause.

BingX 109420 reports absent position state without proving pre-execution refusal;
it retains its Unknown outcome, stops later serial writes and stays untyped.

Broader reduce-only refusals (including Binance/Aster -2022, Bybit 110017,
Phemex 11011, Hyperliquid ReduceOnly, Lighter canceled-reduce-only and WOO's
insufficient-position refusal) do not establish an absent position and stay
untyped. A replacement that loses the original, an uncertain command or a
partially effective command must retain error presentation; the engine clears
expected-refusal causes when aggregating such commands. Per-element evidence is
retained so consumers can still inspect individual refusals.

The published WEEX and Orderly error tables contain no dedicated codes for either
case; their command errors stay untyped. Backpack's REST error schema likewise
has no documented dedicated code, so its new mapping uses documented stream
expiry reasons only. No speculative code or message-substring mapping is added.

### A cancel that finds its order already gone (TEAL-1262)

"Order not found" proves only that an order is not open: it may have filled. A venue with the
engine feature `gone-orders` names such an order with `Cx::cancel_found_gone` before it completes
a plain cancel, and the engine (`engine/src/gone_order.rs`) holds that success until the venue's
own status of the order says how it ended:

- cancelled, expired or refused by the venue: the cancel succeeds;
- filled: it is `Rejected` with `ORDER_GONE`, "already filled". Beside another order the same
  command did cancel, the whole is Unknown and `elements` says which was which;
- triggered, unreadable or not shown in time: Unknown, "check your fills". Nothing is guessed.

The engine keeps each named order's row, or a symbol cancel-all's symbol, from when the cancel was
sent, because a fill often takes the row before the cancel is answered; `GoneRead` carries them.
Without the symbol its read needs, a venue answers `None` at once and sends nothing.

A refusal that only may mean the order is gone is named with `Cx::cancel_doubted` and the error to
report instead. It is held the same way, and `GoneRead::doubted` tells the venue that the order may
still be open. Missing from the open orders is no end either, because the order may have filled: only
its own status is. Without one that error stands. It returns false for an edit or stop move, whose
venue then reports its own answer. A venue that needs a second request asks `Cx::gone_order_waits` first.

An answer that already proves the end is passed as `end` and costs no read. Otherwise the venue
answers `Venue::read_gone_order` with `Cx::gone_order_read`: one read at a time per engine, asked
again after 400 ms, all inside 5 s per command or the caller's own deadline if sooner. A cancel-all
of many gone orders therefore never sends one read per order at once.

A leg attached to an entry goes with an entry cancelled unfilled; any fill may have armed it on the
position. So where only the entry's row can speak for a leg, `OrderEnd::of_attached` takes it as
cancelled only on an explicit zero fill; anything else leaves the leg Unknown.

Edits and stop moves that cancel first are never held: they settle their own cancel. A command that
fails for another reason ends at once without reads, so the venue must record its gone rows as
Unknown (`closed_unconfirmed`), never as applied. Wired: AsterDEX, Binance, BingX, Bitget, Bitunix,
BloFin, Bybit, Kraken futures, OKX, Paradex and Phemex. Hyperliquid has its own read (`trading/cancel_check.rs`) with the same words.

## Cancelling several orders at once (TEAL-1306)

A venue with the engine feature `cancel-split` that answers `Venue::splits_cancels` gets a
cancel of several orders in parts (`engine/src/cancel_split.rs`), one after another under the
same command ID. The caller still hears one terminal, with every order's result in its own order.

- A part of which nothing could leave is tried again one order at a time, as the refusal may be about
  any one of them. Hyperliquid tries halves (`Venue::halves_unsent_cancels`), as fifty cancels in one
  coin would each wait for the one before. BloFin must not: it cancels a take profit alone by editing
  the pair, which keeps the stop, while a shared cancel takes both off and puts the stop back.
- Every order that can still be cancelled gets its cancel. An order missing from the open orders
  list, or refused by the exchange, stops no other. A row a list read dropped still counts as
  known through its kept copy (`Store::last_known_order`).
- A standalone stop is an order of its own, whatever entry its `parent_id` names: stops left by one
  filled entry never share a refusal (`Order::attached_to`, TEAL-1252).
- A rate limit, a login, key or signing problem, or no answer from the exchange stops the rest:
  those orders are `notSent`. An unknown cancel is never sent again.
- The whole request is `unknown` when one order can't be proven, `notSent` when nothing was sent,
  and has no outcome when each order's end is proven but they differ.
- `Venue::cancel_group` says which orders may share one part, up to how many, and whether they must be
  one symbol's. The default sends each alone. A venue that batches and paces inside its own job
  (BloFin) takes any number in one part.
- An entry and its own stop-loss and take-profit always stay together, entry first. They are known by
  `parent_id` or the ID they share; a venue that links them by client ID names the link in
  `Venue::cancel_family`.
- A row of a part's failure is found by its order's ID, never by the order things were sent in: its
  `index` is that order's place in the part. A venue that sends a part in batches or in its own order
  names the order of each row and lets `cancel_split::rows_by_order` place them. An order without a row
  is unknown. A cancelled row that names another order than its place says makes the whole part unknown.
  A row that is `notSent` without an error was never begun, and goes out in a further part unless
  something stops the rest.
- A named stop-loss or take-profit whose own entry's cancel was refused is not sent (`HELD_LEG`), so a
  live entry keeps it.
- An unlisted order may be the entry of a stop whose own entry isn't listed (TEAL-1361): always when the
  stop names it, and by symbol when they share only a link. It then goes before that stop, which is
  sent only if the venue accepts that cancel. Any other end keeps the stop, a gone order read as
  cancelled included, since part of it may have filled. The stop can still be cancelled by itself.
- BloFin also stops after an unclear answer (`Venue::unclear_cancel_stops_the_rest`); the others go on.
- Entries go before stops and take-profits, so a cancel cut short leaves no live entry without its
  stop. What a venue left open besides the named orders gets a row after theirs, and its text is
  told too.
- With `gone-orders`, a part that found an order already gone ends only with that order's proof (see
  the section above): at most 5 s, or the caller's own deadline if sooner. The next part waits for it,
  and the command keeps its ID, caller wait and send authority meanwhile. A filled order beside a
  cancelled one is a proven difference, so the whole has no outcome there. An attached leg without
  an order of its own is unknown when its entry was not proven cancelled.
- Each part is admitted like a command of its own and needs the host's send authority again (TEAL-872). A
  host that takes it back between two parts leaves the rest `notSent`.

Only a venue that refuses with `notSent` before anything went out may turn it on: a part refused
that way is tried again order by order. Binance, BingX, Bitget, BloFin, Bybit, Derive, Hyperliquid
and OKX have it.

## A cancel beside other commands on the same orders (TEAL-1426)

With `cancel-split`, a cancel is never refused because another command has one of its orders. This
holds whether or not the venue `splits_cancels`; where it doesn't, the free orders stay one request.

- **An order that is already being cancelled** isn't sent again: the new cancel gets that result.
  `Venue::cancel_asked_again` lets a venue move a cancel that still waits in its own queue to where
  the new one would stand.
- **An order that is being changed** is cancelled once that change is answered, under the ID it has
  then. A cancel follows its own order only: an edit of another order of its bracket never renames
  it. A stop-loss or take-profit finds its entry by its row's parent, and by its ID only where no row
  names one: an edit that gave the entry another ID may have moved it along. The cancel is done only
  when the edit named the order it left and the one it replaced is gone; else it ends `unknown`.
- **`CancelSymbolOrders`** remembers the orders open when it began and the commands under way then.
  `cancel_split::Sweep` is the one record of that, also for one that goes out as it came and for
  `CancelAccountOrders`. Where the venue locks its orders, the free ones are cancelled by ID at once
  and the rest once those commands have answered. The symbol-wide request is used for that only when
  nothing was placed on the symbol meanwhile and nothing is unlisted that it would miss; else the
  rest goes by ID. It also goes by ID while a row still lists an order that is already cancelled,
  unless the venue declares `Venue::symbol_cancel_passes_cancelled`: then its cancel of a symbol is the
  exchange's own request, or its own list leaves such an order out or goes on past it.
- **No order that is confirmed cancelled is asked for again**, whatever its row still says: an answer to
  its first request, or to a cancel beside it or begun since, takes it out. One whose cancel had no
  answer isn't asked for again by ID either: its row ends it, or the cancel-all ends `unknown`. A refused
  one is asked for once more, and so is one that a cancel by ID did not reach before it stopped
  (`partial.order_ids` names those it cancelled). The order it stopped at then goes last.
- Once some orders were cancelled, a refused or unsent rest never makes the whole refused: it is done if
  their rows show the rest ended, else `unknown`, and says how many orders may still be open.
- **An opening order placed or still being placed while it runs is cancelled too. A stop, take-profit
  or closing order placed or still being placed then stays**, whoever placed it, and the cancel-all
  says so, with their number if there are several (`kept_after_cancel_all`, no outcome: the others are cancelled). The symbol-wide request
  isn't sent once something new was placed, nor beside a stop or closing order that had no answer.
- An order placed while a symbol-wide request is on its way may have missed it. An opening one is then
  cancelled by ID, and a stop or closing one that isn't known to have ended makes the cancel-all `unknown`.
- A command without an answer, one of those or one that began since, ends the cancel-all `unknown`
  (`UNCERTAIN_AFTER_CANCEL_ALL`), as does an earlier order that is still unconfirmed. An accepted one
  that named no order does so too, unless a complete order list asked for after that answer shows what
  it left (`Cx::orders_reconciled`).
- Where the venue doesn't lock its orders, the symbol-wide request goes first, and by ID what the
  commands under way leave after it. What was placed before that request left is covered by it. Beside
  a stop or closing order still being placed, which it could catch, it goes by ID from the start.
- Where a request found an order already gone, that order's proof ends the request, not the whole: the rest
  is still cancelled, and the caller hears one result.
- An edit that names its symbol belongs to that symbol, also when its order has no row. An order that a
  command on several symbols named is asked for by ID only once its row shows the symbol; until then it
  counts as unconfirmed, unless the symbol-wide request reached it. The same goes for a command with
  opening and closing orders, until the row shows which one it is.
- A cancel by ID that names no symbol, of an order without a row, waits for a symbol's cancel under way
  and then goes out itself: that answer says nothing about it.
- **Not covered:** an opening order placed after a cancel-all that had nothing beside it went out, or by
  another client after the last request by ID was made. It counts as placed after the cancel-all.
- TxFlow names a new order only from its own rows and takes an ended one out, so one it named that has no
  row has ended. That is why it does not declare `symbol_cancel_misses_unseen`.
- **A cancel built from our own list looks at the exchange's list too** (TEAL-1215). A venue declares
  `Venue::symbol_cancel_needs_list` when its cancel of a symbol names our own rows, or when the exchange's
  request leaves stops. What is known is cancelled at once; then the engine has the list read
  (`reconcile_uncertain`), cancels what that adds, stops included, and looks again. Only a list that adds
  nothing ends it as done. A closing order that only a later list shows may be new, so it stays
  (`KEPT_AFTER_CANCEL_ALL`). One in the first list stays as well if an order filled since the cancel began (its
  row, its cancel's answer or the position says so): it may be that entry's stop. Without such a sign, a stop
  placed between the press and the first list, usually 100 to 200 ms, is cancelled too. An accepted order without a row is cancelled by its ID before the first list, which
  may not show it yet. A list that is not whole is read again after 500 ms. Without a whole list within 5 s, or when three lists in a row each showed another
  order, it ends `unknown` (`unlisted_after_cancel_all`). After 1 s of looking the `orders.checking` notice says
  so once. The end names the symbol and how many orders it did cancel.
- **A plain cancel-all on the account keeps new stops, a nuke doesn't.** The op `cancelAccountOrders` with
  `keepNewStops` (`VenueAction::CancelLeftOrders`) always works from the exchange's list, by the rules above, as
  an exchange's own account-wide cancel would take a new stop too. Where no list shows the whole account
  (`Venue::lists_whole_account`: Phemex, Coinbase's derivatives gateway) it sends nothing,
  and the hosted session reports a cancel-all there as not confirmed once it knows that it left out a symbol. A nuke sends the op alone.
- **A list with a missing page or an unreadable row is not whole.** What the commit of the same answer
  could not prove (`unproven`, refused symbols) counts for it as well, and a venue whose list may have been
  cut short reports `orders_reconciled_cut`. A page engine has its source read and takes only a read
  cover sent after the question; a source without covers leaves it `unknown` at once. HyroTrader has none, but
  no page engine sends its orders (`FRAME_FED_VENUES`): its cancels run where the list is read.
- A cancel that waits asks for its host's send authority again when its turn comes.
- Two changes to one order still exclude each other.

Orderly, GRVT and Polymarket have neither feature: their cancel-all goes straight out. No venue builds
with `order-locks` alone; there a cancel-all still waits for placements, and reports nothing beside.

## Opening orders are never larger than entered (TEAL-1400)

Before any venue sees it, the engine rounds the size of every order that can open or grow a position DOWN to the
step in `Venue::order_minimum`, for a placement and for an amend's new size (`order_minimum::round_openings_down`,
`round_amend_down`). Under one step, or under the minimum after rounding, it is refused with the minimum-size message.

- **What keeps its size:** an order that can only reduce, and size 0. Rounding one of those down could leave part of a
  position open or unprotected. `can_only_reduce` (`position-math`; TypeScript `canOnlyReduce` in `packages/math`) is the
  one rule for it, used by the checks and the rounding alike: `reduceOnly`, `close`, and stop-loss, take-profit and
  trailing orders or a linked pair of them. On Spot only a stop, take profit or trailing stop that sells is one.
  Spot buy stops are rounded down like other buys.
- **Scaled orders never add up to more than the size entered:** the hosted CLI (`algos/exec`) sizes every row with
  `safe_cex_num::order::sendable_size`, never a rule of its own.
- **A size on a step goes on bit for bit**, float noise included (`num::on_step`, relative 1e-12, the same as the TS
  `roundToNearestMultipleDown`). So a full close sent as a plain order keeps the exact count.
- **An amend of an order the store has not seen** may be of a stop, so its size is left alone, except on Spot, which
  holds no position (KuCoin Spot names the market in the amend). A price-only amend
  sends no size.
- **Lots:** `num::split_lots` splits an order above the venue's maximum. The lots add up to exactly the order, for
  closing orders too: steps that do not divide evenly go one each to the first lots, and a remainder below the
  minimum is spread over them. The legacy TypeScript allocation it replaces could send more or less than the order.
- **Telling the user:** the answer to a placement or an amend carries every size that was cut, as a non-enumerable
  `roundedSizes` on its order IDs: `{ index, symbol, entered, rounded }`. Read it with `roundedSizesOf(answer)`
  (safe-cex); an order not listed went out as entered. It crosses the worker and the exchange server beside
  `completeness`. It comes from the engine event `order.size_rounded`, which passes every log level. DELEGATED receipts
  do not carry it. A form can know the size beforehand from `sendableOrderSize` (`script-api-core`); a caller that
  already rounded gets no entry, because nothing was cut. The event itself only goes to the log, on the server and in the browser; callers get the answer.
- **Opt-out:** `Venue::rounds_openings_down` is off for Bitrue only, whose step is in coins while its orders go out
  in contracts and whose order units were never measured live (TEAL-1113). Its size check and lots stay as they were.

A new venue must state its step in the order's own unit in `order_minimum` and split through `split_lots`.

## Orders sized in coins or dollars (TEAL-1400)

`amount` is the venue's own unit, contracts on many markets, and never means anything else. An order may leave it out
and carry `size` instead; `engine/src/order_size.rs` turns that into the venue's units once, before anything else in the
engine reads the command. **Nothing sends it yet.**

- `size: {"unit": "base", "value": 0.05}`: coins, on a linear market.
- `size: {"unit": "quote", "value": 500}`: dollars, on an inverse market. A contract there is a fixed number of dollars,
  so a coin size would move with the price. Each market takes only its own unit; the forms convert the other one.
- `size: {"unit": "position"}`: the whole position, on a stop, take profit, trailing stop, reduce-only or `close`
  order. The engine uses the position's exact count and refuses when it does not know it.

An opening order's value is rounded down to the venue's step. An order that only reduces a position goes to the nearest
step, so a stop or close is never cut short. **On Spot everything rounds down**, stops and take profits too: there is no
position to leave open, and an order may never ask for more than was entered. When nothing is left, the order is refused
with the smallest step. A size too small to send is judged by the rule plain amounts have (next section), and
the refusal names coins or dollars; a plain amount beside it keeps its own unit. `size` and `amount` together do not decode. An edit
of an order the store has not seen may be of a stop or of an opening order, so off Spot it is refused where the two
rules give different sizes.

- **An edit is a command of its own**, `amendOrderSize {id, symbol, size, price?}`, with the order's new total. An older
  engine ignores an unknown field on `amendOrder`, so it would change the price and silently leave the size.
- **The answer** is the event `order.size_sent`, at any log level: `command`, `index`, `symbol`, `unit`, `sent` and
  `entered`, which is absent for the whole position. A dollar value on a linear market is left to the reader, which
  knows the price. It is told when the venue gets the command, so not for an order or edit the engine refuses or
  leaves out, nor for a stop whose size the venue ignores. A sized order gets no `order.size_rounded`, which counts
  the venue's units. The caller reads it off the answer with `sentSizesOf(answer)` (safe-cex); it travels like
  `roundedSizes`, so the event itself goes no further than the log, and an older app ignores the extra field. When the
  command fails, for example a batch sent only in part, its error carries them as `sentSizes`, and the same
  `sentSizesOf(error)` reads them. There they are the sizes prepared for sending, not proof that each order went out: the
  error's `elements`, when it has them, say what became of the writes. When none of them was sent, `sentSizesOf` gives no
  sizes. An error without `elements`, such as a timeout, leaves the outcome unknown.
- **An older engine or server refuses a sized order**, because `amount` is missing. `hosts/native` refuses both
  commands until its audits, fences and own-placement records read them.
- **Refused:** options, which are counted in contracts, and venues whose step is not known to be in the order's unit
  (`Venue::rounds_openings_down`, Bitrue only).

Every size conversion divides by `Market.contractSize`, so an adapter must publish what one unit of `amount` is worth.

## Sizes that round to zero (TEAL-1165, TEAL-1400)

Many venues read a stop or take profit of size 0 as the whole position. The engine
(`engine/src/order_minimum.rs`) therefore refuses a placement or an amend `notSent`, before any
venue sees it, when a size rounds to 0 at the venue's step, or is negative or not finite. This holds for
every order kind, whatever `reduceOnly` or `close` says, and one such row refuses its whole batch. The one
exception is a stop loss or take profit marked `close` where `Venue::close_stops_ignore_size` says that the
venue closes the whole position whatever the size (Binance USD-M and COIN-M, BingX).
**Size 0 has one meaning:** the caller typed it for the whole position, on a stop, take profit or trailing
stop, or on a plain `close` order where `Venue::closes_whole_without_size` says so (MEXC). On any other
order, 0 is refused too. Code that sizes a stop itself must send its real size
and never a 0 it got by rounding: the engine cannot tell that from the sign.
An opening order below the venue's minimum size or value refuses every order on its market, its stops and take
profits too: they belong together. Orders on other markets go out. The message names the smallest size. When its
market also has a plain limit or market close that stands on its own, the closes and stops that do are sent too. When
only part of a batch is sent (`engine/src/held_openings.rs`), the answer is an error whose `elements` always say what
became of each order: `notSent` for those left out, and `unknown` for a sent one the venue's answer does not tell apart
(no answer, or another number of IDs than orders). No order names its entry, so one that closes what an unsent order would open (same market, opposite
side) counts as its exit and stays with it; a plain market close never does. A batch of closing orders only keeps the
older rule: with any sendable row, it goes to the venue.

**The minimum value** (`OrderMinimum::value`, checked in `engine/src/order_worth.rs`) refuses only what the venue would
surely refuse: an order worth less at every price the venue may use, so at the highest of mark, last, mid and index for
a market order. A market price counts only while it is fresh (`protective_amend::fresh_reference`, mark or last). Left to
the venue: an order whose worth needs a price that is unknown or not fresh, one that only reduces or could close a
position, every sell on Spot, an option, and a market whose minimum is documented but not measured (`value_refuses`). The
size the message names is enough for every opening order on that market, at the lowest price each may be valued at.

## Independent cascade cleanup (TEAL-362)

Managed cascade calls can opt in through `Venue::independent_write_plans` and use
`Cx::plan_independent_writes` on the exact delivered context. A cancel takes it at
the first of two points: when the venue proves an entry cancelled without a fill, or
when it answers that an entry is no longer open and the adapter must read whether it
filled (TEAL-1361). A failed read or an unconfirmed stop cancel then ends only that
entry's own work. This retains the original command and journal. The first activation
fixes a maximum of 120 physical attempts and a deadline no later than 120 seconds or
the original command bound; repeated activation cannot replenish either. New calls
inherit the deadline.

The bound is for the clean-up, not for the orders the user named. OKX, BingX and
Binance call `Cx::end_independent_writes` before the next order of the user's own, so
a cancel of any size reaches all of them and a later entry gets its own bound. The
engine refuses to end it while a write is unconfirmed, because only independent calls
may follow one. The bound then stays: a call past it is refused `NotSent` when it is
issued, while the adapter can still give each order its own result, and every order
not reached is reported as not cancelled.

A transport failure or unproven HTTP envelope records the original Unknown attempt
before the failure callback. Only that failed leg is retired. A fresh sibling read
or cancel may continue, while the uncertain cancel's context and resend authority
remain revoked. Streamed Plans retain these journal rows rather than compacting
them. Ordinary dependent writes keep their existing stop behavior.

Binance, OKX, BingX, AsterDEX and Backpack use this scope for managed cascades.
GRVT and WOO retain their native journals and signing/session codecs. Their
cancellation queues admit an engine-owned native cleanup lease during original
Cancel dispatch. Every physical request consumes a fixed credit and is attributed
to that exact owner. The same absolute deadline bounds queued, HTTP, signing,
login and pacing waits; completion revokes the lease and retires its requests.
Draining a native cleanup packet produces `Action::BoundedHttp` with its absolute
engine-clock deadline, including after signing. Native transports must support
`request_bounded`; browser hosts require prepare/bind/dispatch support and recheck
the deadline after preparation and immediately before dispatch. Native final sends
check both the engine clock and the monotonic timeout, including queued HOW sends.
Unsupported transports refuse the packet. Ordinary native HTTP keeps its existing contract.
Every venue retains its entry-fill, link, side and protection checks. At the
cleanup deadline the engine drains active calls through native failure reporting,
then seals once with per-leg manual-check warnings. Confirmed sibling cleanup
removes only that sibling's warning, never the original Unknown outcome.

## Diagnostic copies

`safe_cex_engine::diagnostic` is the shared native text policy for journals,
error formatting, hosted notices and telemetry. It removes credential fields,
URL queries, long opaque tokens and private-key PEM text before clipping;
quoted values and nested JSON receive the same bounded inspection. JSON parse
failures and unsupported encoded text are omitted. Inputs over
64 KiB or beyond sixteen inspection levels are omitted. Closed signer timeout
and unmatched-response records retain their existing request-ID hash role;
admission-refusal records retain validated server-issued attempt IDs or null.
Legacy error wrappers retain validated numeric, hex and UUID reconciliation IDs.
Credential-bearing Debug forms omit field values. Diagnostic serialization
scrubs native error text without mutating engine errors or live signing/transport data.
Browser error text continues through the caller's TypeScript diagnostic redactor;
the native text inspector is not linked into WASM.
The hosted server reports panic locations without forwarding panic payloads.

## Why an account check ran out of time

`validateAccount` adds the last reason the venue or the connection gave to its timeout message,
scrubbed and then cut to 200 characters (`shownReason`): keep the reason short and free of account data.
`startup::Backoff` reports each scheduled retry as `request.failed` with `retryScheduled`, and
`PublicRetries` adds the failure as `reason`. A host must not let that retry line replace a venue's own reason.
