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
(`buy`/`sell`/`scale`/`swarm`) charges its USD notional against the total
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
there.

An order for a symbol whose market has not loaded yet is also refused rather
than sent unrounded. On a global `close`, that refusal is per position — one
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
Spot and options are never governed. The last read setting is kept in `enforced-risk.json` (see
[Config files](../operations/config-files.md#files)).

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
