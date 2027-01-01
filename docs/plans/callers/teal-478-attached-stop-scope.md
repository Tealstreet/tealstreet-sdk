# Attached-stop scope per venue (TEAL-478)

An entry carrying `stopLoss` (or `takeProfit`) may get a stop that covers only that order, or one
that covers the whole position and replaces the stop an earlier entry set. On a whole-position
venue, a tight-stop add moves a wide-stop entry's stop.

## Change

Bybit linear and inverse entries now send `tpslMode: Partial` (with `slOrderType`/`tpOrderType:
Market`) and put the legs on every split lot. Before, no `tpslMode` was sent and Bybit applied the
leg Full. See `sdk-rs/venues/bybit/README.md` (Attached stops are order-scoped).

## Callers

Enforced-risk hosts: `attachesStopOnResting(exchangeName, conditional)` in
`packages/script-api-core/src/order/enforcedRiskPlannedStopVenues.ts` (TEAL-465) says, per venue
and resting kind (limit or trigger), where the gate may send its named stop attached to a resting
entry (the book's `attachedStopOnResting`). It replaces NX's local `ATTACHED_STOP_ON_RESTING` in
`apps/web/src/order/enforcedRiskGate.ts`, with the same entries. A venue is listed only when it is
measured atomic **and** order-scoped below; anything else keeps refusing `restingNeedsStop`.
Admitted for resting LIMIT entries (NX #11356, TEAL-478): hyperliquid, bitunix, blofin, kucoin,
mexc, lighter, and bybit and bybitinverse since 2026-12-13, when every engine that sends Bybit orders carried this
change. `attachedStopHeldBy` beside it lists where auto stop loss cannot move such a stop later (TEAL-1004). A trigger (stop) entry is
admitted on Bybit linear only; see "A stop on a trigger entry" below.

Not admitted although order-scoped: Bitget (one venue name for UTA and classic accounts; classic
`presetStopLossPrice` is untested), ApexOmni (`GET /v3/open-orders`, which the SDK reads, does not
list untriggered attached stops, so the gate would see the filled position as unstopped), Backpack
limits (split bracket), bybitdemo and lighter-robinhood (no live run).

## Per-venue results

Live on mainnet 2026-12-09 with team test keys, each run cleaned up to no position and no orders.
Protocol: entry with SL1, add with a different SL2, then read every open stop. "Order-scoped" means
two stops remained (Q1 at SL1, Q2 at SL2); "position" means one stop for Q1+Q2 at SL2. In every
tested venue a resting limit entry had no live stop before it filled. Partial fills were not tested.

| Venue | Atomic | Order-scoped | Evidence |
| --- | --- | --- | --- |
| Bybit linear/inverse (after this change) | yes | yes | DOGEUSDT 150@0.044 + 150@0.046: two `PartialStopLoss`, 150 each; BTCUSD 5+5 alike |
| Bybit linear (before, no `tpslMode`) | yes | no | one `StopLoss` 300@0.046, same order id resized; position `tpslMode` Full |
| HyroTrader | yes | no | `tpslMode: Partial` ignored: one `StopLoss` 300@0.046 either way |
| Phemex | yes | no | one `<acct>_DOGEUSDT_1_SL`, qty 0 (whole position), moved 0.044 to 0.046; no per-order field documented |
| Bitget (UTA) | yes | yes | DOGEUSDT 120@0.0438 + 130@0.0457: two `tpsl` rows, first id unchanged |
| Bitunix | yes | yes | 120@0.0438 + 130@0.0457: two TP/SL rows on the position, slQty 120 and 130 |
| BloFin | yes | yes | DOGE-USDT 0.2@0.04381 + 0.1@0.04573: two tpsl orders |
| KuCoin futures | yes | yes | DOGEUSDTM 2@0.04374 + 1@0.04566: two stop orders |
| MEXC futures | yes | yes | DOGE_USDC 20@0.04358 + 10@0.04553: two stops, `profitLossVolType` SEPARATE |
| Hyperliquid (`normalTpsl`) | yes | yes | DOGE 260@0.043846 + 240@0.045721: two Stop Market, `isPositionTpsl` false |
| Backpack (market entries) | yes | yes | DOGE_USDC_PERP 250@0.04365 + 230@0.04560: two triggers, each `relatedOrderId` its entry |
| ApexOmni | yes | yes | DOGE-USDT 150@0.0437 + 100@0.0457: two STOP_MARKET legs (`isPositionTpsl` true, own sizes) |
| Lighter (limit entries, OTO) | yes | yes | DOGE 250@0.043501 + 250@0.045479: two stop children; an amount-0 child takes its parent's fill |

Not live-tested:

- Bitget classic accounts (`presetStopLossPrice`): no classic test key.
- Bitrue, WEEX, Coinbase perpetuals: no test key.
- Split-bracket venues (AsterDEX, Backpack limit, Binance, BingX, GRVT, Kraken, Lighter market,
  OKX, Paradex) are not atomic: the SDK places reduce-only legs sized to the entry after it.
- Orderly and WOO send a `POSITIONAL_TP_SL` pair (`CLOSE_POSITION` children), which is
  whole-position and, on Orderly, rebuilds the existing pair. Not atomic, not order-scoped.
- Crypto.com, Derive, Polymarket, TxFlow refuse attached stops.
- Paradex refuses them on a limit that may rest (`refusesRestingEntryLegs`, TEAL-1181).

## A stop on a trigger entry (TEAL-1286)

A trigger entry waits for a price and then opens a position. Live on mainnet 2026-12-27 with team
test keys, cleaned up to no position and no orders of the test. A venue is admitted only if the
stop is atomic, order-scoped and covers a part fill. **Bybit linear is the only one admitted**, with
Auto SL on and off.

| Venue | Live result | Admitted? |
| --- | --- | --- |
| Bybit linear | listed as `stopLoss` on the entry's row; kept through edits of the trigger and the size; on the fill, a reduce-only `PartialStopLoss` for the filled size, created in the same millisecond | yes |
| BloFin | stop listed on the first read after the fill; an entry of 0.2 on top of 0.1 got a stop of 0.2 | BloFin documents that attached TP/SL are not in effect while an order is partly filled, and are cancelled if the rest is cancelled |
| OKX (isolated margin) | the same: an entry of 0.2 on top of 0.1 got a reduce-only stop of 0.2 | OKX documents that the stop is placed once the order is filled completely; our adapter also refuses the shape before sending |
| Phemex | stop listed on the first read after the fill, quantity 0 | whole position, as with its limit entries; our adapter refuses opening triggers |
| Bitget (UTA) | order accepted, `stopLoss` stored empty, position left without a stop | the venue drops the stop without an error, so the adapter's refusal must stay |
| Hyperliquid | refused: "Main order cannot be trigger order." | the venue does not support it |

On Bybit, BloFin, OKX and Phemex, cancelling the entry before it fired removed its stop too. The BloFin run
used our adapter; the others were direct API calls. No trigger entry was run through a part fill, so
those two rows rest on the venues' documentation. BloFin's limit entries follow the same rule, measured
below.

### BloFin and OKX limit entries follow the same rule

BloFin, mainnet 2026-12-27, thin USDT perpetuals, isolated margin, direct API calls with the fields our
adapter sends for a limit entry with a stop. Each run was cleaned up to no position and no orders.

- **While partly filled:** the entry's row still shows its stop price, but the venue's stop list is
  empty: no stop is listed for the filled part. The price was not run through the stop.
- **Rest cancelled:** the filled part keeps no stop.
- **Rest filled:** one stop is listed, for the entry's whole size.

So BloFin's `limit: true` in `attachesStopOnResting` holds for an entry that fills whole, not for the
filled part of one that is still resting or was cancelled.

OKX, from its documentation only, not tested: `attachAlgoOrds` on a limit entry is placed once the order
is filled completely, the same rule. Our adapter does not send it for limits; it places separate
reduce-only legs, which are not atomic, so OKX is not in the table either way.

Not tested, so not admitted: Bybit inverse, HyroTrader, Bitget classic accounts, and every other venue. Bitunix, Lighter, MEXC and KuCoin are refused by our
adapters (`stop_entry_legs_refusal`, KuCoin's own refusal).

### Bybit linear: how the stop is listed

- **Waiting:** no stop row, and the position's own `stopLoss` stays empty throughout. The entry's row
  has `stopOrderType: Stop` and, because of the stop it carries, `tpslMode: Partial`. The engine reads
  that row as an opening order with the stop as its leg, never as a position's stop.
- **Filled:** the entry ends and the stop gets its own row, `parentOrderLinkId` naming the entry. One
  read in the millisecond of the fill had the position but not the stop row yet; the next one had it.
- **Limit entry, half filled:** a `PartialStopLoss` for exactly the filled half, while the rest went on
  resting with its own. Cancelling the rest left that stop in place.
- **More of it filled:** the same stop row, same `orderId`, grew to everything filled so far; no second
  stop appeared.
- **Position closed:** the stop went with it.

A trigger entry's own part fill was not seen; it uses the same `tpslMode: Partial` legs as the limit
entry. The rows are `sdk-rs/venues/bybit/src/wire_rows/live-entry-stops.jsonl`.

## A resting entry after a take profit flattens the position (round 16)

The gate needs a resting entry to keep its own stop even when a take profit or close flattens the
position first and the venue drops the position's stops. On every venue above a resting entry had
no live stop before it filled, which suggests a flatten cannot remove its stop first; only
Hyperliquid was measured through a partial fill and a flatten:

Hyperliquid, mainnet 2026-12-11 (MEGA, `normalTpsl`, team account), each run cleaned up to no
position and no orders.

- **Partial fill:** a limit buy of 1323 at the best ask (962 resting there) filled 962 at once and
  rested 361. The SL child was listed as a reduce-only Stop Market of **1323** (the order's full
  size, not the filled part), still the resting remainder's child. **Listed is not working
  (corrected by TEAL-1267, below):** this run did not test whether the stop fires.
- **Flatten, then the remainder:** after the remainder was moved below the bid (price-only modify,
  child kept) and the 962 position closed with a reduce-only IOC, the child stayed listed (1323,
  reduce-only) and stayed linked to the remainder. No seller filled the remainder in the next 5
  minutes, so its fill was not observed.
- **Unfilled entry, then a flatten:** an unrelated 310 position was closed reduce-only while a 373
  limit with its SL rested below; the entry and its child were both still resting afterwards.
- A reduce-only trigger larger than the position (1323 against 962) is accepted.
- HL refuses a crossing `modify` of a `normalTpsl` parent ("Post only order would have immediately
  matched") and cancels the parent with its child; the test could not cross the remainder that way.

Not run on the other admitted venues: partial fills need a book thin enough to fill part of one
order, and the Bybit/BloFin keys needed the Tealstreet proxy (BloFin since measured, below).

### Correction: Hyperliquid's attached stop starts only once the entry has filled whole (TEAL-1267)

Mainnet 2026-12-27 (XRP, team account), ended flat with no orders:

- With the entry partly filled, the mark stayed past the attached stop's trigger for about six
  seconds and the stop did not fire. Once the entry had filled whole it fired within two seconds.
- Cancelling a partly filled entry cancelled its attached stop too (seen twice), so the filled part was left
  with no stop at all.
- The list shows the attached stop as `open` from placement on, so a listing cannot tell the two
  states apart.
- A separate reduce-only stop worth less than $10 is accepted and listed, but **rejected when it fires**
  (`minTradeNtlRejected`) unless it closes the whole position: three of $4 closed nothing, $10.50 beside
  $3.20 left the $3.20 open, and one of $8 for the whole position filled. An extra stop beyond the position
  is cancelled (`reduceOnlyCanceled`), and all are when the position closes.

The capability `attachedStopStartsWhenWhole` says so to hosts, and a cancel gives the filled part a
stop of its own first (`sdk-rs/venues/hyperliquid/README.md`, "Cancelling a partly filled entry").

### BloFin: no stop exists until the entry has filled whole (TEAL-1292)

Mainnet 2026-12-27 (thin perps, team account, through the Tealstreet proxy), ended flat:

- Partly filled, the entry's row still shows its stop price but the stop list is empty (3 entries, up to
  about a minute). Cancelling the rest left the filled part with no stop (3 entries).
- Three reduce-only stops of $1.70 firing together all filled; a fourth beyond the position was cancelled and
  nothing reversed. Closing the position by hand cancels them all.
- After a whole fill BloFin lists one stop for the entry's size, as a new order naming its entry.

BloFin carries the same capability, and its cancels run the same engine code
(`sdk-rs/venues/blofin/README.md`, "Cancelling a partly filled entry"). OKX documents the same rule for
attached stops, but the SDK sends OKX separate reduce-only stops for the whole size and a partly filled
entry's cancel keeps them (read from the code, not measured). Other venues' partial fills remain untested.

## A real full-position stop while flat (TEAL-465, design Q8)

`placesRealStopWhileFlat(exchangeName)` in the same module says where a stop placed while the side
is flat may go to the venue as a real order instead of being held as a planned stop. The bar: the
stop still shows in a fresh venue order read taken while the side is proven flat; an id returned by
the place call is not enough. No venue has met it, so the function is false everywhere and a stop
placed while flat stays planned, attached to every opening order on that side.

Probes, mainnet 2026-12-12 with team test keys (NX `apps/web/src/order/CLAUDE.md`, "Real
full-position stops while flat"). Every symbol a stop was sent on was checked flat first. No
opening order was sent, and no probe left a working order.

| Venue | Live result | Status |
| --- | --- | --- |
| Bitget | stop POST refused HTTP 400 `31008` (no position for TP/SL); orders and positions stayed empty | refused |
| Bitunix | position TP/SL with position id `0` refused `30004` (`Position does not exist`) | refused |
| Hyperliquid | a zero-size reduce-only stop returned a client id, but fresh `frontendOpenOrders` and `openOrders` were empty and `orderStatus` answered `unknownOid` | unproven |
| Lighter | the SDK refused a zero-amount stop before sending (`Invalid Lighter order amount`) | unproven: no SDK path, not a venue refusal |
| Bybit, BloFin, KuCoin, MEXC | the authenticated position read was refused by the account's IP allowlist; no stop was sent | unproven |

The shared audit proxy token expired on Dec 8 (TEAL-549); the IP-blocked venues need it, or an
allowlisted host, to be measured. A venue becomes true only with the evidence above beside its
entry.

## Stop capabilities per venue (for TEAL-517 auto stop loss)

What a venue offers for protecting resting adds. L = live result, D = venue docs or SDK code,
? = not verified. "Skip" marks a venue where a stop is capped at the current position size and no
per-order stop exists to cover resting adds.

| Venue | Attached stop | (a) close-position / full stop | (b) reduce-only stop larger than position | (c) position-level TP/SL endpoint | (d) amend a stop in place | TEAL-517 |
| --- | --- | --- | --- | --- | --- | --- |
| Bybit linear/inverse | per order, Partial (L) | yes, `tpslMode: Full` trading-stop (D) | ? | yes, `/v5/position/trading-stop` (D) | price-only edit of a Market Partial stop on linear: `/v5/order/amend` (L, TEAL-159); other edits cancel and replace (D) | attached stop per entry |
| Hyperliquid | per order, `normalTpsl` (L) | yes, `positionTpsl` size 0 (D) | yes (L: 1323 against 962) | yes, `positionTpsl` grouping (D) | no for TP/SL: modify needs `always_place`, so cancel-and-place (D) | attached stop per entry |
| Bitget UTA | per order (L) | yes, `pos_loss` / `tpslMode: full` (D) | ? | yes (D) | yes, modify-tpsl (D) | attached (UTA); classic ? |
| Bitunix | per order (L) | yes, position TP/SL (D) | ? | yes, one per position (D) | ? | attached stop per entry |
| BloFin | per order (L) | yes, position TP/SL (D) | ? | yes (D) | yes, `amend-order` moves an attached leg (D) | attached stop per entry |
| KuCoin futures | per order (L) | yes, `closeOrder` stop (D) | ? | ? | no, cancel-and-place (D) | attached stop per entry |
| MEXC futures | per order, SEPARATE (L) | yes, full-position stop (D) | ? | yes, plan / TP-SL orders (D) | yes, native TP/SL modify (D) | attached stop per entry |
| Lighter | per order, OTO on limits (L) | ? | ? | ? | ? | attached on limits |
| ApexOmni | per order (L) | ? | ? | `isPositionTpsl` (D) | no modify, cancel-and-place (D) | attached; SDK must read its stops first |
| Backpack | per order on market entries (L); split on limits | ? | ? | ? | cancel-and-replace (D) | separate stop orders |
| Phemex | **position** (L) | yes, position `stopLossRp` (L) | ? | yes, whole position only (L) | yes, amend (D) | **skip if (b) is no** |
| HyroTrader | **position** (L, ignores Partial) | yes (D) | ? | yes (D) | ? | **skip if (b) is no** |
| OKX | SDK sends a split bracket, not atomic (D) | yes, entire-position algo (D) | ? | yes, one entire-position algo per position (D) | yes, `amend-algos` (D) | separate stop orders |
| Binance USD-M | split bracket (D) | yes, `closePosition` STOP_MARKET (D) | ? | no (D) | no, stops are cancel-and-place (D) | separate stop orders |
| BingX, AsterDEX, GRVT, Kraken, Paradex | split bracket (D) | ? | ? | ? | ? | separate stop orders |
| Orderly, WOO | `POSITIONAL_TP_SL` pair, position (D) | yes (D) | ? | yes (D) | ? | separate stop orders |
| Crypto.com, Derive, Polymarket, TxFlow | refused | ? | ? | ? | ? | none |

Column (b) decides the skip rule: where a sized reduce-only stop may exceed the position, one stop
per resting add can be placed up front; where it may not and no attached stop exists, adds cannot
be covered before they fill.

