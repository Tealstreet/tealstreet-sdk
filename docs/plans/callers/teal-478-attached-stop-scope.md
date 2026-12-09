# Attached-stop scope per venue (TEAL-478)

An entry carrying `stopLoss` (or `takeProfit`) may get a stop that covers only that order, or one
that covers the whole position and replaces the stop an earlier entry set. On a whole-position
venue, a tight-stop add moves a wide-stop entry's stop.

## Change

Bybit linear and inverse entries now send `tpslMode: Partial` (with `slOrderType`/`tpOrderType:
Market`) and put the legs on every split lot. Before, no `tpslMode` was sent and Bybit applied the
leg Full. See `sdk-rs/venues/bybit/README.md` (Attached stops are order-scoped).

## Callers

Enforced-risk host (NX/server): pass `attachedStop` to the gate only for a venue marked atomic
**and** order-scoped below. A venue that is not order-scoped, or not tested, keeps the gate's
worst-case pricing. Nothing else changes for callers.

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
