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
- **The venue minimum is checked at the cheapest planned order**, closes and stops
  included. No reduce-only exemption is assumed.
- **On isolated margin the stop is checked against the outermost level filled alone**: a
  long's highest open, a short's lowest. That is the worst of any set of fills. No other
  level can be counted on to fill: a pause or a lost host cancels or strands it.
- **The fee check assumes maker on both sides** of a round trip. A close that ends up as
  taker costs more, a known cost. `Fees` must carry
  everything the user pays, a builder fee included.
- **Compare plans with `GridPlan::same_orders`, not `==`.** The liquidation estimate moves
  with live equity, so equality would refuse almost every cross-margin start.
- **A re-anchor is planned from the start range plus whole spacings**, never from the last
  rounded range, and capped by the start plan. Repeated moves cannot drift or grow.
- **A new range that fails a start check other than the minimum is not used**, and the old
  range stays. Below the minimum the grid pauses.
- **Silence is not proof that a stop is gone.** Once the look-ups run out, the level is
  cancelled, no stop is placed and the grid pauses (`attached_stop_unconfirmed`).
- **Every settled cancel of an unprotected level ends in `protect_after_cancel`**, because
  the level can fill until then. If the cancel is never confirmed, the grid pauses and says
  the level may be unprotected.
- **A close counts as closed from the moment it is sent** until it is proven refused. While
  a stop or close of a level is unanswered, that level gets no other.
- **A separate stop proven not placed closes the part of the fill nothing else covers** at
  market, then pauses (`separate_stop`; lead, 2026-12-28). It is retried first, up to 3
  times, only where a retry could work. An unknown one is looked up and never leads to a
  close.
- **The stop keeps `LIQUIDATION_GAP`** (0.5% of its price) from the liquidation estimate.
- **A removed stop is a normal cancel only when its level has ended** (`stop_gone`; lead,
  2026-12-22). Flat is not enough, and an unknown level counts as resting.

Refusals that need the account's live state (an open position, another algo on the
symbol, an unproven venue) belong to the runtime.

This is written from the contract, not ported from Hummingbot, whose planner changes the
number of levels to make them fit. A later port keeps its copyright notice and adds a
NOTICE entry.
