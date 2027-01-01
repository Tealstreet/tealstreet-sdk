---
title: Safety
sidebar_position: 6
---

# Safety

Whitelist, fat-finger limits, simulation mode and budgets belong to the signed-in user. Review the new user’s settings after switching; session budget spend resets. See [user profiles and migration](../operations/config-files.md#login-logout-and-migration).

Guards designed to keep an off-script command from doing damage.
All of these are state that lives in the CLI, not the exchange.

> **Standalone CLI only.** The web terminal does not enforce these guards: it
> refuses to turn them on, and its orders are always live.

| Guard                                     | Scope                                         | Persistence                       |
| ----------------------------------------- | --------------------------------------------- | --------------------------------- |
| [Simulation](#simulation)                 | All write-ops on every account                | Persistent (per CLI install)      |
| [Fatfinger](#fatfinger)                   | Single-order size cap, per symbol             | Persistent                        |
| [Budget](#budget)                         | Cumulative notional cap on new exposure       | Cap persistent; spend per-session |
| [Whitelist](#whitelist)                   | Symbols that survive `close longs/shorts/all` | Persistent                        |
| [Enforced risk mode](#enforced-risk-mode) | Opening orders on perps and futures           | Your web app setting, synced      |
| [Auto SL](#auto-sl)                       | A stop at your max loss on every open side    | Your web app setting, synced      |

---

## Simulation

Aliases: `sim`, `dry-run`.

```text
simulation              # show status
simulation on           # enable
simulation off          # disable
simulation status       # same as bare form
sim on
dry-run off
```

When ON, every write-op (place / cancel / close / move / bump) short-circuits
at `simulationGate(ctx)` before any exchange call. Reads (`positions`,
`orders`, `margin`, etc.) are unaffected.

Persisted to `~/.tealstreet/simulation.json`. Source: `SimulationCommand.ts`.

> Use simulation when porting a new alias or recipe. Confirm the chain prints
> the right intent before you flip simulation off.

---

## Fatfinger

A per-symbol cap on individual order size, in **contracts**. Checked just
before `placeOrder` on:

- `buy`, `sell`
- `scale`, `swarm`
- `chase`
- `twap`
- `stop`, when it buys on a spot market

Reduce-only orders are skipped — closing a position cannot blow it up.

The limit is read in full or refused, like every [number you type](./sizing-and-prices.md#numbers):
`fatfinger 87,500` is refused and the old limit stays.

| Form                    | Effect                     |
| ----------------------- | -------------------------- |
| `fatfinger`             | List all configured limits |
| `fatfinger <contracts>` | Set on focused symbol      |
| `fatfinger 0.5 BTCUSDT` | Set on named symbol        |
| `unfatfinger <symbol>`  | Remove for one symbol      |
| `unfatfinger all`       | Remove every limit         |

Limits are shared by every account, so a symbol is stored as the focused
account's market only when it names that market on this account alone: its
own symbol or id, a bare base such as `btc`, or a TradingView ticker prefixed
with this venue (`BYBIT:BTCUSDC.P` on Bybit). `fatfinger 0.5 btc` caps
`BTCUSDT` on Bybit. Text that reads as a market here only by translation
(another venue's spelling or ticker, a stand-in quote, `BTC/USDT:USDT`) is
refused and nothing is stored: stored as typed it would cap nothing on this
account, and stored as the market it might be meant for another account. The
refusal prints the command that guards the market it reads as here; to guard
another account's market, focus that account first. Text no market here
matches is stored as typed, for the account that lists it.

**Connect and let markets load before adding a limit.** Before that,
`fatfinger 0.5 btc` stores `BTC` as typed. It is not converted later, so it does
not cap `BTCUSDT`. Run `fatfinger` to check the stored name.

Persisted to `~/.tealstreet/fatfingers.json`.
Source: `FatfingerCommand.ts`, `TradingBaseCommand.ts:enforceFatfinger`.

---

## Budget

An **opt-in, off-by-default** cumulative cap (in USD notional) on
**exposure-increasing** orders placed this session. Where fatfinger caps
a single order, budget caps the running total — useful for a hard ceiling
on how much you can open in a sitting.

```text
budget                  # show the cap and how much is spent
budget $5000            # set a $5000 cap (also: budget 5000)
budget off              # disable (also: budget 0)
budget reset            # zero the spent accumulator, keep the cap
```

| Form           | Effect                      |
| -------------- | --------------------------- |
| `budget`       | Show cap + session spend    |
| `budget $5000` | Set the cap (USD)           |
| `budget off`   | Disable                     |
| `budget reset` | Reset the spent accumulator |

The **cap persists** across sessions (`~/.tealstreet/budget.json`); the
**spent total is per-session** and resets on restart, on `budget reset`,
and whenever you change the cap. Each exposure-increasing order
(`buy`/`sell`/`scale`/`swarm`, and a `stop` that buys on a spot market)
charges its USD notional against the total
and is blocked once `spent + order > cap`. **Reduce-only / `close` /
`cancel` never count** — the budget gates new exposure, not exits. _Known
limitation:_ `twap` / `chase` task-spawners are not yet budget-counted
(their slices fire in a worker outside the command's state).

For `buy` / `sell`, limit and `best` orders charge the submitted amount at
the tick-rounded order price; market orders use the last price. Native
contract sizes are included, and inverse contracts use their USD face value.
`scale` checks and charges the sum of its prepared rungs, each valued at its
own tick-rounded submitted price. An above-cap ladder places nothing and
consumes no budget; accepted ladders charge that same preflight total.
A multi-symbol command validates every leg and checks their combined budget
before sending any order. Only accepted legs consume budget. If a later venue
write fails, earlier accepted IDs and the native failure details are retained
so `retry` cannot repeat the whole placement.

Persisted to `~/.tealstreet/budget.json`. Source: `BudgetCommand.ts`,
`TradingBaseCommand.ts:checkBudget`.

---

## Whitelist

Symbols you don't want a global "close all" to touch. Applies to:

- `close longs`
- `close shorts`
- `close allpos` / `close all`

Per-symbol close calls (`close BTCUSDT`, `close long`) ignore the
whitelist — the guard is only for the global variants.

| Form                  | Effect                        |
| --------------------- | ----------------------------- |
| `whitelist`           | List                          |
| `whitelist btc`       | Add the market it names       |
| `unwhitelist BTCUSDT` | Remove                        |
| `unwhitelist all`     | Remove every entry            |

The whitelist is shared by every account and reads symbols as fatfinger does:
`whitelist btc` keeps the focused account's `BTCUSDT` out of `close all`, and
another venue's spelling (`whitelist BTC-PERP` on a Bybit focus) is refused the
same way. `unwhitelist` and `unfatfinger` remove an entry named exactly before the
market the text names on the focused account. As with fatfinger, add entries
only once markets have loaded, then run `whitelist` to check the stored name.
Persisted to `~/.tealstreet/whitelist.json`. Source: `WhitelistCommand.ts`.

---

## Combining guards

These layer. Simulation short-circuits **before** fatfinger checks; fatfinger
fires **before** the exchange call.

```text
simulation on
buy 99999 BTCUSDT        # blocked by simulation — no fatfinger needed

simulation off
fatfinger 0.5 BTCUSDT
buy $5000000 BTCUSDT     # blocked by fatfinger

whitelist BTCUSDT
close longs              # touches every long except BTCUSDT
```

---

## Symbol resolution fails closed

`buy` / `sell` reject an explicit symbol token that doesn't name a market on
the connected exchange instead of silently routing the order to the focused
symbol:

```text
buy $100 NOPEUSDT        # error: Unknown symbol "NOPEUSDT"
buy $100 BTCUSDX         # error: Unknown symbol "BTCUSDX" (a typo is never rounded to BTCUSDT)
buy $100                 # OK — no symbol given, uses the focused symbol
buy $100 BTCUSDT         # OK — explicit, resolvable symbol
```

Resolution never takes a prefix, so a typo cannot land on a nearby market. It
does read other spellings of the same market ([Symbols](../reference/commands.md#symbols)):
`XBT/USDT` trades `BTCUSDT`. A quote, venue or product the account does not
list is refused with the markets you can type instead, so `XBTUSD` on a
USDT-only account and `BINANCE:BTCUSDT.P` on a Bybit account send nothing. Omitting the
symbol entirely still falls back to the focused symbol by design. Source:
`BaseBuySellCommand.ts`.

---

## Venue rules the CLI refuses to break

Beyond the guards you configure, some orders are refused because the venue
cannot accept them. These fire before anything reaches the exchange, so you
get a named error rather than a venue rejection:

```text
buy 0.0004 BTCUSDT     # error: order size 0.0004 rounds to 0 for 'BTCUSDT' — below the venue lot step
stop 58000             # on Paradex: 'paradex' does not support Full (Infinity) TP/SL orders
```

A bare `stop <price>` with no size means "cover the whole position", which is
sent as a zero-size stop. Most venues read that as a Full stop; twelve do not
— Weex, Backpack, Crypto.com, Bitrue, GRVT, Apex Omni, Coinbase, Kraken,
Kraken Spot, Paradex, Polymarket and Lighter. Give the stop an explicit size
there. A `stop buy` on a spot market also needs a size: there is no position to
cover, so it is an ordinary buy, held to the fatfinger and budget limits.

An order for a symbol whose market has not loaded yet is also refused rather
than sent unrounded, and a `chase` does not start: `Markets have not loaded yet,
so an order on BTCUSDT cannot be checked; try again in a moment`. A script's
orders are refused the same way. On a global `close`, that refusal is per position — one
symbol that is not ready does not stop the rest of the sweep.

See [Sizing and prices](./sizing-and-prices.md#every-price-and-size-is-rounded-to-the-venue-before-it-is-sent)
for the rounding itself.

---

## Enforced risk mode

When you turn on enforced risk mode in the web app's settings, the CLI follows
the same setting for the account you are signed in as (`login`). It uses the
same rules as the web app, so a CLI order is sized the way the same order from
the web app would be:

- **An opening order that is too big for your max loss is sized down** to the
  largest size that fits, and the CLI says so:
  `Sized down from 1 to 0.089 to fit the max loss of 100 USDT.` It is refused
  only when nothing fits, when the smaller size is below the market's minimum,
  or for the reasons the web app refuses an order (for example, the trade has
  no stop loss, or it already risks more than the max loss). The refusal says
  why, and nothing is sent.
- **A percentage max loss waits for your balance.** If the balance of the coin
  the market is margined in has not arrived yet, an opening order is refused
  with `Not sent. The account’s data is not loaded yet.` Try again once it has.
  A fixed max loss does not wait.
- **An order that would flip your position** is handled in one of two ways. If
  its new position fits nothing, only the closing part is sent, reduce-only,
  and the CLI says so:
  `Sent only the closing 0.01. The new 0.04 was not sent. The trade has no stop loss.`
  Otherwise it is refused: close the position first, then place the new order.
- **Reduce-only orders and closes always go through.** So do cancels.
- **The stop loss the order was checked against is sent with it.** With no
  position open, a market order is checked against the farther of your planned
  stop for that symbol and side and the order's own stop loss, and that stop is
  attached to the order. So an order whose own stop loss is nearer than the
  planned stop is refused rather than sent with a different stop. An order is
  also refused when it carries a stop of its own that is not the one it was
  checked against (for example, an add to an open position).
- **Scripts follow it too.** `api.exchange.placeOrder` /
  `api.exchange.placeOrders` in a `script:<name>` are checked the same way as a
  typed order. When an order is sized down, the result's `sizing` says from
  what, to what and why.
- **The order must belong to a saved account.** If the CLI cannot tell which
  saved account an order is for, it refuses the order.
- **`chase` and `twap` are checked once, when they start.** The whole size is
  checked as one opening at the current price and sized down to fit; the
  orders they send later are not checked one by one. A chase or TWAP can't
  carry a stop loss, so an opening one starts only beside a position whose
  stops already cover it. A reduce-only chase or TWAP always starts.

```text
buy 1 BTCUSDT           # sized down to what fits, with a warning
buy 0.01 BTCUSDT        # fits: sent as typed
buy 1 BTCUSDT reduce    # reduce-only: never checked
twap buy $100000 into 5 over 10   # the whole TWAP sized down at start
```

Three limits compared with the web app, all on the side of refusing:

- **Some venues take no stop loss on an order that opens a position**, so an
  opening that needs one is refused and nothing is sent: Crypto.com, Derive,
  TxFlow, Polymarket and Coinbase (except its international perpetuals), and
  market orders on Kraken. ApeX takes one only up to its largest order size.
- **Resting opening orders are refused** (`buy ... at <price>`, `scale`): the
  CLI cannot attach a stop loss to a resting order yet. Use a market order, or
  place the order from the web app.
- **A resting entry whose stop loss cannot be read blocks new openings on that
  side** until you cancel it.
- **Some venues refuse openings.** Where the CLI can neither read fresh
  positions from the venue nor count its fills, it could never tell that an
  order had filled, so under the mode it refuses opening orders there and says
  which venue. Reduce-only orders still go through.

The CLI reads the setting when it starts and again every 20 seconds, and
before a command when the last read is older than 30 seconds. If a read fails
or your login has expired, the CLI keeps using the last setting it read, so an
outage never turns the mode off. Signed out, the CLI does not enforce it. If no
read has ever succeeded for your login (your login has expired, or the web app
does not publish the setting to the CLI yet), the mode is not enforced and the
CLI warns once:
`Enforced risk mode setting could not be read (...); it is not enforced until a read succeeds.`

**The interactive CLI reads the setting again when it connects or reconnects to
Tealstreet, and when you change it on another device.** Until that read lands (usually well under a
second, longer while the settings service is down):

- With the mode **on** in the last read, opening orders are refused with
  `Not sent. ... your enforced risk settings are updating; try again in a moment`,
  or with why the read failed. Closes and reduce-only orders still go.
- With the mode **off** in the last read, nothing is held up: orders go as usual.
- If the setting has **never been read** for your login, opening orders are
  refused, since the mode may be on, and the message says it has not been read.
  (A one-shot command does not wait like this: it only prints the warning above.)

An order whose outcome is not known (the venue did not answer) keeps counting
toward your max loss until a fresh read from the venue shows it never landed,
or until you restart the CLI. On a venue the CLI cannot read fresh positions
from, it stops counting an order only once it has heard the order's fills. An
order that is cancelled or times out, or whose fills it did not hear before
the position updated, keeps counting (and can block new openings on that side)
until you restart the CLI. Per-account settings (a different max loss, an exempt
account) and planned stops are matched by the account's name, so give the
account the same name in the CLI as in the web app. Amending an order
(`move`, `bump`) is not checked. Cross-trade copies (`cross-trade run`) are
exempt, as in the web app: sizing a copy down would desync it from its leader.
`cross-trade run` says so when it starts with the mode on.
Spot and options are never governed. The last read setting is kept in `enforced-risk.json` (see
[Config files](../operations/config-files.md#files)).

`risk status` prints the settings the CLI is applying and how old its read is.
The rules themselves come from the same engine the web app uses, so the CLI
never applies a different version of them.

### After a lost connection {#enforced-risk-lost-connection}

An opening order that disappeared while the CLI was disconnected may have
filled. Enforced risk keeps counting the part that was not filled, with or
without Auto SL, so a new order on that market can be made smaller or refused.
The message then says why.

- The order counts until your orders and your positions have both been read
  again, and the exchange shows your position on that market or confirms there
  is none. A positions list that is current but not complete is
  not enough when it leaves that market out. The order can therefore still count
  after the [degraded-connection lock](#degraded-connection-lock) has lifted.
- If this lasts more than about 3 seconds, the CLI prints one line naming the
  market and side, and another once it is settled. A short reconnect that
  changes nothing prints nothing.
- If the exchange does not confirm it, the order keeps counting until you
  restart the CLI. After a restart it no longer counts, so check your positions
  first.
- Closing and reduce-only orders are never held up.

---

## Auto SL {#auto-sl}

Auto SL (automatic stop loss) is part of enforced risk mode: while it is on,
every open position on a governed account keeps a reduce-only stop at the
price where it would lose your max loss, and the stop moves when the position
changes. Enable it in Enforced Risk settings in the web or mobile app, where
positions that are already past their max loss are excluded. The setting syncs
across devices. Use `autosl status` to check it or `autosl off` to turn it off
on every device.

**The interactive CLI maintains Auto SL, one device at a time.** Each account
is maintained by exactly one of your devices, chosen by the server (a lease),
so two devices never place a stop for the same position:

- **An open web app tab takes over from the CLI at once.** The CLI asks for
  the lease as a background device; a browser tab you are looking at takes it
  from the CLI, and from then on the CLI places and moves no stop on that
  account, not even one it was in the middle of. A device that already holds
  the lease keeps it while it is open. When it closes, the CLI takes over at
  once, or within about 10 seconds if it closed without saying so.
- **The CLI maintains stops only while it holds the lease.** While another
  device holds it, while the CLI is waiting for an answer, or while its
  connection to the server is down, the CLI does no maintenance: it never falls
  back to maintaining on its own. The one write it makes without the lease is
  moving the stop for an order you send from it (below).
- **It stands down when it cannot see the account.** If no update from the
  account's private stream (orders, positions, fills) reaches the CLI for 10
  seconds, it releases the lease so a device that can see the account takes
  over, and asks for it again when updates resume.
- **It writes nothing on out-of-date settings.** A settings change on another
  device reaches the CLI within seconds; until the CLI has read the new
  settings, and whenever its last read is more than a minute old, it places
  and moves nothing.
- **It runs only in the interactive CLI.** One-shot commands
  (`tealstreet buy ...`, `tealstreet exec ...`) never maintain Auto SL: see
  [one-shot commands](#auto-sl-one-shot).
- **An opening order tightens the stop first, from the CLI that sends it.**
  When an order you type in the interactive CLI adds to a side Auto SL
  protects, the CLI moves that side's stop to the price that holds with the
  order included before it sends the order, even while another device
  maintains the account, as the web app does. If the stop cannot be moved, or
  the settings are out of date, the order is refused and nothing is sent.
- **Right after you start the CLI, an opening order waits for Auto SL.** It
  waits up to 5 seconds for Auto SL to be ready, then goes as above. If Auto SL
  is not ready by then, the order is refused and the message says why.
- **Auto SL's stops trigger on mark price where the exchange offers it.** On
  KuCoin they trigger on last price. Your own stop, or a planned stop sent with
  your order, keeps the trigger price you chose.
- **`breakeven` makes the stop yours.** Auto SL no longer moves a stop you set
  with `breakeven` or with `stop` for the whole position. `move` and `bump` do
  not do this: Auto SL moves its own stop back.
- **It never loosens a stop on a guess.** After a fill, a stop moves farther
  from the market only once the position is seen to include that fill. It can
  still move closer at once.
- **It says when it is waiting.** Sometimes Auto SL cannot place a stop yet, for
  example because the exchange has not listed the balance of the coin your max
  loss is worked out from. After 15 seconds the CLI prints one warning that
  names each position without a stop and what Auto SL is waiting for, and one
  line when the wait ends. If the wait does not end, place your own stop. If it
  says Auto SL sent a stop that is not confirmed yet, don't add a second one. If
  that stop stays unconfirmed for about a minute, the CLI asks for your own.
  `autosl status` lists every wait and when it began. While the exchange's lists
  are out of date, the CLI says it can't tell whether a stop is still there, and
  shows `unknown` when it may not see all your positions.

Leaving the CLI (`exit`, Ctrl+D), turning Auto SL off, removing the account or
logging out releases the lease, so another device takes over at once. Auto SL
warnings (a stop that could not be placed, a position near liquidation) print
once above the prompt and on the alert bar.

### One-shot commands {#auto-sl-one-shot}

A one-shot command ends as soon as its order is placed, so it cannot move a
stop. With Auto SL on:

- **A new position gets Auto SL's stop with the order.** The CLI saves that the
  stop is Auto SL's before the command ends, so your other devices maintain it.
  If that cannot be saved, the command prints a warning.
- **An add is priced on the max loss saved when the position opened**, not on
  one worked out again from your balance now. (If you changed the max loss
  setting since, the new setting applies, as everywhere.) It goes when the whole position, with the stops in
  place now and the add's own stop, stays within that max loss. Otherwise it is
  refused; send it from the interactive CLI, where Auto SL moves the stop first.
- **If the saved max loss cannot be read, the order is refused** and the message
  says why.
- **An opening `chase` or `twap` is refused.** The stop has to move as it fills,
  which only the interactive CLI does. Closing ones start as usual.

---

## Spike rules {#spike-rules}

A spike rule watches one symbol's last traded price and places orders when it
moves by a set amount within a set time, for example "if BTC falls 1% within
30 seconds, close half". Write and turn on rules with [`spike`](./commands.md#spike)
or in the web app. The rules come from the same engine in both.

- **They run while the interactive CLI or the web app is open**, on one device
  at a time per account. An open web app tab takes over from the CLI at once.
  With both closed, no rule runs.
- **A rule fires once per time you turn it on**, or once per cooldown if it
  repeats. Before any order goes out, the firing is claimed on the server, so
  the CLI and the web app can never both fire it. If the claim gets no answer,
  nothing is sent.
- **A rule turned on places real orders without asking.** New and changed rules
  are always off until you turn them on.
- **Opening needs [Auto SL](#auto-sl).** The order is sized down to your max
  loss and carries its stop. `fatfinger`, `budget` and a degraded connection
  stop an opening order as they stop one you type; they never stop a close. The
  web app's Fat Finger Protection limit is also checked at the price of the
  moment the order is sent. If the price has stopped updating by then, a market
  order is not sent and the CLI says so.
- **Locked positions are never closed** by a rule.
- **After the price connection was interrupted**, a rule that was already
  running still sends its closing steps, but no opening ones.
- **An order whose answer is lost is never sent again.** The CLI tells you it
  may still be open.
- **Simulation turns rules off here**: `simulation on` gives the account's
  rules up to another open device, and this CLI places nothing for them. It
  still cancels a limit a rule left waiting and stops its chase. A partly
  filled opening limit on Hyperliquid stays open with its own stop, and the CLI
  says so, because cancelling it would need a new stop.
- **Closing the CLI** cancels the limits its rules placed and stops their
  chases. If it ends without doing so, the next start names what may still be
  open.

Every firing and its orders are printed in the terminal, listed by `spike list`
and, with [`audit on`](./commands.md#audit), kept in the audit log.

---

## Degraded-connection lock

When an account's **private data stream goes stale** (the connection was
up and has lost its heartbeat), commands that **open or increase
exposure** are blocked — your position/order snapshot can't be trusted,
so firing new orders blindly is unsafe:

```text
buy $100                 # error: connection degraded — refusing to open exposure
scale buy $1000 into 10  # blocked
twap buy $500 into 5 over 30   # blocked (won't start the task)

buy $100 reduce          # OK — reduce-only reduces risk
close BTCUSDT            # OK
cancel                   # OK
nuke                     # OK
```

Multi-symbol `buy` / `sell` recheck health before each exposure-increasing
send. If health degrades during an earlier write, later sends stop. Accepted
order IDs and budget charges remain recorded, and automatic whole-command
retry is refused even when an accepted write returned no order IDs.

Risk-**reducing** actions (`close`, `cancel`, `nuke`, and any
`reduce`-only order) stay allowed so a degraded connection can never trap
you in a position you can't exit. The lock **fails open** — if the
private stream was never up or the exchange doesn't report health, it
doesn't block. Run `health` to see connection status. Source:
`BaseCommand.healthGate`.
