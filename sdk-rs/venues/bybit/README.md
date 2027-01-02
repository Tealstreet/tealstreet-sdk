# Bybit family

## Tealstreet Demo (Paper)

`Variant::Paper` is the `paper` venue, displayed as **Tealstreet Demo**
(TEAL-590). It uses the ordinary Bybit linear engine, with fixed origins:

- REST: `https://paper-tyo.tealstreet.io`; public market reads are proxied by
  the service to Bybit mainnet.
- Private WebSocket: `wss://paper-tyo.tealstreet.io/v5/private`, authenticated
  with the demo key and subscribed to `order`, `execution`, `position`, `wallet`.
- Public WebSocket: `wss://stream.bybit.com/v5/public/linear`.

`testnet` does not change these origins, and custom endpoints are refused.
Paper sends no broker header and uses single create/cancel routes. Its catalogue
contains only trading USDT perpetuals. It has no identity, income or closed-PnL
reads. It runs in LOCAL, COSIGNED and DELEGATED; the hosted rules are in
`sdk-rs/hosts/server/DESIGN.md` under Hosted method scope (TEAL-594). Chase is offered on it (TEAL-593); additional order features belong
to TEAL-596 and the other algos to TEAL-592.

`tests/paper_variant.rs` drives private authentication, subscriptions, signed
create/cancel requests, public startup and catalogue refresh through the engine.
These are offline protocol tests, not a live service or fill simulation proof.

### Import, wasm pin and NX follow-through

The venue landed in [SDK #4300](https://github.com/Tealstreet/tealstreet-sdk/pull/4300).
The service and initial web consumer landed in
[NX #11519](https://github.com/Tealstreet/tealstreet-next/pull/11519).
[NX #11544](https://github.com/Tealstreet/tealstreet-next/pull/11544) admitted
the Copybara batch with `rust-beta-wasm-0e69970db46`; that SDK source contains
#4300. These implementation steps do not need repeating.

For a subsequent runtime change:

1. Merge the reviewed SDK PR with successful public CI. If it changes a shared
   contract, satisfy the NX companion rule in `mirrors/README.md` first.
2. Let Copybara stage the import on `copybara/sdk-import` and publish the
   guarded `copybara/sdk-import-ready` ref. Verify the `SdkMirror-RevId`;
   never copy the SDK slice into NX by hand.
3. Wait for exact-source `Rust / required coverage` and the published
   `rust-beta-wasm` release. NX's pin PR admits the guarded import and matching
   artifact together, including fingerprint/asset verification and any required
   reviewed ModuleAPI version update. Follow NX's
   `docs/runbooks/rust-release-v1.md` and this repo's
   `docs/plans/callers/beta-wasm-auto-release.md`.
4. After import, make any further web-only consumer changes in a separate NX PR.
   This test/documentation follow-up changes no runtime contract or NX wiring.
   Live service checks, lane promotion and box rolls are separate work.

## HyroTrader v1

The `Hyrotrader` variant supports Hyro-issued, per-challenge Bybit-style HMAC
simulator keys and linear USDT perpetuals. OAuth/session tokens, mobile and a
server-held credential lifecycle are outside v1.

## Setup

HyroTrader has two hosts, fixed in
`packages/safe-cex/src/exchanges/bybit/hyrotrader-hosts.json` with no build override, so a
key can never be sent anywhere else. Never commit credentials.

- Production, for every real (challenge) account: `https://sim-bybit.hyro.trade`.
- Shared demo simulator, only for accounts marked `hyrotraderDemo`:
  `https://sim-tealstreet.hyro.site`. It does not know challenge keys.

The sockets are `/v5/public/linear` and `/v5/private` on the same host. Real challenge
keys and secrets come from the user's account, never a build-time credential variable.
The shared demo account's disposable credentials belong only to its separate
web-owned configuration.

`extra.hyrotraderMode: 'demo'` selects the demo host; omitted or `production` selects
the production host. Neither mode falls back to the other or to a Bybit host: both hosts
refuse an unknown key with the same answer, so a retry could not tell the two apart.
A missing selected endpoint refuses with typed `invalidInput` / `notSent` before I/O.
Hosted engines use the same two hosts (`sdk-rs/hosts/native/src/routing/resolve.rs`),
pinned to that file by `routing_hyrotrader.rs`. The hosted init carries
`extra: { hyrotraderMode: 'demo' }` for a demo account only; the server picks one of its
own two constants from that mark, never a URL from the client, and anything else is production.
Native callers can instead supply `Options.endpoints`
with `Variant::Hyrotrader` through the normal signing-provider setup.

## Supported contract and limitations

- Cross margin and one-way positions only. Isolated/hedged mode changes return
  typed `unsupported` / `notSent` errors before any network write; selecting the
  already-supported modes is a local success.
- Hyro requests carry no `X-Referer`. That header is Bybit's broker
  attribution, and Hyro's CORS allowlist (Content-Type plus the four `X-BAPI-*`
  headers, checked 2026-11-28) omits it, so a browser refused every Hyro REST
  call that carried it (TEAL-22). Bybit aliases keep it on public and signed
  requests alike.
- Signed writes use exact JSON bytes and `Content-Type: application/json`.
  Conditional `triggerDirection` is a JSON number. Bybit variants retain their
  existing wire representation.
- Public subscribe/unsubscribe frames contain at most 10 topics per request.
- One public connection holds at most 32 topics: the simulator refuses the
  subscribe that crosses it, and every one after it (live 2026-11-28,
  TEAL-20): `at most 32 topics per connection`. The desired set is capped at 32:
  books, klines and trades newest-opened first, each book or kline with its own
  symbol's ticker beside it, so opening one more evicts the oldest stream and
  never the one just opened. A book resubscribing after a sequence gap keeps
  its ticker and its held slot, so the gap sends only that book's unsubscribe
  and subscribe. Tickers for other symbols in use (position or order), then
  idle markets, fill the rest. What is left out is reported once as an Info
  notice rather than a warning.
- Flat position clears can omit side/leverage. Live positions still require a
  valid side and positive leverage, and accept `entryPrice` when `avgPrice` is
  absent/empty. Flat rows with missing, empty or nonpositive leverage retain the
  known position/setting leverage, defaulting to 1 when unknown, so unchanged
  leverage requests remain local. Supplied non-finite numbers still refuse.
- Untriggered stops and position stops report `"price":""` (Bybit sends
  `"0"`), without `triggerDirection`, `closeOnTrigger` or `cumExecValue`. On a
  live row an empty or absent price is admitted only beside a positive trigger,
  which prices the order, and never on a stop-limit, which executes at its own
  price; a present non-numeric price still refuses the snapshot. A live Hyro stop, take-profit or conditional mapped at price zero is
  refused too: a refused protective edit puts the stop back at that price, and
  `stopLoss:"0"` would clear the position's protection. Rows that are not
  resting (terminal, Triggered, PendingCancel) are never edited and need
  neither; one with no price keeps the stored order's price, or zero. Before this, one such row made the whole orders snapshot malformed and
  froze every write (TEAL-21).
- A native `110001`/`170213` cancel answer is never resent, and does not say whether the
  order filled: a plain cancel ends as the order's own status says (TEAL-1262, "A cancel that finds its order already gone" in `sdk-rs/README.md`). Existing fresh-read, fill-retention and unknown-outcome protections
  remain authoritative; it does not invent a cancellation or fill event.
  That answer for a whole batch, without naming its orders, has each of them read
  (TEAL-1306).
- An attached leg cancelled together with its entry, when Bybit answers that the entry is
  gone, ends with the entry only if the entry was cancelled without any fill. A partly
  filled entry reads `Cancelled` with a non-zero `cumExecQty` while a separate
  `PartialStopLoss` for the filled part stays `Untriggered` (inverse, live 2026-12-28), so
  the leg is reported unknown and "may still be open" (TEAL-1354). HyroTrader shares the
  rule; its rows were not measured.
- A cancel of several orders goes out in parts of up to ten orders of one category, or one
  order each without a batch endpoint, and a refused part or row stops no other; see
  [Cancelling several orders at once](../../README.md#cancelling-several-orders-at-once-teal-1306).
- `CancelOrdersWithSymbols` cancels an id the store holds no row for only when
  the command carries `own_orders`: the chaser or a TWAP naming an order it placed,
  so the symbol is proven. Any other caller's rowless id is refused NotSent before
  sending (TEAL-25), since `110001` on a wrong symbol would satisfy the cancel while
  the order rests on its real one. A listed row's own symbol routes its cancel.
- A row a snapshot dropped while it was open (`Store::lost_order`: a reconnect, or
  a page engine's later source snapshot) is cancelled from that kept copy, by its
  own symbol, in `CancelOrders` and `CancelOrdersWithSymbols` alike (AGT-394,
  TEAL-289). An accepted cancel or a `110001`/`170213` answer ends the copy, and
  the kept copies of its attached `<id>__stop_loss` / `<id>__take_profit` legs
  that name it as parent; an Unknown answer keeps them all and is never resent.
  `110001` still leaves listed rows for the order read, since it may be a fill.
  Unknown includes a parseable HTTP 5xx body with a `110001`/`170213` row: the
  [error codes](https://bybit-exchange.github.io/docs/v5/error) and
  [batch cancel contract](https://bybit-exchange.github.io/docs/v5/order/batch-cancel)
  give no guarantee that an absence code overrides a server error (TEAL-300).
  An id with no row or kept copy is refused NotSent unless
  `CancelOrdersWithSymbols` carries `own_orders`, and is otherwise never guessed
  onto a symbol: "Open orders are still loading" while the store's orders are
  unloaded, otherwise "isn’t among your open orders".
- **A stop and a take profit from one fill end together (TEAL-1550, live 2027-01-01, linear).** Cancelling either by
  its ID ends both, and neither Amend Order (same price, one tick away and back, size) nor Set Trading Stop with
  `"0"` parts them; an amended size changes both. Bybit's rows never name the pair: both have the same `createdTime`,
  symbol, side and size. So a cancel first adds the half that stays again through Set Trading Stop, as an order of its
  own with a new ID, and is sent only after Bybit accepts that (`src/trading/pair.rs`). Refused or unanswered, nothing is
  cancelled. An unknown creation time counts as a pair. A size change of a paired half is refused, and a price change uses
  Amend Order alone. The cancel answer names every order Bybit ended: a half missing from our list of kept ones is told.
- Protective-edit proof pages can contain ordinary orders without a trigger
  source. The edited/cancelled stop still requires its exact known `triggerBy`;
  missing/changed target evidence fails the proof. A live or executed old stop
  ends the edit without a replacement, and other failures get one final orderId
  read before the replacement (exactly one stop; see `write-plan.md`).
- Private reconnects require the existing correlated auth/subscription handshake
  and REST snapshots. A timeout/transport failure is not proof of a rejected
  order; retain the existing identity-based reconciliation before retrying.

## Unknown public topics

A public `success:false` frame whose `ret_msg` reads `handler not found, topic:<topic>`
(an expired dated contract's ticker still in the catalogue, TEALSTREET-NEXT-EW1)
retires each named topic the feed currently wants: it is unsubscribed, not
replayed on that category's reconnects, and reported once as a warning. The warning
uses a stable message across symbols, with native text in `venueMessage` and the
operation in `op`, so unavailable topics group together. A repeat
refusal of a retired topic is not reported. A refusal naming no wanted topic stays
an error.

A retired topic lasts as long as the catalogue keeps its market. When a completed
market refresh drops the market, its retired topics go with it, so a later
refresh that lists it again (a relisted perpetual) subscribes afresh. While it
stays listed, its retired topics stay retired rather than being refused again on
each refresh. The retired set is therefore bounded by the current catalogue's
topics. An open book, chart or trades view on a market the catalogue no longer
lists is never subscribed: it waits, unsubscribed, until a refresh lists the
market again, so a dropped contract is never refused once per refresh.

Before publishing a catalogue or synchronizing public interests (including after
sleep/reconnect), native derivative `deliveryTime` expiry removes delivered dated
futures from the market and ticker tables and cached ticker seeds. A delivered
option instead goes inactive in its market slot (see Option listing below) and
leaves the listed catalogue, so it no longer streams.
Open book, candle and trade views therefore cannot restore those subscriptions.
A stale refresh still listing the delivered row cannot reintroduce or reactivate it. Expiry uses
the existing calibrated protocol clock; no polling or additional requests are added.
Contracts without usable native expiry keep the unknown-topic retirement behavior
above. Perpetuals and contracts whose delivery time is still ahead keep streaming.

## Option listing (TEAL-425)

With options enabled, the option listing refreshes while the account runs, with no
restart of the account or the shared public feed:

- at startup; two minutes after the next listed expiry; at most an hour after the
  last listing; and when `fetchOptionChain` opens a chain on a listing older than a
  minute (at most once a minute while listings keep failing). The schedule uses
  the calibrated protocol clock for expiries.
- It walks only `category=option`, as a background read. Perp, spot and inverse rows,
  their metadata and the explicit `refreshMarkets` contract are untouched, so a
  `Shared` public-feed account runs it too; `refreshMarkets` still refuses there.
  A frame-fed engine (the page engine that signs LOCAL and COSIGNED writes) keeps
  its own market rows from its own instrument read, so it runs it as well.
- A scheduled refresh that finds a `refreshMarkets` walk in flight retries a minute
  later; that walk re-arms the schedule when it commits.
- A walk that expires before HTTP preparation finishes releases its context;
  option discovery retries a minute later, including after a retired full refresh.
  Expiry removes public interests before the listing completes, even if it fails.
- Each listed option turns inactive at its own expiry on a separate wake that sends
  no request, so a failed listing's one-minute retry never delays it.
- An option-only walk leaves delivered dated futures in place: they leave on the
  interest syncs and reconnects above, as before, because removing a non-option
  row would close every shared-feed client on the option schedule.
- Rows merge in place (`safe_cex_engine::option_listing`): a listed row keeps its
  slot, a new one appends, and a row the listing dropped, or whose expiry passed,
  stays inactive with its terms, so positions, orders and history keep resolving
  it. Slots are never reused in a session. Chain listings skip inactive rows,
  including when a ticker response still contains an expired symbol.
- An empty or failed listing changes nothing and retries a minute later; `refreshMarkets`
  likewise refuses an empty option listing once the session has listed any option,
  even an already expired one, rather than expire every option. A catalogue with
  options but no other rows still lists options. A
  `refreshMarkets` arriving mid-walk supersedes it and lists every category.

## The account's margin mode and type at start (TEAL-1463)

`/v5/account/info` comes first, because the wallet and settle coins to read depend on it.
No answer, a 5xx in which Bybit names no reason, and Bybit's own 10000 (server timeout) and
10016 (server error) leave both unknown: the read is made again after 5 s, doubling to 60 s.
So does a rate limit (10006, 10018, 429), and a 403 without a code: Bybit's ten-minute IP ban,
which asking sooner can prolong, or a blocked country. Those wait `venue_rate_limit_pause_ms`
if that is longer. "Bybit could not read this account", with the first reason, is said once
until the read is answered. Until one is answered nothing of the account loads (private feed,
wallet, orders, positions), so the notice says that rows may be missing. Orders and cancels are
still sent: they carry neither the mode nor the type. A leverage answer names the margin mode,
so during the first read it waits for it, 5 s at most, and after a failed one it is refused.
A refused key ends the start. Any other refusal is final and the account starts on cross margin
and UNIFIED.

## Market list on a slow link (TEAL-119)

Startup keeps every finished Trading page of the instrument list. A page with no answer
(timeout, cut connection, 5xx, rate limit) is asked for again from the last good cursor by
the same engine; other product types and account reads are unaffected. A full 1000-row
page times out at 45 s and is asked for with a quarter of the rows, down to 50; those
smaller pages get 65 s each. The two fit, with the retry pause, in the 120 s without a
finished read after which the worker starts over (a new engine asks for 1000 rows again), so
keep their sum below that. Spot sends no `limit` or cursor: its one read has nothing to
shrink and keeps the 90 s discovery window.

This differs from the TypeScript reference on purpose: `fetchTradingMarketsResponse` reads
Trading as one 1000-row page, follows no cursor, keeps nothing and retries once.

Pages read at different times are published only if the paging proves one list: each page
has rows, its cursor moves on, and it repeats no symbol already held. A resumed page that
fails this, or a refused cursor, drops every page and starts the list over. Until the last
page arrives nothing is published, so a partial list is never reported as complete.

Bybit's docs do not say whether a cursor survives a change of `limit`; that is unverified
live, and the check above is what makes it safe.

## Balance between wallet events

Bybit's `wallet` and `position` topics push on fills, fees and transfers, never on
mark moves. While a position is open (and for 30 s after), positions and the wallet
are re-read over REST every 5 s tick; flat accounts keep the 60 s safety reconcile.

- PnL: a linear position's unrealized PnL moves from the mark its row was valued
  at to a ticker mark observed strictly after that row (a REST row dates from when
  its read was sent). Rows without a valid positive `markPrice` keep the venue's
  PnL and contribute no mark adjustment to `free`, including USDC rows. Inverse,
  option and HyroTrader rows also keep the venue's figure.
- Base: when a wallet arrives (and once positions have loaded), each open row's
  PnL and mark are captured as that wallet saw them. A positions read sent within
  1 s of a REST wallet read and landing after it recaptures its own rows at the
  read's own marks and PnL (never a later tick); a push is newer than any read in
  flight and keeps its own. A USDC row valued at the store's ticker dates from its
  arrival, so it is never recaptured. A wallet pushed before positions loaded takes
  its base from the first positions read; rows a snapshot removed leave the base. A position opened after its wallet joins the
  base at its first mark and PnL.
- `total` is equity less the captured PnL of the same rows `upnl` covers, so
  `total + upnl` is the wallet's equity when it arrives and no later read moves
  `total`. Before positions load, and on HyroTrader, it stays `equity − PnL`.
- Unified `free` carries the mark adjustment of the remaining open linear
  contracts since capture. On a size increase, the existing contracts retain their
  adjustment and the added contracts start at the new row's valuation mark; later
  marks apply to the combined size. A reduction retains the remaining size's
  proportional share, and a close or side reversal drops the old adjustment.
  These rules apply to position pushes and REST rows alike. Missing anchors drop
  the adjustment; a later anchored row starts at its own mark. Fills' realized
  PnL, fees and margin changes wait for their wallet push or the next successful
  wallet read (scheduled every 5 s while open); network delay or failure can extend
  that wait. They are not inferred from a size change. If that push
  beats the fill's position frame, `total` keeps the closed row's PnL until the
  next successful wallet read. Classic and coin-only `free` and
  `used` wait for the next wallet.
- A wallet push drops any wallet read still in flight, so an older read never
  overwrites it.

## Spot free balance per coin (TEAL-1293)

`bybitspot` publishes each coin of the unified wallet at `balance.currencies` (`total`, `used`,
`free`), from the wallet read and every wallet push. Other Bybit engines publish none, so perp
sizing never reads a coin row as margin. `free` follows
[Bybit's wallet docs](https://bybit-exchange.github.io/docs/v5/account/wallet-balance):

- `walletBalance - locked`, where `locked` is what resting Spot orders hold.
- Isolated margin also subtracts `totalPositionIM`, `totalOrderIM` and `bonus`.
- Cross and portfolio margin with margin in use (`totalInitialMargin` not 0): no more than
  `totalAvailableBalance` in that coin, at the wallet's own `usdValue / equity`. This can offer
  less than Bybit would take. A coin that backs no margin is not limited this way.

A figure Bybit did not send makes `free` and `used` NaN, which hosts read as unknown. It is never
0. Nothing is published before a whole wallet read, because a push may name only the changed
coins and a coin missing from the list reads as not held; a push that overtakes that first read
asks for it again. A classic account's contract wallet holds no Spot coins, so it publishes none.

## Amend acknowledgements (TEAL-226)

Before a Partial TP/SL edit, the guard still requires the captured order (apart
from its update time), zero execution, and a positive position on the protected
side. Frame-fed readiness checks these again after each HTTP read; its native
order proof also checks quantity, trigger, source, position index and Partial
kind. Changed or triggered originals end the command without a mutation or an
automatic retry and ask for a refresh. They carry `PROTECTIVE_AMEND_REFUSED`
with `invalidInput` / `notSent` for warning presentation (TEALSTREET-NEXT-EQT,
TEALSTREET-NEXT-EYP). Missing proof stays a network failure; these guards do not
infer that a missing position actually closed during a reconnect.

A `/v5/order/amend` ack (`retCode` 0) only means Bybit accepted the edit, so on
every variant it answers the command and moves no row. Amending an order's
price, size or trigger, and clearing an attached `stopLoss`/`takeProfit` (an
amend to `0`), both ask for an order census (a reconciliation snapshot on
HyroTrader). The census goes out 250 ms after the last ack, past the replica lag
a write can leave, and one confirming census follows 2 s after it, for a replica
that lagged past the first: frames never remove a cleared leg. A burst of acks
shares both, so it costs two reads. That census and the private
order frames are the only things that move order rows or their legs, under the
existing census ordering: the fresh-row merge and the engine's per-symbol refusal
keep anything written after the census went out. Frames keep master's rule: they add or
update rows and never remove a leg, since a delayed frame could otherwise remove a
newer one. A cleared leg goes when the census lands.

Those times are when the ask goes out. An engine that owns its rows, which HyroTrader's
always does (it has no frame-fed page), reads then. A HyroTrader source asked from
outside (`RefreshOrders`) also reads at once, but starts such a snapshot no sooner than
1 s after its previous one: HyroTrader publishes no rate limit, and a snapshot is three
reads. Asks waiting together share one snapshot, always one started after them
(TEAL-1061; it used to answer without reading, leaving the change to the 5 s poll).

The census belongs to the engine that owns the rows. A frame-fed page engine makes no
census itself: it emits `orders.refresh`, and its data source (the LOCAL worker or the
hosted server) makes the read. A page-side read removed a cleared stop only until the
source's next frame, such as the parent's own amend, put it back (TEAL-1054).

Clearing a leg its parent no longer has answers `10001` "order not modified". A clean
2xx answer of exactly that is not yet a cancel: the command waits for one read of the
parent by id (`/v5/order/realtime`). It is done only if that shows the open parent
without the leg. A leg still shown, a parent not open or not returned, or a failed read
ends it `unknown`, never done (TEAL-1061). That read moves no row, on a page or a source: the same
censuses then remove the leg, or keep it if Bybit still lists it. A clear refused because the parent is
gone stays an error and asks for the censuses too.

On Linear the amended price usually shows from its private frame. Demo,
HyroTrader and Brazil have no reliable private order stream, so they show it one
REST round trip after the ack, when the census lands, instead of at the ack.

## Bybit REST write pacing

Ordinary writes share the engine's mutation release domain across commands.
Single writes have a 200ms floor, restoring the legacy transport's five-request
budget. A plan using create-batch or cancel-batch also shares a batch floor of
120ms per order in its largest batch, so a full ten-order batch keeps 1200ms:
Bybit counts orders within a batch, so two commands cannot each release ten
orders in the same second. Charging every batch the whole 1200ms paced a burst
of one-order placements (each a one-order create-batch) at one per 1.2s, which
users saw as DELEGATED capping their clicks (AGT-124); they now run at the 200ms
single-write floor. A floor is set by the batch just released, so small batches
followed at once by a full batch can briefly exceed a 10/s budget; Bybit then
refuses only the excess orders with native `10006`, a known rejection. Single-order
fallbacks in a batch plan share that plan's floor; an unrecognised batch leg is
charged the full 1200ms. Existing per-plan batch waits remain; unrelated reads
and history's separate pacing remain unchanged.

The floors advance only on actual engine Claim release, not queueing or a
response. Held work retains its original owner, credential, deadline and
release-time fences. No venue timer, shadow queue, extended deadline or
rate-limit resend is introduced. A validated native `10006` is a known
`rateLimited` / `rejected` refusal, including on the LOCAL Demo worker path.
The known-refusal exception first validates both nested result objects; duplicate,
mistyped or unknown fields remain unproven even when lossy ID extraction is empty.
Accepted batch IDs remain accepted when another item is rejected. Neither
a known rejection nor Unknown grants a resend. Contradictory rows/IDs, malformed
replies, ambiguous HTTP statuses, native `429`/`10018`, and protective edits that
may already have cancelled a stop retain Unknown and Open Orders guidance.
This per-engine budget cannot account for another app or engine using the same UID.

Create-batch may acknowledge a reduce-only peer resize alongside the new order.
Any order whose fill shrinks the position does this, reduce-only or not (live,
2026-12-03: a marketable plain sell listed the new order, then the resized peer).
Immediately before dispatch, the native plan snapshots bounded open, nonvirtual,
same-symbol/same-side reduce-only peer IDs for every create-batch, each with the
request rows that could resize it. In hedge mode only a row closing that leg
counts (Sell on `positionIdx` 1, Buy on 2); an opening row never shrinks a position.
Aligned response/status rows may subtract those known peers; requested echoes
match their targets. Rows left without a client ID are the remaining orders in
the order sent, but only when their numbers are equal: a peer the snapshot missed
adds a row, so the whole reply stays Unknown (TEAL-1350; Bybit's docs show request
order in their example and state no rule). Foreign/duplicate IDs, conflicting echoes,
misaligned arrays, a rejected peer, or a peer without an accepted caller row on
its own symbol and side (nothing else could have resized it) remain Unknown
without resending. The peer
is never a caller result or algo-owned order; its private stream owns its state.
Scope decoding shares the acknowledgement field codec, and duplicate checks
borrow identities before moving caller results. Membership checks copy no ID strings.
**A split close whose later lots find nothing left is done, once that is proven** (TEAL-1350,
`ordinary/close_lots.rs`). One reduce-only market order above the largest order size goes out as lots, at its full
size: cutting it to a position the store may hold too small would leave part of it open. Bybit refuses the lots the
position no longer covers with `110017`, whose words matter:

| Bybit's words | Proves |
|---|---|
| "current position is zero…" | the side is flat: done, and no further batch goes out |
| "…same side with current position" | the same, but only on a market known to be one-way; a hedged one holds both sides, so it is read like the next row |
| "orderQty will be truncated to zero" | nothing: also sent while the position is open and other reduce-only orders cover it |

Recorded live 2026-12-29 (linear, one-way): four half-position lots gave two accepted and two "truncated to zero"; so did
a second reduce-only limit beside an open, fully covered position. The other two texts are recorded for single orders
only, and hedge mode not at all. After "truncated to zero", or words not listed, the rest is sent as usual; one second
after the last answer (the list lags the fills) `/v5/position/list` is read for the symbol, within five seconds. Only that
side's own readable row at size 0 (or, one-way, a position on the other side) makes the close done, and a newer stream
frame that shows it open wins, also after the account's own position read has landed in between. Anything else, any other refusal, or no accepted lot before the first refusal is reported
as for any split order; only when a later batch is refused for another reason does the headline name that reason
instead of the first `110017`. Hyro and Spot are not included.
This follows Bybit's documented [reduce-only resizing](https://www.bybit.com/en/help-center/article/Reduce-Only-Order?category=5f2fb74e9c8b771130).

## Browser reachability and beta gates

Hyro is admitted in development and preview by the existing metadata. Production
availability and mobile remain disabled, and transport defaults are unchanged.
HTTPS pages cannot use the separate simulator's
plain HTTP/WS URLs directly. Prefer Hyro-provided HTTPS/WSS and the required CORS
and WS-origin configuration. A Tealstreet TLS relay is a separate, conditional
proposal, not enabled by this SDK change. TLS to a relay does not encrypt a plain
HTTP/WS relay-to-simulator hop.

The default challenge deployment uses HTTPS and REST-derived WSS URLs. Before
expanding beta, verify authenticated REST CORS and private-WS Origin acceptance
from each app origin with provisioned challenge keys. Overrides and the separate
demo deployment require their own browser-safe route. A credentialed beta smoke
pass must cover validation, snapshots, chart/orderbook hydration,
market/limit/conditional orders, chase/cancel-replace races, close, leverage,
TP/SL/trailing and reconnect. Synthetic tests do not certify that live contract.
The SDK emits opt-in `ws-diagnostic` events for Hyro and every Rust venue:
`{ venue, channel, direction, message }`, with sanitized text for public/private/
business sockets. Enable `setWsDiagnosticsEnabled(true)` in the exchange's realm
or send the existing `__workerConfig.wsDiagnosticsEnabled` worker setting. The
default is off. Fields and values are both allowlisted: only closed protocol/
status/error enums, bounded integers and success booleans survive. Free-form
IDs, topics, scalar data, messages and nested echoes become fixed placeholders.
Connection URLs, headers and binary contents are omitted. `WsDiagnosticEvent` is exported from
the SDK, and the worker posts `{ op: 'ws-diagnostic', data: [event] }`.

Account UX, consuming that event in the web Requests Log, and the beta user
document belong to the NX web workstream. Production promotion requires separate
approval after reachability and that smoke pass are accepted.

## Closed-history lifecycle evidence

Transaction-log rows with an execution reference retain optional native decimal
strings `positionAfter` and `executionQuantity` beside `tradeId`. They preserve
signed post-event position size and exact execution quantity. Missing, empty or
invalid evidence is omitted, never converted to flat. A source event whose
explicit cash flow and fee are zero (an opening maker fill with no fee, for
example) retains one balance-neutral `other` record, income 0 and `tranId`
suffix `:position`, so its position evidence is not lost. Existing financial components, signs
and identities are unchanged.

The SDK joins these facts to executions, validates their quantities using decimal
arithmetic, and independently establishes the initial position size. This keeps
an add and partial close of a pre-window position from becoming a round trip.
Income history retains its existing read-only cursor, owner and pacing path.
The source contract is [Bybit's transaction log](https://bybit-exchange.github.io/docs/v5/account/transaction-log).

## Order-history terminal retention

The default `/v5/order/history` walk keeps the caller's full range and existing
seven-day paging for filled orders. The additional `Cancelled`, `Rejected` and
`Deactivated` passes clip the lower bound to the last 24 hours on the calibrated
protocol clock; an older range skips these passes. Explicit upper bounds remain
unchanged, including valid future end times. Existing seven-day splitting still
applies, and wholly-future slices are omitted. This matches the
[V5 order-history retention rules](https://bybit-exchange.github.io/docs/v5/order/order-list)
and prevents an unavailable terminal slice from refusing the default history.
Terminal bounds use the shared integer wire-timestamp conversion after clipping;
fractional calibration, default query bounds and scheduling clocks are unchanged.
Caller deadlines, read-key selection, pacing, cursors and partial-row markers
remain shared with the original walk.

A successful order-history result whose effective start precedes that 24-hour
boundary at completion (including time spent fetching pages) carries
`incompleteReason: "retentionLimit"`, including an empty result.
The diagnostic names the unfilled `Cancelled`/`Rejected`/`Deactivated` population;
older filled orders still return. Omitted starts use V5's seven-day default before
the supplied end (or now). Ranges still inside retention at completion retain
their usual completeness.
A failed later page preserves its more specific incomplete reason.
Frequent reads while an authenticated engine exists can collect those terminal
rows before expiry. This does not recover expired rows or provide durable capture
while no engine is running; deeper backfill cannot close that retention gap.

## Later-page history failure diagnostics

Closed-PnL and query history capture their closed native operation when binding
an owned read. If a later page fails after accepted rows, the original result
remains incomplete with reason `laterPageFailed`. Its existing command-attributed
marker also carries `historyOperation`, `historyFailureKind`, and an optional
allowlisted `historyVenueCode`; unlisted native codes become `other`. Messages,
URLs, cursor tokens, credentials and row values are not diagnostic metadata.
The non-default engine feature `history-page-diagnostics` is enabled by Bybit;
other families do not opt into these additional native fields.

The browser host and SDK completeness helpers retain those facts as optional
`failure: { operation, kind, venueCode? }` beside the positive incomplete marker,
through mapping and worker/hosted JSON. This distinguishes a closed-PnL failure
from an auxiliary order-history failure without treating a retained prefix as
complete coverage. An earlier missing-coverage reason remains authoritative;
first-page failures and serialization failures still reject. These diagnostics
do not change requests, deadlines, retry policy, pacing or writes.

## Private auth refusal without a code

Bybit refuses every private-WS `auth` with `success:false` and no code, live and
Demo alike, so its words decide (probed 2026-12-16):

- "Params Error" means the `expires` lapsed. Bybit checks it before reading the
  key, so it says nothing about the key, even on a re-auth signed on Bybit's own
  clock. An auth signed before a frozen page or a stalled relay arrives that way
  (TEALSTREET-NEXT-ERM: an iOS freeze held it ~20 s against a 10 s expiry;
  TEALSTREET-NEXT-ERT: Demo pages waking from sleep). It is
  `stream.unavailable` at warn while the clock read and reconnect re-auth. The
  third refusal in a row is reported once at error, still as
  `stream.unavailable`, so a stream that stays down is never silent. A key that
  is truly bad is still refused by REST with its code (10003).
- "API key is invalid." is `auth.rejected` at once, with kind `authInvalid` and
  no `venueCode`.
- Any other code-less refusal is `stream.unavailable` at warn until it becomes
  `auth.rejected`. That happens when the read after the previous refusal answered
  with Bybit's time (each refusal consumes that read, whichever product's traffic
  was selected when it settled), or on the third such refusal in a row whatever
  the reads did: a failed read re-auths on the same clock, which is no evidence
  against the key.

Each code-less refusal's event carries `authRefusal` (`lapsed`, `keyInvalid` or
`unrecognised`), never the key or account. safe-cex tags it `auth_refusal`, so
Sentry tells the cases apart without reading the venue's words.

An accepted auth resets the count. A refusal carrying a code stays
`auth.rejected` at once, with its `venueCode`. HyroTrader keeps its own
handshake rules below.

## HyroTrader auth refusal during admission

A current, correlated `auth` acknowledgement with explicit `success:false` that
refuses the key is the account's key rejection: `auth.rejected`, kind
`authInvalid`, "HyroTrader rejected your API key…", as a REST 10003 already is.
Live Hyro (2026-12-01) sends no code for it:
`{"conn_id":"…","op":"auth","req_id":"<the sent req_id>","ret_msg":"invalid api key","success":false}`,
so the key denial is native `10003`, or no code field and exactly that text. A
null, malformed or conflicting code keeps the denial uncertain, and the reply must
still echo the current request ID. `venueCode` is reported only when the frame
carried one. Until TEALSTREET-NEXT-EC3 only a coded 10003 was typed, so every
live refusal was an untyped `stream.unavailable`: a network badge on the web and
a Sentry error. `auth.rejected` gives the web's HyroTrader challenge-key message
and a warning. Hyro also refuses an unchanged valid key whose challenge was
disabled, so the text points at the challenge, credentials are not deactivated,
and the hosted `reason_class` for Hyro 10003 stays `unknown` (`envelope.rs`).
Hosted admission refuses that attempt promptly without changing resident
ownership or authorizing any write. Raw reply text is not copied.
Other denial texts, missing/null success, other codes, subscription responses,
stale request IDs and transport/handshake timeouts retain their existing
uncertainty and retry behavior.

## Execution-history fees

Historical fills preserve the signed `execFee`: positive is a cost and negative
is a maker rebate. The transaction-log income row uses the opposite cash-flow
sign. Missing, empty or invalid execution fees stay absent; an explicitly
reported zero remains zero. Timestamps, pagination and order identity are unchanged.

## Stop-entry brackets (AGT-115)

A trailing stop, and a stop/take-profit that closes a covering position, go to
`/v5/position/trading-stop` with only their own price, so attached legs were dropped (both
live, 2026-11-21). `plan_place` (and `hyro_stop`) now refuse those routes when the order
carries a non-zero leg, failing the whole command before any write with the engine's shared
`stop_entry_legs_refusal` copy (`HyroTrader` names Hyro). The check sits at the routing point,
so it sees the same position the route does. A stop with no covering position goes through
order create and keeps its legs (live: a `__stop_loss` row came back), as does `conditional`.

## Attached stops are order-scoped (TEAL-478)

A linear or inverse entry that carries a stop-loss or take-profit sends `tpslMode: Partial`
with `slOrderType`/`tpOrderType: Market`, and every split lot carries its own legs. Without
`tpslMode`, Bybit applied the attached stop Full: on mainnet (2026-12-09, DOGEUSDT one-way) a
150 entry with SL 0.044 and a 150 add with SL 0.046 left one `StopLoss` for 300 at 0.046, so
the add moved the first entry's stop. With `Partial` the same pair left two `PartialStopLoss`
orders, 150 at 0.044 and 150 at 0.046 (BTCUSD inverse alike). A resting entry gets its leg
only on fill, and a fill's leg is a Partial position stop, so later edits take the Partial
stop path (`plan_partial_stop_amend`; TEAL-159).

A trigger entry carrying a stop is listed with `stopOrderType: Stop` and the leg's own `tpslMode`
(live 2026-12-27, TEAL-1286). `map_order` keeps it an opening `Conditional` with the stop as its
leg; only a closing row's `tpslMode` marks a position TP/SL. Its fill creates a `PartialStopLoss`
for the filled size, and a part-filled limit entry has one for the filled part. The position's own
`stopLoss` stays empty. HyroTrader's rows were not measured and keep their earlier reading.

Spot keeps its own attached-leg fields, and HyroTrader keeps first-and-remainder Full legs:
the Hyro simulator ignores `tpslMode` and still replaced the first stop with a 300 one at 0.046.

A caller can ask for the opposite with `attachedStopScope: 'position'` (TEAL-644, Auto stop
loss): the legs then go without `tpslMode`, so Bybit applies them Full and each fill replaces the
side's one whole-position stop, and a split brackets only the first lot and the remainder, as
HyroTrader does. Absent or `'order'` keeps the Partial legs above; spot and HyroTrader ignore it.

## Normalized stop scope (TEAL-528)

Protective derivatives orders carry `extra.stopScope` as their lifetime: both
`Full` and `Partial` position TP/SL are `position` and cancel when the position
goes flat. Their quantities stay distinct: Full closes the position, while
Partial retains its sized quantity. `closeOnTrigger` supplies reduce-only intent,
not whole-position size; only Full mode or zero-quantity protection normalizes as `close`.
Native standalone conditional stops are
`standalone`. Virtual attached legs retain their parent's position lifetime.
HyroTrader's private `order` push has no `tpslMode` or `createType`, though its REST rows do (live
2026-12-23, TEAL-972). There `stopOrderType` names the mode: `StopLoss`/`TakeProfit` are Full and
`PartialStopLoss`/`PartialTakeProfit` are Partial, so a whole stop stays at amount 0 on every push.
A TP/SL row with a missing or unrecognized mode, or a HyroTrader row, leaves
the scope unknown. The order frame preserves this field for the enforced-risk
walk, so a position stop cannot protect an entry that fills after a sized stop
has flattened the position. See Bybit's [trading-stop contract](https://bybit-exchange.github.io/docs/v5/position/trading-stop).
The TS reference adapters (`bybitStopScopes` in `packages/safe-cex/src/__tests__/reference/bybit`)
normalize the same scopes, and `enforcedRisk.bybitStopScope.test.ts` feeds their rows to the gate.

Measured live 2026-12-14 (XRPUSDT, one-way, TEAL-575/TEAL-587): a reduce-only market close
larger than the position flattened it, and in the same millisecond Bybit deactivated with
`cancelType: CancelByTpSlTsClear` the `PartialStopLoss` a filled market add's attached stop
became, a Partial stop set through trading-stop and the Full `StopLoss`. A standalone
reduce-only `Stop` survived, as did both resting limit buys, one of them still carrying its
attached Partial stop: an unfilled entry's stop is an order attribute until it fills.

## Partial position-mode switch

The switch request always names linear USDT. `/v5/position/switch-mode`
answers retCode 0 with "Partial symbols switched successfully, excluding
symbols with open orders or positions." when some of those symbols kept their
old mode. The reply names none, so the engine treats the linear USDT symbols
it sees with a working order or a non-zero position as kept.

- A frame-fed engine (LOCAL page, COSIGNED, DELEGATED) sets and holds the new
  mode only on the symbols that moved. A kept symbol keeps the mode it had,
  and its data source keeps speaking for it, so a later order or stop edit
  there sends that symbol's own `positionIdx`. In TEALSTREET-NEXT-ETK a stop
  amend sent `positionIdx` 1 to a one-way symbol and was refused with 10001.
  An already-set reply (110025) leaves out the same symbols, because it proves
  nothing about the ones Bybit would skip.
- A keyed engine re-reads positions, and reads each flat symbol's mode before
  its next write, as it does after any switch.
- The command succeeds. Its command error names the kept symbols (the first
  five, then a count) and why, in place of Bybit's own text
  (TEALSTREET-NEXT-E5Z). A Warn notice would only reach the app's log, not a
  toast.

## No stop-loss on an order (TEAL-963)

Bybit sends an order's `stopLoss` as `""` or `"0"` when it has none. The mapper marks
that row `OrderExtra::stop_loss_absent` (ORDERS trigger-word bit 19), and the frame
reader publishes it as an own `stopLoss: undefined`, which Max loss per trade's venue
read takes as "this entry has no stop" rather than "not reported". An absent field, a
priced stop (which becomes the `__stop_loss` leg) and every HyroTrader row stay unmarked.
The writer never sends the bit beside a stop price or a working `__stop_loss` leg: a
clearing frame may be an older one, and only a census removes the leg. It covers Bybit linear, inverse, spot, Demo and
the `paper` venue, which share this mapper. Web's `orderWithStopEvidence` read the same
fact from `info.stopLoss`, which Rust rows do not carry.

## HyroTrader: no causal open-orders read (TEAL-1006)

`refreshes_orders` stays false for HyroTrader. It publishes no API documentation, so nothing says
its `/v5/order/realtime` lists every conditional and position stop, or how far a read may lag a
write. Bybit's own documentation does not speak for Hyro's simulator, which already differs from it
in the rows above. Its snapshots keep publishing rows as before.
