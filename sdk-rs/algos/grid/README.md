# Dynamic grid

`safe-cex-algo-grid` is the Strategy Bots grid. The contract is
`docs/plans/STRATEGY_BOTS_PHASE0_CONTRACT_v1.md` in tealstreet-next. **No host registers it
yet**, so no user can start one, and it has only run against a simulated exchange.

- `plan`, `reanchor` and `outcome` are pure: level prices, the equal level size, the one
  stop price, re-anchoring and what each order answer means.
- `book` holds one grid. Every event goes in, `step` says what to send, and it acts on
  `outcome`'s answers rather than deciding again. It has no clock, socket or store.
- `factory` runs the books over one account's `AccountPort` and is the only part that sends.

## Planning

What the code settles where the contract leaves room:

- **Both ends of the range hold an opening level**, so the outermost close sits one
  spacing past the range. A short whose lowest close would be at or below zero is refused.
- **Prices are planned as the venue will accept them.** The published tick follows the
  current price, so `price_digits` also limits significant digits.
- **The stop price rounds towards the market**, so rounding never takes the loss at the
  stop past `max_loss`. Fees assume maker entries and a taker stop.
- **The venue minimum is checked at the cheapest planned order**, closes and stops
  included. No reduce-only exemption is assumed. A long's stop is measured 10% below its
  trigger, the slippage Hyperliquid allows when it fires. A short's can only be worth more.
  An unknown minimum (0) refuses the start.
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

## Running

- **Levels open one at a time**, nearest the market first. The next waits until the last
  one's stop is confirmed, so at most one level is ever without a proven stop.
- **A level's stop is confirmed by the `attached` list of the level's own client-ID look-up**
  (Hyperliquid README, "Client IDs"): same price, same size and an ID of its own. A stop row
  that only looks right is never adopted. The list proves the stop was placed, so once the
  level has ended the stop itself is read too.
- **A level's own stop counts only once the level has filled completely.** Hyperliquid lists
  it as open before that, but it does nothing, and it goes when the remainder is cancelled
  (live, 2026-12-28). So each part fill gets a separate stop at once, before any cancel of
  the remainder, and the next level waits for it. Once the level is full and its own stop is
  read as live, the separate ones are cancelled. Until then they can add up to more than the
  position: such a stop closes the position and opens nothing (live for longs, 2026-12-28).
- **A level whose placement answer was lost expects a stop as soon as a look-up finds it**,
  before its fill is booked.
- **A stop for the whole position comes back with its client ID, not an order ID**
  (Hyperliquid README, "Cancel by client ID"), so it is read for the real one. No fill would
  match it otherwise. There Hyperliquid closes whatever the position is, not the size sent,
  so its fill is booked up to everything the grid holds. If it is never found it still
  counts as cover, and does not keep a stopping grid alive.
- **A placement or a look-up has `ANSWER_MS` to answer**, then it counts as unknown and is
  looked up. The engine's own wait only refuses a command that starts late.
- **A stop's fill is shared across levels**, because it can close more than its own.
- **Every answered cancel is followed by a read of the order.** The engine answers "already
  ended" as a success, so the answer alone hides a fill.
- **A close is the smallest of what is wanted, what the grid holds and the live position**,
  rounded down to whole lots, so it can never take a lot that is not there.
- **While fills may be missing** (a reconnect), only protection is placed, and the loss
  check waits: the venue's stops are the protection until every order is read.
- **A position that does not match pauses the grid** after 5 s and a fresh read. The grid
  does not guess whose it is.
- **In a loss close the market order goes out first**, in the same step as the cancels. The
  stops go only once every level has ended and a fresh positions read shows the account flat.
- **A stop whose look-ups ran out does not keep a stopping grid alive.** The grid ends and
  tells the user to check. An unsettled level does keep it: `grid:stop` again reads it again.
- **An automatic pause can be resumed by the user.** A resume reads every order again first.

Known limits, for the build steps that follow:

- A grid lives only in memory. Saving and restoring one, and `grid:plan`, are step 4.
- `max_loss` can change only while the grid is paused and holds nothing (lead, 2026-12-28).
- The factory has no shutdown. Step 4 needs one before a host registers it, or a dispose
  leaves the levels resting.
- A leftover fill below the venue minimum has no closing order. Its stop stays.
- One-way positions only, which is all Hyperliquid has.
- Bare fills are counted per level. Two that are each under the minimum get no stop while the
  trader shares the position, though one stop for both could be large enough.

A separate stop is sent with its own size (contract, section 12), so it never closes what the
trader adds. One worth less than the venue minimum at the worst price it can fill at could be
accepted and then refused when it fires, so that one is sent for the whole position (`amount: 0`), and only while
the position is no larger than what the grid holds. Once it is larger, the grid cancels that
stop and says how much has none, over all levels. `unprotectedSize` in the state carries the
same total. A stop for the whole position does not replace another one
(live, 2026-12-28).

A level's stop is normally named by the open orders. When they never show it, the level's
look-up gives the client ID the stop was sent with, and the grid reads the stop by that once
before it gives up.

`tests/runtime.rs` has a case for each row of the contract's section 7. `tests/soak.rs`
runs random markets and faults; `GRID_SOAK_SEED=<n>` replays one.

## Origin

This is written from the contract, not ported from Hummingbot, whose planner changes the
number of levels to make them fit. A later port keeps its copyright notice and adds a
NOTICE entry.
