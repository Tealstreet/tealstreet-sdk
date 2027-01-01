# Dynamic grid

`safe-cex-algo-grid` is the Strategy Bots grid. The contract is
`docs/plans/STRATEGY_BOTS_PHASE0_CONTRACT_v1.md` in tealstreet-next. The exchange server
runs it (`hosts/server/src/algo_grids.rs`), with starts switched off (`TEALSTREET_GRID_STARTS`), so no
user can start one yet. It has only run against a simulated exchange.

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
  included. No reduce-only exemption is assumed. A stop must be worth
  what the engine asks of one that closes part of a position (`HYPERLIQUID_PARTIAL_STOP`: $11.12 at
  a long's trigger, $10.10 at a short's), so the engine never refuses one the plan allowed.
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
  a level's order is unanswered, that level gets no other. The shared stop has its own rule
  ("A shared stop without an answer" below).
- **A separate stop proven not placed closes the part of the fill nothing else covers** at
  market, then pauses (`separate_stop`; lead, 2026-12-28). It is retried first, up to 3
  times, only where a retry could work. An unknown one never leads to a close.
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
  (live, 2026-12-28).
- **So the levels also share one stop** (`Guard`; lead, 2026-12-30). It goes in at the first part
  fill, at the same price as every level's own. While the position is only the grid's it is for
  everything the grid holds (`shared_size`): too large does no harm, a small part fill can't put
  it under the venue minimum, and it stands in for a level's own stop that fails. Two stops at
  once close the position and open nothing (live, 2026-12-28, for a short). It stays until the
  grid holds nothing, also when every level has a working stop of its own. A level cancels its
  remainder, and the next level opens, only once every fill is covered.
- **A new shared stop is placed first and the old one cancelled after** (`fit_stops`). It is not
  modified in place: Hyperliquid makes that a new order with the same client ID, and a look-up can
  find the old one. If the new one is refused or not found, the old one stays, and only the part
  it doesn't cover is closed. If fills outran the new one, the old one goes only if the others
  cover without it.
- **A larger stop waits until the last has stood 1 s** (`STOP_RESTS_MS`), so a later part fill can
  be without a stop for that long, plus the time to place it. `unprotectedSize` shows it. The first
  stop never waits, nor does a smaller one, nor any once the grid pauses or a level is about to be
  cancelled.
- **The longest a part fill is without a stop: 1.3 s, or 3.1 s when the stop's answer is lost.**
  Measured with this grid on the real Hyperliquid engine, its 334 ms between writes included
  (`venues/hyperliquid/tests/grid_stops.rs`): 50 levels that all fill in five parts, each larger
  than all before it, 100 to 2,950 ms apart, with Hyperliquid 50 or 150 ms away. It does not count a
  trader whose own actions go first, a server restart, or an exchange that is down.
- **A shared stop without an answer** (`settle_stops`; lead, 2026-12-30):
  - *While the position is only the grid's*, another one with its own client ID follows after 3 s
    (`STOP_ANSWER_MS`). Two stops at the same price do no harm there. When the first turns up, the
    smaller of the two is cancelled.
  - *In a position the trader shares* a second one could close part of theirs, so the first is
    looked up, and then a fresh list of the open orders decides (`RefreshOrders`): it is there, or it
    is sent again. A list proves nothing before the command has ended, as the stop could still leave
    until then. That can take the 130 s an answer may take, the 15 s of look-ups and the list.
  - The trader is told once a stop has been unconfirmed for 5 s, with the size, and once more with the
    result (`tell_waiting`; lead, 2026-12-31).
  - Only when no list comes within 8 s (`LIST_MS`) does the grid pause (`stopUnconfirmed`) and say how
    much of the position may have no stop. It keeps asking, and a list that comes later still leads to
    a stop.
- **At most three shared stops that have not ended, answered or not** (`OPEN_STOPS`; lead,
  2026-12-31). A part that waits 3 s for room pauses the grid, which names the size and keeps asking.
  - *One more may take over* (`may_take_over`) when live ones leave a part without: only while the
    position is just the grid's, and one at a time. The live ones go once the exchange has shown the
    new one, never before. If that one gets no answer either there is no fifth.
  - *Only a list of the open orders asked for after it was accepted shows it* (`not_shown`). The
    answer alone puts it into our own orders, and Hyperliquid's engine answers a look-up from those.
    Any list asked for since that answer counts, however long it takes. It is asked for every 2 s
    (`SHOW_MS`), four times, and then every 8 s, because the accounts share Hyperliquid's request
    limit. Without it after 8 s the grid pauses, and continues from whatever a later list says.
  - *If the user adds before that* (`keep_shown_stops`), the new one is cancelled and those the
    exchange has shown stay, so together they never close part of what is the user's.
- **A stop has ended only when the exchange proves it** (lead, 2026-12-31): its placement was refused
  (also when that answer comes after the grid gave up waiting), a fill or cancel of its exact order ID
  is reported, or our cancel by its order ID is answered with "cancelled" or "never placed, already
  canceled, or filled" (`stop_cancelled`). Hyperliquid's look-up says "unknown" even about orders that
  rest, so a look-up and a later list that both miss a stop prove nothing, also after its expiry.
- **Such a stop is missing** (`State::Missing`): it protects nothing but keeps its place, so there are
  never more than four that could be live. It is saved, and stays missing on another server.
  - *With room* another goes at once. The missing one is cancelled once a list shows that one
    (`stands_in`). Until then the grid opens nothing and can't be resumed (`replacement_unshown`),
    also if the missing one is over sooner. After 5 s (`SHOWN_MS`) it pauses and tells the trader.
  - *Without room* the grid pauses, names the size and asks every 8 s. After 2 minutes (`MISSING_MS`,
    which go on through a restart) the missing one is cancelled by its ID, and the next goes first in
    the step that gets the answer.
  - *The new stop always goes before the cancel*, never after: two for a moment are fine, none is not.
    When the user adds, or the grid lets go of its position, sending it is enough, so both go in one
    step (`prove_missing`). A missing one goes by itself only without room for another, as there must
    never be five, or if none can be sent, or when nothing is left to protect.
  - Its cancel goes again every 8 s while it has no answer.
  - *Without an order ID* it is looked up by client ID with each list until that gives its ID, and
    then cancelled. Until it is settled the grid stays paused, also beside another stop, and can't be
    resumed. A look-up counts only while at most one open order has that client ID, as an edit by the
    user makes a second one. If it says that the order ended, it gives only the ID: the cancel is the
    proof.
  - *Without an order ID it can also be cancelled by its client ID* (`goes_by_client_id`). "It has
    ended" proves that only once it can't arrive any more: its expiry has passed, or, if it had none,
    the exchange has answered its placement (`answered`). A connection that broke off without an
    answer proves nothing, and a restored grid doesn't know of an answer. There a stop without an
    expiry keeps the grid paused until the exchange names it; the user is told and can stop the grid.
    While an open order has the client ID, no such cancel goes: it could hit the user's edited one.
  - *Once it is settled* the user is told and can resume. The grid doesn't resume by itself.
  - **A grid stop that the trader edited belongs to the trader from then on.** So before the grid takes
    an order ID over it compares side, size and trigger price with what it sent (`whose`), the price
    to within half a tick, as the exchange may round it. If they differ it neither counts nor cancels that order, says so and stays paused.
  - *After the grid has ended* it is remembered (`leaving` in `factory.rs`). An ended grid only ever
    cancels (`settle_over`; lead, 2027-01-01). It cancels such a stop only if nothing needs it
    (`unneeded`): there is no position it could close and no level that could still open one, or a
    list from the last 8 s shows that other stops cover the whole position at least as tightly.
    - *Other stops* are the ones on that market that can fire, whoever sent them. One that any grid
      here is cancelling doesn't count, so two never go because of each other.
    - *A needed one that rests* is the trader's from then on (`theirs`), and they are told once.
    - *A needed one that nothing shows* is kept, and the trader is told once. Nothing is asked until
      the position or the stops on that market change (`quiet`).
    - *Not known* (the position or the open orders are old) means that nothing is decided yet.
    - It doesn't hold up a new grid on the market. It goes on while the account is let go, and a
      shutdown waits up to 8 s for a cancel, but not for a stop without an ID or one that is needed.
      After a freeze nothing is sent, as another server may trade already.
  - *A restart doesn't lose it*: the router keeps it with the list of ended grids (below), and the
    next server takes it up from there (`GridBook::leftover`).
- **A shared stop expires** (`expiresAfter`; lead, 2026-12-31), so a command that is lost on its way
  doesn't leave the grid in doubt for good: 10 s after it was sent (`STOP_LIFE_MS`) Hyperliquid must
  refuse it. No other order has an expiry.
  - *The time is Hyperliquid's own*, from the account's state (`AlgoStore::exchange_time`), never our
    server's. Without one from the last 30 s the stop has no expiry.
  - *No expiry for an hour after Hyperliquid said that the account is out of requests*: a write that
    arrives late costs five. How many are left before that is not known.
  - *Its cancel proves its end, not the expiry* (lead, 2026-12-31). The expiry only makes sure that it
    can't arrive after that answer. Hyperliquid may have accepted it in time, and a list and a look-up
    can both lag behind. So once Hyperliquid's own time is 5 s past the expiry (`EXPIRY_MARGIN_MS`),
    and a list and a look-up asked for after that miss it (`is_expired`), it is missing and is
    cancelled by its client ID: at once when all places are taken, else as other missing stops are.
    The grid reads the position to learn that time. It pauses only if that cancel gets no answer.
  - *An expiry says nothing about a stop that was there.* It is dropped once the stop is accepted or
    found, and the rules above hold.
  - *The saved copy has it*, so another server can prove it too.
  - *Refused as expired*, it is sent again with a new expiry, like after any passing error: nothing is
    wrong with the stop. The wait before that is 250 ms, and 500 ms after a second in a row, as each
    costs five requests. *After two in a row the next has no expiry* (`EXPIRED_STOPS`; lead,
    2026-12-31): the clocks are apart or the connection is slow, and the position must not be closed
    at market for that. It follows the rules for a stop without an expiry. If it is refused too, that
    counts as any other refusal. Stops have an expiry again once the exchange has accepted one.
  - *Too late before it even left* (`Placement::NeverLeft`): it waited behind other writes until its own
    expiry was near. The exchange refused nothing, so it doesn't count as one of the four tries before a
    close at market. The next has no expiry at once, and waits as long as any other order. That one
    counts if it doesn't leave either.
  - Tested on mainnet (2026-12-31; `venues/hyperliquid/README.md`): a late stop never becomes an order,
    and one that rests stays after its expiry.
- **A stop that fired has closed nothing yet** (`Guard::triggered`): its close can be refused. The
  position is read first, and if it is unchanged it gets a stop again.
- **A refused stop is dropped while another waits for its answer or covers everything**
  (`other_stop_stands`). Nothing is closed for it. The next follows after 3 s while another has
  no answer, else as soon as a part needs it. A second refusal in a row pauses the grid and names the
  size; a stop that turns out to stand in between starts the count again. A live one that covers only part doesn't count: then the
  part without one is closed, as for any refused stop.
- **The position counts as shared for every new or larger stop as soon as it is larger than what the
  grid holds** (`maybe_shared`), before `check_position` has settled why. After a restart it counts as
  shared until it was read afresh.
- **Commands count against `Allowance`**, which the account's grids share and which stays under
  the server's 128 writes at once and 16 a second: a stop refused over that limit would get its
  fills closed. Moving closing orders, and enlarging a stop that already covers, leave one command
  free for each level (`may_tidy`).
- **Many cancelled levels are settled by two shared reads, not one look-up each** (lead,
  2026-12-31): accounts share the exchange's request limit. A fresh list of the open orders proves
  them gone, then one read of their fills says what they bought (`Effect::ReadFills`, a window from
  the oldest one's placement). What those don't settle within 2 s, and up to four levels at a time,
  is looked up alone, never more than four at once. The list of fills could be behind, so a level
  it settled is kept for 3 s: a fill that arrives then still gets its stop, and the grid can't be
  edited or reopen that level until it is over. Levels taken from a saved copy have no known
  placement time and are looked up alone.
- **An order whose cancel is never answered is cancelled again only after a look-up finds it
  open.** For a closing order, or a stop another one covers for, the grid pauses and says so after
  three in a row (`LOST_CANCELS`); any other pauses it at the first. It is told once, and later
  tries wait longer. A resume counts from zero.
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
- **Each level has at most one closing order** (`place_close`; lead, 2026-12-30). When the level
  has bought more, the grid cancels that order, reads what it filled, and places one for all the
  level still holds only once it is proven gone. Without an answer it is looked up first, and
  nothing else is placed meanwhile. A part too small for its own order joins the resting one. An
  order rests at least 2 s (`CLOSE_RESTS_MS`) before a larger one replaces it. The level's stop
  stays throughout. It is not resized in place: Hyperliquid makes that a new order with the same
  client ID, and after a restart a look-up can find the old, cancelled one (Hyperliquid README,
  "Client IDs"), so a second closing order would follow. An older copy can hold several for one
  level; they count together, and all must be gone before another is placed.
  The whole grid replaces at most one every 700 ms (`CLOSE_PACE_MS`), the longest waiting first:
  each takes two writes, which leave Hyperliquid's engine 334 ms apart, and any faster they queue up. It is never post-only, so one past
  its price fills at once. If a new one gets no answer it is looked up before the grid pauses. One
  that is never found is not sent again, as it could still arrive: the grid pauses and says so,
  and that the level's stop stays. `grid:stop` then ends the grid once the account's open orders
  are loaded and do not hold its client ID (`give_up_closes`). A list from before the stream last
  dropped does not count.
  A fill of an older closing order that is reported late can leave the new one too large, and it
  could then close another level's part. It is cancelled at once and a smaller one follows.
- **The saved copy leaves before the order it names** (`run` publishes first). It is not
  confirmed by the browser, so `unknown_orders` still catches a copy that never arrived.
- **A closing order the copy does not know keeps a restored grid from resuming**, as an unknown
  level does (`unknown_orders`).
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

- When more than 512 orders (`KEPT_ENDED_ORDERS`) ended between two copies, the newer one can
  have forgotten a stop that filled. Taking it over books that close twice, so the shared
  stop is too small.
- Taking over from an older copy doesn't book a stop that already filled, nor a market close,
  when the two share no level or have another stop price. The grid then counts
  more than the account holds, so it protects more than needed, never less.
- Nothing stops a copy from claiming a higher `revision`. Its plan is still checked and it never
  resumes by itself, so at worst it rolls back settings, which the trader sees at the resume.
- `max_loss` can change only while the grid is paused and holds nothing (lead, 2026-12-28).
- A leftover fill below the venue minimum has no closing order. Its stop stays.
- One-way positions only, which is all Hyperliquid has.
- A stop for the whole position stays live until the grid has seen that the trader added, at
  least 5 s and a fresh read. If it fires before that, it closes what they added too.
- A grid that has stopped and kept its position changes no stop any more, so one that is too
  large for a position shared later stays.

The shared stop is sent with a size (contract, section 12), so it never closes what the
trader adds. One worth less than the venue minimum at the worst price it can fill at could be
accepted and then refused when it fires, so that one is sent for the whole position (`amount: 0`), and only while
the position is no larger than what the grid holds. Once it is larger, the grid cancels that
stop and says how much has none. `unprotectedSize` in the state carries the same total.
A stop for the whole position does not replace another one
(live, 2026-12-28).

**Once the trader shares the position, the shared stop is only for the part fills** (lead,
2026-12-30), as a larger one would close part of theirs. So `fit_exactly` places a smaller one at
once and cancels the larger one when that is live. The same happens when a closing order has
filled in part, and when a grid ends and keeps its position, since nobody changes its stops after
that. It covers a level's own stop too, once part of that level was closed. When what is left is
under the minimum, the shared stop goes and the trader is told how much has none; a level's own
stop stays, and the trader is told that. What it covers too much counts for the other levels
(`own_excess`), so nothing stops the same part twice. When the smaller one is refused, the larger
one stays and the trader is told so.

The shared stop also covers a full level whose own stop was never confirmed. Once the trader
shares the position, the grid reads that one once more (`look_again`), as the two together could
close part of theirs. If the level's own turns up, now or later, the shared one gets smaller or goes.

**Leaving and joining a server.** `GridFactory::shutdown` pauses every grid, which cancels its
levels and keeps the position, its stops and its closing orders (`GridBook::leave`; those can only
reduce it, and any other pause does cancel them). It waits at most 8 seconds for all grids together.
Otherwise a cancel has 8 seconds to answer from the moment it leaves the server
(`AccountPort::cancel_own_orders`, `sent`), because it can wait behind others.

- **One command cancels all of a grid's levels**, the nearest to the market first
  (`levels_to_cancel`; lead, 2026-12-31). Hyperliquid takes it as one action. One command for each
  level would leave 334 ms apart, so fifty would need about 17 seconds.
- **Each order has its own result** (`answer::cancelled`). A level that failed says nothing about the
  others. A lost answer is one message to the trader, not one for each level (`cancels_answered`).
- **Levels to cancel again wait 250 ms for each other** (`CANCEL_AGAIN_MS`), so that they share a
  command too. One that never left, as when the trader is cancelling a level at that moment, is tried
  again up to eight times before it counts as unknown (`UNSENT_CANCELS`).
- **Measured on the real Hyperliquid engine**, 150 ms away (`venues/hyperliquid/tests/grid_stops.rs`):
  the last of 50 levels closes after 0.2 s and the last of 150, in three coins, after 0.8 s. With the
  answers lost they close as fast, and the server is sure of it after 1.7 and 2.3 s. When the trader
  is cancelling one of the 50, the last closes after 2.1 s. When no cancel arrives at all, the server
  says after 8 s that the levels may still be open, and the restored grid cancels them.

A state frame carries `saved`, which the client sends back in `grid:state`. It is
`{revision, packed}`: the copy itself is compressed (`pack.rs`), because a message holds 64 KB and
a busy grid of 50 levels, with every stop and closing order it has replaced, is far larger. A
restored grid is always paused and trusts none of it: every order is read again, what still
rests is cancelled, and a position it cannot account for shows `positionMismatch`. A part fill
had no working stop while no server ran, so the grid first reads every level and gets a live
stop for the part fills, and only then cancels any level (`stops_first`; lead, 2026-12-29). It
does not wait for a stop that was refused or cannot be confirmed, nor in a loss close. After 30
seconds it cancels the levels anyway, says how much of the position has no stop, and keeps trying
to get that stop live; a stop the venue refuses closes its part instead. The warning that a part
fill may have no stop also waits until its stop has been looked up.

**A saved copy is the client's word**, so it is checked in three ways. A copy that cannot be read,
or has a client ID without the grid's marker, is not taken up at all (`Saved::is_sound`). One that
can be read but not trusted is taken up only to protect what it holds: the stops stay, part fills
get theirs, the open levels are cancelled in the order above, and resume, update, `maxLoss` and
the duration are off for good (`refuse_copy`, reason `restoreRefused`).

- `Saved::adds_up` plans the grid again from its parameters, with the fees and market rules it was
  planned with (`start_terms`, `plan_terms`: fees change with volume), and compares every level,
  the size and the stop.
- An older copy than the grid's last change shows in two ways: the exchange has an opening order
  of the grid that the copy doesn't know, or another device brings a higher `revision` or says the
  grid was stopped. A re-anchor raises the revision too. Without either, nothing on the server can
  tell. The orders such a copy doesn't know are left alone, and the trader is told the side, price,
  size and fill of each. **What filled of them may have no stop**, as a level's own does nothing
  until the level has filled completely. No grid starts on that coin while an earlier one's opening
  orders are open, and neither a start nor a resume of a copy is taken before the orders are read.

**A newer copy takes the place of an older one** (`Inner::take_newer`, `GridBook::take_over`; lead,
2026-12-29), so that a part fill only the newer one knows gets its stop whichever device comes
first. It waits until the older grid has read its levels, and reads and takes over the stops that
one sent, so none is sent twice. A stop for a level the newer copy no longer has (`Role::Leftover`)
goes once every fill has one of its own, unless the position is larger than the grid's: then it may
protect the rest, so it stays and the trader is told. An older grid that has run since it was
taken up, or whose own levels rest without the newer copy knowing them, is refused and stays
instead: the two went different ways, and neither knows everything. So does one that another device
says was stopped. A waiting copy only ever adds stops, and everything is checked again on resume.
The wait ends once the account's orders have loaded; after 30 seconds without
them, or if the grid ends first, the trader is told.

**A device keeps the copy with the higher `saved.revision` of each grid ID, and never lets a frame
with a lower one overwrite it.** While an older copy waits or is refused, its frames go to every
device, the one with the newer copy too. No client saves copies yet; the one that will must do this.

**The router keeps the list of ended grids** (`factory/ended.rs`; contract, section 9; lead,
2027-01-01), if the host calls `use_ended_list`. Without that everything here ends with the server.

- *Reported*: each ended grid with the stops that were missing, and again when one of those is over
  (`gone`) or the trader's (`left`). Until the first report is stored the grid is listed as
  `stopped` and has no `grid:complete`, so no device forgets its copy. It holds up nothing meanwhile:
  it is no job, a new grid can start there, and a shutdown doesn't wait.
- *Kept while the account is gone* (`let_go_of_ended`): ends that the router hasn't taken wait for
  the account to come back here, 1,000 at most. The oldest without an open stop goes first.
- *Asked for first*: before the list is here, copies wait (`held`) and no grid starts. If it takes
  long the trader is told once. No answer never counts as "not ended".
- *Refused*: a copy of a grid in the list, and every copy saved at or before `refuse_until`, as the
  router has forgotten grids that ended before then. `saved_at` is the server's time, never the
  device's, and a grid's end is never recorded as earlier than a copy that was seen.
- *A device that says a grid was stopped* is believed, and that is reported too.

**An ended grid does not come back** (`Inner::ended`). The factory remembers the last 1,000 grids
that ended here or that a device says were stopped, and refuses a copy or a start with that ID. A
server restart, an account that is unloaded, or a move to another server forgets them: until something durable remembers them,
an older copy can still bring back a grid that was stopped before that.

A stop or a shutdown in the first 30 seconds of a restore also waits for the stops of part fills
before it cancels a level, so a shutdown can end with levels still resting.

A restored grid never resumes by itself: only `grid:resume` does it. The server does not remember
a grid's latest version, so an older copy can go unrecognised, and the trader's look at what they
resume is the check that is left. Resuming without being asked needs that memory first (lead,
2026-12-29).

A sound copy is also held to the account as it is now (`GridBook::allowed`: leverage, margin,
smallest order, liquidation), once the host knows the leverage (`check_restored`) and again at
each resume. A grid the account no longer allows shows `restoreRefused` too, but can resume once
the account allows it.

`stop_for_nuke` ends the grids and names what may rest.
`pause_all` is a shutdown that can be resumed, for a drain. `freeze` only marks the grids paused
and sends nothing, for a server that may no longer trade for the account.

`grid:plan` places nothing. Its answer is a `grid:plan` event with the same `requestId` and
either `plan` or `error`.

A level's stop is normally named by the open orders. When they never show it, the level's
look-up gives the client ID the stop was sent with, and the grid reads the stop by that once
before it gives up.

`tests/runtime.rs` has a case for each row of the contract's section 7. `tests/soak.rs`
runs random markets and faults; `GRID_SOAK_SEED=<n>` replays one.

## Origin

This is written from the contract, not ported from Hummingbot, whose planner changes the
number of levels to make them fit. A later port keeps its copyright notice and adds a
NOTICE entry.
