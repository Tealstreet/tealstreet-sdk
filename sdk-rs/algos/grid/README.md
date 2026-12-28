# Dynamic grid planning

`safe-cex-algo-grid` holds the pure half of the Strategy Bots grid: level prices, the
equal level size, the one stop price, re-anchoring and what each order answer means. It
sends no orders and reads no clock, socket or store. The runtime over `AccountPort` is a
later build step and must act on these answers rather than decide again.

The contract is `docs/plans/STRATEGY_BOTS_PHASE0_CONTRACT_v1.md` in tealstreet-next.
What the code settles where the contract leaves room:

- **Both ends of the range hold an opening level**, so the outermost close sits one
  spacing past the range. A short whose lowest close would be at or below zero is refused.
- **Prices are planned as the venue will accept them.** The published tick follows the
  current price, so `price_digits` also limits significant digits.
- **The stop price rounds towards the market**, so rounding never takes the loss at the
  stop past `max_loss`. Fees assume maker entries and a taker stop.
- **The fee check assumes maker on both sides** of a round trip. A close that ends up as
  taker costs more, a known cost. `Fees` must carry
  everything the user pays, a builder fee included.
- **Compare plans with `GridPlan::same_orders`, not `==`.** The liquidation estimate moves
  with live equity, so equality would refuse almost every cross-margin start.
- **A re-anchor is planned from the start range plus whole spacings**, never from the last
  rounded range, and capped by the start plan. Repeated moves cannot drift or grow.
- **A new range that fails a start check other than the minimum is not used**, and the old
  range stays. Below the minimum the grid pauses.
- **A separate stop refused 3 times over with nothing else covering the fill closes that
  fill** at market, then pauses (`separate_stop`; lead, 2026-12-28). An unknown one is
  looked up and never leads to a close.
- **A removed stop is a normal cancel only when its level has ended** (`stop_gone`; lead,
  2026-12-22). Flat is not enough, and an unknown level counts as resting.

Refusals that need the account's live state (an open position, another algo on the
symbol, an unproven venue) belong to the runtime.

This is written from the contract, not ported from Hummingbot, whose planner changes the
number of levels to make them fit. A later port keeps its copyright notice and adds a
NOTICE entry.
