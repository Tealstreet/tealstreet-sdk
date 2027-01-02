---
title: Commands
sidebar_position: 1
---

# Commands

Every command available at the REPL, alphabetical. For the size/price grammar
that fills the `<size>` / `<price>` slots below, see
[Sizing & prices](./sizing-and-prices.md). For chain operators (`;` / `&`),
loops, and conditionals, see [Workflow](./workflow.md).

> **Web vs standalone** — most commands run identically in the in-app web CLI
> and the standalone binary. Exceptions are flagged with **standalone-only**.
> See [Web CLI subset](./web-cli.md) for the full split.

---

## Symbols {#symbols}

Wherever a command takes a symbol, write it the way you think of it. The CLI
reads it with the same symbol resolver as the web app and picks that market on
the account you are trading, in the account's own spelling:

| You type                    | On Bybit (USDT and USDC perps) | On Hyperliquid | On Kraken Futures |
| --------------------------- | ------------------------------ | -------------- | ----------------- |
| `btc`                       | `BTCUSDT`                      | `BTC-PERP`     | `PF_XBTUSD`       |
| `BTCUSDT`, `BTC/USDT:USDT`  | `BTCUSDT`                      | refused        | refused           |
| `BTCUSDC`                   | `BTCPERP`                      | `BTC-PERP`     | refused           |
| `XBTUSD`, `BTC/USD`         | refused                        | refused        | `PF_XBTUSD`       |
| `BYBIT:BTCUSDT.P`           | `BTCUSDT`                      | refused        | refused           |

- **An order never goes to a market you did not type.** A quote, venue or
  product you write must be one the account lists. Otherwise nothing is sent,
  and the error names the markets you can type instead:
  `BTCUSDT` on Hyperliquid is refused and offers `BTC-PERP`.
- **An `EXCHANGE:` prefix names a venue.** `BINANCE:BTCUSDT.P` is refused on a
  Bybit account; TradingView's ticker without the prefix (`BTCUSDT.P`) works
  wherever that pair is listed. On Hyperliquid a prefix may also name a builder
  DEX (`xyz:nvda`).
- **`.P`, `PERP` and `SWAP` name a perp**, and TradingView's `BYBIT:BTCUSDT`,
  with no `.P`, names the spot pair.
- **A bare base takes its USDT market**, or the account's only quote where it
  lists no USDT one (Hyperliquid, Kraken Futures). A name that fits several
  markets equally is refused with the choices.
- **`XBT` is BTC**, and Hyperliquid's `k` prefix is 1000: `1000pepe` and
  `kpepe` both select `1000PEPEUSDT` on Bybit and `KPEPE-PERP` on Hyperliquid.
- **A multiplier is its own instrument.** `pepe` never selects `1000PEPEUSDT`,
  whose price is 1000× PEPE's; type `1000pepe`.
- **A venue's own market id works too**: on Lighter `symbol 69` focuses `VVV`.
  Order commands never read a bare number as a symbol; it is a size.
- **No prefixes, no guesses.** `eth` never selects `ETHFIUSDT`, and a typo such
  as `BTCUSDX` is refused rather than routed to a nearby market.
- **`whitelist` and `fatfinger` read more strictly**, because every account
  shares their lists: see [Fatfinger](./safety.md#fatfinger).

---

## Trading

### `buy` / `sell` &nbsp; _(aliases `b`, `s`)_ {#buy-sell}

Place a market, limit, or `best`-priced order on the focused symbol, with
optional reduce-only / post-only / bracket stop-loss and take-profit.

| Form                         | Result                                    |
| ---------------------------- | ----------------------------------------- |
| `buy $100`                   | Market buy $100 notional                  |
| `buy 100$`                   | Same — suffix form                        |
| `buy 50%bal`                 | 50% of free balance                       |
| `buy SYMBOL $100`            | Symbol override (leading or trailing)     |
| `buy WIF,ENA $100`           | Multi-symbol fan-out (comma list)         |
| `buy $100 at 50000`          | Limit at absolute price                   |
| `buy $100 at +100` / `at 1%` | Limit at relative / percent offset        |
| `buy $100 at 50000 reduce`   | Reduce-only limit                         |
| `buy $100 at 50000 po`       | Post-only limit                           |
| `buy $100 SYMBOL at 50000`   | Limit on a named market (the symbol may also follow the price) |
| `buy $100 best`              | Limit at best bid (buy) / best ask (sell) |
| `buy $100 stop 49500`        | Bracketed entry with attached stop loss   |
| `buy $100 at 50000 stop 49500 tp 51000` | Entry with both attached brackets |
| `sell $100 at 50000 stop 50500 tp 49000` | Short entry with both brackets |

**Unknown order arguments refuse the entire command before any order is sent.**
Symbol overrides are read as described in [Symbols](#symbols); a token that
names no market is refused, and a prefix never selects one. Every member
of a buy/sell/chase symbol list must resolve. TWAP and swarm accept one symbol
per command. Repeated targets are refused after resolving aliases, including
`BTC,BTCUSDT` when both select the same market. A loaded alias such as `NEXT`
is a symbol in a symbol slot; keywords belong to the command and position
where they are parsed. Conflicting side selectors such as
`bump buy +100 --sells` are refused before any amendment. Duplicate or
conflicting modifiers and numeric operands with trailing text are refused. `po` requires `at PRICE` or `best`; it cannot be
applied to a market order.

On OKX an attached stop or target on the wrong side of the price is refused and
nothing is sent, as long as the CLI has a price from the last five seconds to
check it against. Without one, the entry can go in and OKX then refuses its stop
or target. When an entry goes in but its stop or target is refused, on any exchange
that places them separately, the error says what is open without a stop and
names the order ID. Do not send the order again. If the position is open, add the
stop with `stop PRICE`. If the entry is still waiting to fill, `stop` has no
position to protect: cancel it with `cancel ORDER_ID` and place it again with a
valid stop.

Use `stop PRICE` for an attached stop loss and `tp PRICE` for an attached
take-profit on `buy`/`sell` (market, limit, or `best`). Relative prices use the
current ticker, just like `at`. `sl=PRICE` and `tp=PRICE` are not supported:
they refuse with a syntax hint. Both brackets go through the existing shared
order preparation and venue bracket handling; venue restrictions still apply.
For a take-profit on an existing position, use `stop at PRICE`: above the mark
for a long, below the mark for a short.

`reduce` cannot be combined with `stop` or `tp`: the legs would outlive the
position they close, so the command is refused before anything is sent ("A
stop-loss or take-profit can't be attached to a reduce-only order. Place it as
its own order."). Place the stop separately with the `stop` command.

On Paradex, a limit order that may rest cannot carry `stop` or `tp`: the exchange
has no way to tie them to an order that has not filled, so the entry would fill
without its stop. The whole command is refused before anything is sent, `best`
and `po` orders included. Place the stop once the entry fills, or use a market
order, which can still carry both.

**`at` is required for a limit order.** `buy 100$ 50000` is not a limit — there
is nothing for the price to attach to, so it would be a market order with a
stray number. Any leftover bare number is rejected with "did you mean
`at <price>`?" regardless of size. This used to apply only to numbers ≥ 100,
which meant a coin quoted in cents silently market-filled instead.
[fatfinger](./safety.md#fatfinger) checks fire per-order.

Source: `packages/cli-core/src/commands/trading/BuyCommand.ts`, `SellCommand.ts`.

---

### `stop`

Reduce-only stop loss or take-profit. Decided by trigger price vs mark.
A trigger on the profit side of the market is a take profit, not a stop, and the
command says so: on a long, `stop 1%` prints `Placing a take profit order, not a stop`.

`at` is optional — `stop 18500` and `stop at 18500` do the same thing.

| Form                             | Result                                       |
| -------------------------------- | -------------------------------------------- |
| `stop 18500`                     | Market stop for full focused position        |
| `stop at 18500`                  | Same, with the optional `at`                 |
| `stop $entry -1%`                | 1% below entry                               |
| `stop buy at +100`               | Explicit side (when hedge-mode is ambiguous) |
| `stop $500 at 18500`             | Partial-size stop                            |
| `stop at 3000 ETHUSDT`           | Symbol override                              |
| `stop at 18400 trigger 18500`    | **Limit** stop — trigger ≠ limit price       |

On a spot market a `stop sell` needs a size (`stop sell $500 at 18500`), because
there is no position for it to cover. Without one it is refused.

Bare negative offsets such as `stop -1%` are
[refused for now](./sizing-and-prices.md#negative-offsets).

A limit stop with no size covers the position's size when you place it and does
not grow with the position. OKX, Phemex and Bitget hold limit stops; on other
exchanges the command is refused and nothing is placed.

On a spot market `stop buy` closes nothing, so it is an ordinary buy that waits
for its trigger, not a reduce-only one: it needs a size (`stop buy $500 at 1%`)
and follows the same [fatfinger](./safety.md#fatfinger) and
[budget](./safety.md#budget) limits as `buy`. Without a size it is refused. `stop sell` works as it does elsewhere.

Source: `StopCommand.ts`.

---

### `be`

Move the protective stop to break-even. Alias: `breakeven`.

Break-even is the price at which closing what is LEFT of the position leaves
you flat overall — your entry, moved by whatever the position has already
banked. Take $1,000 of profit on a 1-contract long from $50,000 and break-even
is $49,000: you can exit that much lower and still come out even. The same
$1,000 moves a short's break-even UP.

**This places the stop at your ENTRY price.** It does not account for profit
already banked, so on a position you have taken partial profit on it is not the
same number as the chart's B/E line.

That is a data problem rather than a missing feature. The venues that report a
per-position realised figure disagree about what it means — some report a
lifetime total for the symbol, some keep reporting it after the position has
closed, some fold funding and fees in, and on inverse contracts it is
denominated in the base currency. Placing a stop on any of those would be worse
than placing it at entry.

| Form         | Result                           |
| ------------ | -------------------------------- |
| `be`         | Stop at your entry price         |
| `be +3%`     | 3% **above** entry               |
| `be $entry -0.5%` | 0.5% **below** entry        |
| `be +100`    | Absolute offset, same directions |
| `be ETHUSDT` | Symbol override                  |

An offset is relative to **entry**, not to the mark, and it is a plain
direction rather than a side-aware one: `+` is always up the price axis. On a
LONG, `be +3%` is the one you want — it puts the stop above entry and locks a
little in. On a SHORT the profitable side is DOWN, so the same buffer is
`be $entry -3%`; `be +3%` there widens the stop instead of tightening it. A bare
`be -3%` is [refused for now](./sizing-and-prices.md#negative-offsets).

**It replaces stop losses only — your take-profits are left alone.** Writing this
by hand as `cancel stops; stop $entry` does not do the same thing: `cancel
stops` means "everything that is not a limit or a market", which includes every
rung of a TP ladder. It also leaves you without a stop if the new one is refused.

**On accounts the CLI trades itself, `be` never cancels your old stop first.** The rest of
this section describes those accounts. On accounts our servers run (Hosted), `be` still
cancels the old stop first, so you can be left without a stop if the new one is refused or
if you are underwater. Check your stop after `be` there.

A stop that covers the whole position is edited. `be` places the new stop first and then
removes the old ones when:

- you only have smaller stops;
- your stop has a limit price; or
- you trade on BingX, where an edit can lose the stop, or on Derive, which can't edit one.

On Derive the stop covers the size you hold now. If you add to the position, run `be` again.
If the position closes while `be` runs there, `be` can't confirm that and exits 1.

It removes them only once the exchange's own open orders show the new stop, and only
then says "Stop moved". `be` exits 1, and names the stops it knows of, when:

- **The new stop is refused.** Your old stop stays.
- **An edit fails halfway.** Many exchanges edit a stop by cancelling and placing it
  again. If the old stop can't be put back, `be` says it may be gone. Check your
  position right away.
- **The new stop isn't confirmed within about 10 seconds.** Your old stops stay, so you may
  have both the old and new stop open. `be` counts only a stop it can tell is its own,
  not a similar one attached to an entry that hasn't filled.
- **The CLI can't confirm it at all.** On Bitunix, KuCoin, MEXC and WOO, `be` can't prove
  the new stop is listed, so it keeps your old stops. Check, then cancel them. With no old
  stops to remove, it exits 0 and says "New stop accepted" instead of "Stop moved".

OKX, Binance and Bitunix hold one whole-position stop. If yours has a limit price, they
may refuse `be` every time. Replace it with a market stop by hand.

A stop attached to an entry order that hasn't filled is left alone.

**If you are underwater, `be` keeps your stop and adds a take profit.** Break-even on
a losing position sits on the far side of the market, where an order can only be a
take profit. `be` places that, leaves your stop where it is, and says which price it
is at, or that you have no stop loss.

Right after an entry, break-even is almost the market price, so many exchanges
refuse the order. Run `be` again once the price has moved.

**Fees are not included**, because a live position does not carry them — so
this is break-even on price, and the round trip still costs you the taker fee.
The chart's B/E line in the web app reads accumulated fee data the CLI cannot
see, so the two can differ slightly for that reason.

Source: `BreakevenCommand.ts`.

---

### `trail`

A trailing stop on the open position — the "runner" leg. The stop follows the
market and never moves against you.

| Form                                 | Result                            |
| ------------------------------------ | --------------------------------- |
| `trail 20%`                          | Stop 20% behind the current price |
| `trail 500`                          | Absolute distance                 |
| `trail 20% ETHUSDT`                  | Symbol override                   |
| `when (price >= 0.0716) (trail 20%)` | Arm it once price gets there      |

**Distance is measured from the CURRENT price, not from your entry** — that is
what a trailing stop means to the venue.

**The whole position trails.** Bybit implements this through its position-level
trading-stop endpoint, which takes no amount, so a partial-size runner is not
expressible. Size the runner by taking profit on the rest first.

Not every venue has trailing stops. On one that does not, this refuses by name
rather than sending an order the venue will reject.

Source: `TrailCommand.ts`.

---

### `close` &nbsp; _(alias `c`)_ {#close}

| Form                       | Result                               |
| -------------------------- | ------------------------------------ |
| `close`                    | Full close, focused symbol           |
| `close SYM,SYM2`           | Full close, named symbols            |
| `close long` / `short`     | Hedge-side disambiguator             |
| `close longs` / `shorts`   | All long / short positions globally  |
| `close all` / `allpos`     | Every open position                  |
| `close 50%` / `close $100` | Partial close of focused             |
| `close longs 50%`          | Partial close of every long globally |

A full close (`close 100%` included) reports success only once the exchange
shows the position is gone. If part of it is still open, or that isn't confirmed
yet, the command fails and says so. When your resting close orders reduce the
size of a close, the command prints the reduced size.

**When nothing is open, `close` says so and exits 0**: "No open position on X", or
"No open positions" for the global variants. With several symbols, it closes the ones
that are open and names the rest.

**If a position might be missing from the list, `close` checks before it calls anything
closed.** That is when the one you name isn't listed, when only one side is listed in hedge
mode, always for the global variants, and whenever the list is out of date after a dropped
connection. It closes what is listed first (a partial close checks
first, and isn't sent if your position can't be read while the list is out of date), asks the exchange again where it can, and closes what that shows too. If the list
can't be confirmed, `close` says a position may still be open and exits 1, even when it closed
others.

On exchanges with no reduce-only close, such as Coinbase US futures, every `close` and `nuke`
checks the position first while the list is out of date. If it can't be read, or is now on the
other side, `close` isn't sent and says why.

Plain `close` closes both legs in hedge mode.

Global variants (`longs`, `shorts`, `all`, `allpos`) honor the
[whitelist](./safety.md#whitelist). Source: `CloseCommand.ts`.

---

### `cancel` &nbsp; _(alias `x`)_

Use the filter forms below, optionally followed by one market name
(`cancel buys BTCUSDT`). Filters must come before the market. Unsupported
combinations, leftover arguments, and incomplete market names return an error
without cancelling orders; `cancel BTCUSDT buys` is refused.

An unfiltered market token must name a market as described in
[Symbols](#symbols) (`cancel BTCUSDC` selects `BTC-PERP` on Hyperliquid).
Filter keywords and arbitrary market prefixes never select cancel-all.

ID suffixes and comma-separated IDs honor an explicit market:
`cancel 1234 ETHUSDT` only matches ETHUSDT orders. Without a market, ID matches
search all open orders on the account.

| Form                          | Result                                          |
| ----------------------------- | ----------------------------------------------- |
| `cancel`                      | All orders, focused symbol                      |
| `cancel ETHUSDT`              | All orders, named symbol                        |
| `cancel buys` / `sells`       | Side filter                                     |
| `cancel limits` / `stops`     | Kind filter                                     |
| `cancel buy stops` / `sell …` | Stops and take-profits of one side              |
| `cancel ro` / `xro`           | Reduce-only / excluding reduce-only             |
| `cancel buys ro ETHUSDT`      | Compose filters                                 |
| `cancel top 3` / `bottom 5`   | Sorted by price (top = highest)                 |
| `cancel first 2` / `last 1`   | Sorted by last update                           |
| `cancel from 49000 to 50000`  | Price-range, limits only                        |
| `cancel <id>` / `<id-suffix>` | Matching open orders (suffix ≥ 3 chars)         |
| `cancel <id1>,<id2>,…`        | Comma list — what `cancel @capturedVar` becomes |

Source: `CancelCommand.ts`.

---

### `bump`

Shift open **limit** orders by a price delta. Stops are untouched.

| Form                       | Result                            |
| -------------------------- | --------------------------------- |
| `bump +10`                 | Shift every limit by +10, focused |
| `bump ETHUSDT +10`         | Symbol override                   |
| `bump buy +10`             | Side filter                       |
| `bump top 3 +5`            | Top-N price selector              |
| `bump 100 --buys`          | Legacy flag form — still accepted |

Source: `BumpCommand.ts`.

---

### `move` &nbsp; _(alias `mv`)_

Move a specific limit order by ID (full or unique prefix).

| Form                        | Result          |
| --------------------------- | --------------- |
| `move <orderId> 50000`      | Absolute        |
| `move <orderId> +10`        | Relative offset |

Downward offsets are [refused for now](./sizing-and-prices.md#negative-offsets);
use an absolute price.

Source: `MoveCommand.ts`.

---

### `scale`

Ladder **N limit orders** between two prices, split evenly.

```text
scale <buy|sell> <size> into <N> from <p1> to <p2> [reduce] [taker] [SYMBOL]
```

| Modifier           | Effect                                                   |
| ------------------ | -------------------------------------------------------- |
| `reduce`           | Reduce-only                                              |
| `taker`            | Drop the default post-only TIF                           |
| `cubic` / `icubic` | _Accepted but distribution is still even (no-op today)._ |

Examples:

```text
scale buy 10 into 10 from 31000 to 32000
scale sell $1000 into 25 from 50000 to 48500 reduce
scale buy $1000 into 10 from 3000 to 2950 ETHUSDT
```

Source: `ScaleCommand.ts`.

---

### `swarm`

Fire **N concurrent market orders** summing to `<size>`.

```text
swarm <buy|sell> <size> into <N> [reduce] [irregular] [SYMBOL]
```

| Modifier    | Effect                                    |
| ----------- | ----------------------------------------- |
| `irregular` | Randomise slice weights in `[0.5x..1.5x]` |
| `reduce`    | Reduce-only                               |

Errors before any order is sent if a slice would round to zero.
Source: `SwarmCommand.ts`.

---

### `chase`

Passive limit at top of book that re-pegs to best bid / ask. Runs as a
background task — list with [`chasers`](#chasers), kill with `kill <id>`.

| Form                                 | Result                                        |
| ------------------------------------ | --------------------------------------------- |
| `chase buy $100`                     | Chase on focused symbol                       |
| `chase sell 50% reduce`              | Reduce-only chase                             |
| `chase buy WIF,ENA $100`             | Multi-symbol fan-out                          |
| `chase sell %all% 20% reduce`        | All positions on the implied side             |
| `chase buy $100 to 1%`               | Terminate-at distance (price-walk guard)      |
| `chase buy $100 to 49500` / `to $50` | Same, abs / dollar form                       |
| `chase cancel`                       | Stop newest active chaser + cancel rest order |
| `chase cancel keep`                  | Stop chaser but leave the order in book       |

If Phemex refuses a cancel because trading is busy, the CLI shows the affected
order IDs. Check Open Orders and cancel any that are still resting.

Source: `ChaseCommand.ts`.

---

### `chasers`

| Form                  | Result                       |
| --------------------- | ---------------------------- |
| `chasers`             | List active + recent chasers |
| `chasers cancel <id>` | Cancel by id-prefix          |
| `chasers cancel all`  | Cancel all chasers           |

Source: `ChasersCommand.ts`.

---

### `twap`

Spread an order over time. Three forms accepted.

```text
twap buy <size> [SYMBOL] into <N> over <minutes> [reduce] [chaser]
twap chase buy <size> into <N> over <M> [reduce] [timeout <pct> <action>] [fail <action>]
twap buy <size> duration=1h slices=10        # legacy key=value form
```

`twap chase` runs a chaser per slice. Defaults: `timeout 50% market`, `fail market`.
Action ∈ `{market, next}`. `<pct>` ∈ `(0, 100]`.

| Management              | Result            |
| ----------------------- | ----------------- |
| `twap list`             | List all TWAPs    |
| `twap stop <id-prefix>` | Stop by id-prefix |
| `twap stop all`         | Stop all TWAPs    |

`reduce` places every slice reduce-only: market slices, each `twap chase`
chaser, and the market order for a timed-out chaser's remainder. A reduce TWAP
therefore cannot overshoot into the other side. It also skips the fatfinger
check and stays allowed while the private stream is degraded.

Source: `TwapCommand.ts`.

---

### `nuke`

Cancel + close everything. Up to 3 retries internally.

| Form                | Result                            |
| ------------------- | --------------------------------- |
| `nuke` / `nuke all` | Cancel all orders + close all pos |
| `nuke positions`    | Close all positions only          |
| `nuke orders`       | Cancel all orders only            |

Source: `NukeCommand.ts`.

---

### `leverage` &nbsp; _(alias `lev`)_

| Form                  | Result                            |
| --------------------- | --------------------------------- |
| `leverage`            | Read (only if a position is open) |
| `lev BTCUSDT` / `lev show BTCUSDT` | Read a named loaded symbol |
| `lev 5`               | Set 5x on focused symbol          |
| `leverage 10 ETHUSDT` | Set 10x on named symbol           |

`lev` changes leverage only. `lev 50 isolated` and `lev 50 cross` are refused
before changing leverage; they do not request a margin-mode change. Switch
margin mode with [`marginmode`](#marginmode), then set leverage with
`lev <n> [SYMBOL]`.

Strings like `-5`, `5x`, `2..5` are rejected loudly. Source: `LeverageCommand.ts`.

---

### `marginmode` &nbsp; _(alias `mmode`)_

| Form                              | Result                                     |
| --------------------------------- | ------------------------------------------ |
| `marginmode`                      | Read the focused symbol's margin mode      |
| `marginmode ETHUSDT`              | Read a named loaded symbol                 |
| `marginmode isolated`             | Switch the focused symbol to isolated      |
| `mmode cross ETHUSDT`             | Switch a named symbol to cross             |

The read uses the open position, then the venue's reported setting for a flat
symbol, then asks the venue. If none of them has a mode, it prints `unknown`
rather than guessing.

A switch is a write, so it is skipped in simulation mode and recorded by
`audit`. It is refused before anything is sent when the venue does not offer
that mode (for example `isolated` on Paradex or OKX), or when the symbol is a
spot market, which has no margin mode. On a venue that offers only one mode
(OKX, WOO X, Paradex), asking for that mode sends nothing: the CLI says there
is nothing to switch, or refuses if the symbol is still reported in the other
mode. Otherwise the venue
decides, and a refusal is printed with the venue's reason. Common reasons:

- **An open position or order on the symbol.** Binance, Bybit and Lighter,
  among others, refuse to switch until it is closed. Close it first.
- **The venue or account doesn't allow the switch through the API.** Examples
  are Bitrue, Crypto.com, GRVT, Backpack, Coinbase and Binance portfolio-margin
  accounts.

On **Bybit and BloFin** the mode applies to the whole account, and the
confirmation says so. BloFin accepts the switch while positions are open, but
a symbol with an open position keeps its old mode until that position closes.
The CLI warns when that can happen. Check a symbol with `marginmode SYMBOL`.
Lighter's switch applies to one market.

`marginmode` is standalone-only for now. In the web CLI, switch margin mode
with the position's margin selector instead.

Source: `MarginModeCommand.ts`.

---

### `max`

Largest possible order size given free balance × current leverage.
Falls back to 1x with a note if no position is open. Source: `MaxCommand.ts`.

---

### `orders` &nbsp; _(alias `o`)_

| Form                  | Result                                 |
| --------------------- | -------------------------------------- |
| `orders` / `o`        | Open + creating orders, focused symbol |
| `orders --all` / `-a` | Multi-account view across all symbols  |

Source: `OrdersCommand.ts`.

---

### `positions` &nbsp; _(alias `ps`)_

| Form                       | Result                          |
| -------------------------- | ------------------------------- |
| `positions` / `ps`         | Focused symbol                  |
| `positions long` / `short` | Side filter                     |
| `positions --all` / `-a`   | Multi-account view, all symbols |

Source: `PositionsCommand.ts`.

---

### `position` &nbsp; _(aliases `p`, `pos`)_

Card-style display for a single position (size, entry → mark, uPnL, liq,
leverage). `pos btc` reads the symbol as described in [Symbols](#symbols); a
bare base prefers a market you hold a position on. A written quote
means that market, held or not, and is refused where the account does not list it.
`show` modifier is a no-op.
Source: `PositionCommand.ts`.

---

### `margin` &nbsp; _(aliases `balance`, `bal`)_

| Form             | Result                   |
| ---------------- | ------------------------ |
| `margin` / `bal` | Account margin / balance |
| `bal --all`      | Multi-account view       |

In every `--all` view the demo account has its own row but is left out of the total.

Source: `MarginCommand.ts`.

---

### `spot`

Spot balances when the exchange exposes them. `spot --all` for multi-account.
Source: `SpotCommand.ts`.

---

### `last-price` / `mark-price` / `index-price`

Read live price from the focused or named ticker(s).

| Aliases (in order)       | Reads      |
| ------------------------ | ---------- |
| `last-price`, `lp`, `l`  | last trade |
| `mark-price`, `mp`, `m`  | mark       |
| `index-price`, `ip`, `i` | index      |

All accept a trailing comma-separated symbol list. Source: `PriceCommand.ts`.

---

### `echo` &nbsp; _(alias `say`)_

Print args after [variable substitution](./variables.md). `echo @hi` **does**
ratchet a tracker on read; `print @hi` does not. Source: `EchoCommand.ts`.

---

### `chart` &nbsp; _(standalone-only)_

ASCII candlestick chart with position + open-order overlays.

| Form               | Result                                |
| ------------------ | ------------------------------------- |
| `chart`            | 1h, 30 candles, focused               |
| `chart 15m`        | Timeframe override                    |
| `chart 4h 50`      | Timeframe + bar count (capped at 100) |
| `chart 1d ETHUSDT` | Symbol override                       |

Source: `ChartCommand.ts`.

---

## Session

### `symbol` &nbsp; _(aliases `sym`, `switch`)_

Change the focused symbol: `switch BTCUSDT`. A symbol typed alone at the
prompt (`btc<enter>`, `BTCUSDT.P<enter>`) is shorthand for this; a bare
number never is.

A bare ticker is resolved for you — `sym btc` focuses `BTCUSDT`; see
[Symbols](#symbols) for every form it reads. A written quote picks that
market when the account lists it, so `sym btcusdc` focuses the USDC one. A
symbol that names no market is rejected here rather than accepted and failing
on your next order. If you type it while the account is still connecting, the
CLI looks it up once the account's markets have loaded. If none fits, it says so
and goes back to the symbol you had. A command or script you typed before that
message is not run on the old symbol: it fails, nothing is sent for it, and the
rest of its line stops. Commands you type afterwards run on the symbol shown.

Source: `SymbolCommand.ts`.

### `markets` &nbsp; _(aliases `mkt`, `m`)_

List available markets in a 4-column grid. Source: `MarketsCommand.ts`.

### `check` {#check}

Say what a listed contract is a claim on. Venues like Bybit list tokenized
equities, ETFs, metals, and FX pairs beside crypto perps on the same endpoints
with the same symbol shape — `SHOPUSDT` looks exactly like `SOLUSDT` and does
not trade like it.

| Form             | Example output                                                                         |
| ---------------- | -------------------------------------------------------------------------------------- |
| `check BTCUSDT`  | `BTCUSDT on bybit: crypto perpetual`                                                   |
| `check SHOPUSDT` | `SHOPUSDT on bybit: tokenized equity (SHOP) — may require signing a trading agreement` |
| `check XAUUSDT`  | `XAUUSDT on bybit: tokenized commodity — may require signing a trading agreement`      |

`check` is a READ, not an eligibility check. The venue decides whether a given
account may open a position on a non-crypto contract based on calendars and
agreements; only the instrument's class is public. If the symbol argument is
omitted, the focused session symbol is used.

Order writes (`buy`, `sell`, `stop`, `scale`, `close`, `be`) run the same
preflight automatically and refuse before touching the venue when the symbol
is non-crypto. Bybit's `symbolType` is read today; other venues report
"classifier not implemented" and never refuse.

Source: `CheckCommand.ts`.

### `status` &nbsp; _(alias `st`)_ {#status}

Account / exchange / symbol of the current session. Source: `StatusCommand.ts`.

### `connection` &nbsp; _(aliases `conn`, `ws`)_ {#connection}

| Form                              | Result                      |
| --------------------------------- | --------------------------- |
| `conn`                            | WS health, current account  |
| `conn --all`                      | Multi-account               |
| `conn reconnect` / `ws reconnect` | Force a fresh WS connection |

Source: `ConnectionCommand.ts`.

### `help` &nbsp; _(aliases `?`, `h`)_

`help` for general index, `help <cmd>` for a specific command.

### `prompt`

Configure the REPL prompt format. See [Output → Prompt](./output.md#prompt).
Source: `PromptCommand.ts`.

### `clear` &nbsp; _(alias `cls`)_

Clear screen.

### `login`, `logout`, `auth` &nbsp; _(standalone-only)_

OAuth flow: the browser page asks you to click **Sign in the CLI** after you
sign in. `whoami` shows the current logged-in user. Listens on port 9876
for the OAuth callback.

### `logs` / `log` / `clearlogs` &nbsp; _(standalone-only)_

| Form                       | Result                       |
| -------------------------- | ---------------------------- |
| `logs`                     | Print the log file path      |
| `logs clear` / `clearlogs` | Wipe `~/.tealstreet/cli.log` |

### `audit` &nbsp; _(standalone-only)_ {#audit}

Audit settings belong to the current login. An old chain resuming after a login
change cannot toggle the new user's audit setting.

Durable, append-only log of **write-ops** (orders / cancels / closes /
leverage / margin-mode switches). **Off by default.** When on, each write-op appends a JSON line
to `~/.tealstreet/audit.log` with timestamp, account, the command, and
the result (ok + order IDs, or the error) — including failed attempts.

| Form             | Result                                |
| ---------------- | ------------------------------------- |
| `audit`          | Show status + log path                |
| `audit on`       | Enable the write-op audit log         |
| `audit off`      | Disable                               |
| `audit tail [N]` | Print the last N entries (default 20) |

Reads (positions / orders / watch / etc.) are never logged — only
exposure-affecting writes. Script-driven writes are captured too:
`script:<name>` internal write ops (orders, cancels, updates, closes,
leverage) are logged (prefixed `[script]`) along with the named
invocation. Every write from one typed line shares a **`runId`** (shown
as `run=<id>` by `audit tail`), so all the orders from a `repeat 10` or
a single script run group together. **Fills are attributed back** to the
order that produced them: when a tracked order fills, a `[fill]` entry is
logged with the same `runId` and a `← <originating command>` pointer
(unattributable fills — placed before auditing was on, or in a prior
process — are skipped). The log is append-only but **size-capped**: past
~5 MB the live `audit.log` rolls to `audit.log.1` (one backup) so disk
use stays bounded; `audit tail` reads from the end and dips into the
backup when needed. Source: `audit-log.ts`, `script-adapter.ts`.

### `footer` &nbsp; _(standalone-only)_ {#footer}

Switching login clears the previous user's footer and loads the new user's saved
layout. Pending redraws from the old login are discarded.

Controls the persistent **bottom status footer** — a pinned line at the
bottom of the terminal, above which your prompt and output live, showing
always-on live data (connection, account, symbol, balance, PnL, clock,
…). It updates in place ~once a second and is a glanceable companion to
the transient alert bar directly above it. It is hidden inside tmux and GNU
screen, where pinning would cost your scrollback (see
[Scrollback](./output.md#scrollback)). **On by default** — `footer off` opts out
(persisted). The setting + layout live in `~/.tealstreet/config.json`
(`footer` block — see [config files](../operations/config-files.md)).

| Form                               | Result                                                  |
| ---------------------------------- | ------------------------------------------------------- |
| `footer`                           | Show on/off state + the current segment layout          |
| `footer on` / `footer off`         | Enable / disable the footer (persisted)                 |
| `footer list`                      | List the configured segments with their indices         |
| `footer reset`                     | Reset the layout to the default set                     |
| `footer add <type> [right]`        | Append a segment, optionally to the right-aligned group |
| `footer add script <name> [right]` | Append a custom-script segment (see below)              |
| `footer remove <index>`            | Remove the segment at the given index                   |

Built-in segment types: `connection`, `account`, `symbol`, `balance`,
`pnl` (focused-symbol uPnL $ + %), `totalpnl`, `position`, `mark`,
`last`, `funding`, `clock`, `version` (the CLI version — in the default
layout; `footer remove` it if you don't want it), `text`. All read
already-streamed state — no extra API calls. Each segment can set `group` (`left` / `right`) and a
`color` override in the config file.

**`script` segments** show the return value of one of your
[custom scripts](#scripts): `footer add script <name>` runs the named
script ~once a second and renders the string it returns. These runs are
**hard read-only** — capabilities are forced so the script cannot place or
cancel orders or call `runCommand` (any such call fails); only reads work.
They're also silent (the script's `print()` output is suppressed — only
the return value is used) and time-boxed (a slow or throwing script shows
a small error token like `!myfooter` and never blocks the footer).

Example footer script (`~/.tealstreet/scripts/risk.ts`):

```ts
export const meta = { name: 'risk', targets: ['core', 'cli'], capabilities: { accounts: [], writes: [] } };
export default function (_args, api) {
  const p = api.getPositions()[0];
  return p ? `risk ${typeof p.notional === 'number' && Number.isFinite(p.notional) ? p.notional.toFixed(0) : '—'}` : 'flat';
}
```

Source: `footer.ts`, `footer-segments.ts`, `scroll-region.ts`,
`repl.ts` (`runFooterScript`).

### `update` &nbsp; _(standalone-only)_

`update` runs the binary updater. `update --check` / `-c` does a version check only.

### `exit` / `quit` &nbsp; _(standalone-only)_

Stops monitors, listener, exchanges, then `process.exit(0)`.

---

## Accounts

### `account` &nbsp; _(aliases `acc`, `use`)_

| Form                             | Result                             |
| -------------------------------- | ---------------------------------- |
| `account mybybit`                | Switch focused account by name     |
| `account 1` / `account -# 1`     | By 1-indexed number                |
| `account enable acc1 acc2`       | Start streaming for named accounts |
| `account enable --all`           | Start streaming for every account  |
| `account disable acc1` / `--all` | Stop streaming                     |

Switching to an account that is still connecting, for example right after the
CLI starts, waits for that connection instead of opening a second one.
If the connection fails, `account` fails too and a chain stops there.

Disabling a Phemex account stops its scheduled TWAPs and blocks new orders
while the CLI finishes chaser cleanup. Check any orders named in a warning.

Source: `AccountCommand.ts`.

### `accounts` &nbsp; _(alias `config`)_

| Form                                                                                                         | Result                                                                                     |
| ------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------ |
| `accounts` / `accounts list`                                                                                 | List all configured accounts                                                               |
| `accounts add -n <name> -e <ex> -k <key> -s <secret>`                                                        | Add — use `--tealstreet-proxy [--proxy-region <region>]` to match web "Use Tealstreet IPs" |
| `accounts add -n <name> -e paradex -k <subkey-private-key> --paradex-address <addr> --subkey-address <addr>` | Add Paradex with the same credential fields as web                                         |
| `accounts import <json>`                                                                                     | Import from web export JSON                                                                |
| `accounts remove <name>` / `--all`                                                                           | Remove (tombstoned for 30 days)                                                            |
| `accounts enable <name…>` / `disable <name…>` / `--all`                                                      | Bulk streaming control                                                                     |
| `accounts enabled` / `streaming` / `active`                                                                  | List only streaming accounts                                                               |
| `accounts help`                                                                                              | Full reference                                                                             |

Manual account creation is validated by the shared safe-cex account contract
used by web. Exchange-specific fields include `--passphrase`,
`--application-id`, `--api-key-index`, `--omni-key-seed`,
`--paradex-address`, `--subkey-address`, `--subaccount`,
`--grvt-signer-address`, `--grvt-trading-account-id`, `--vault`,
`--tealstreet-tunnel`, and `--tealstreet-ws-route`.

`tealstreet account list` shows the first and last four characters of each
API key. Paradex and Polymarket store a private key there, so for them it shows
the account's public address when it has one, and `******` otherwise — never
any part of the key.

Source: `AccountsCommand.ts`.

### `exchanges` &nbsp; _(alias `ex`)_

List supported exchanges with required credential fields.
Source: `ExchangesCommand.ts`.

---

## Tasks (in-process)

### `tasks`

Unified list of in-process chasers, TWAPs and armed
[`when`](./workflow.md#when) triggers.

Triggers are listed **first**, and deliberately: bare `kill` takes the most
recent active task, which has always meant the chaser or TWAP you just started.

### `kill` &nbsp; _(aliases `fuck`, `terminate`)_ {#kill}

| Form               | Result                                        |
| ------------------ | --------------------------------------------- |
| `kill`             | Most-recent active task (see below)           |
| `kill last`        | Same                                          |
| `kill <id-prefix>` | By id-prefix — this is how you drop a trigger |
| `kill all`         | Every running task, triggers included         |

Because triggers are listed first, bare `kill` reaches a chaser or TWAP whenever
one is running. It only ever targets a trigger when nothing else is active —
name the id if you mean a specific one.

Source: `KillCommand.ts`. `fuck` / `terminate` are ichibot-parity aliases.

---

## History

### `history`

| Form          | Result                 |
| ------------- | ---------------------- |
| `history`     | Last 50 commands       |
| `history 100` | Last N — capped at 200 |

Source: `HistoryCommand.ts`.

Persisted to `~/.tealstreet/cli_history` (standalone) or a jotai atom (web).

---

## Variables, aliases, workflow

Defined and detailed in their own pages — listed here for completeness:

- [`set` / `sets` / `track` / `untrack` / `unset` / `print` / `vars`](./aliases-and-vars.md)
- [`alias` / `unalias`](./aliases-and-vars.md#aliases)
- [`sleep`, `wait`, `loop`, `repeat`, `if`/`else`/`end`, `retry`, `set ec` / `set ro` / `set po`](./workflow.md)

---

## Safety

Defined in [Safety](./safety.md). Listed here:

- `simulation` / `sim` / `dry-run`
- `fatfinger` / `unfatfinger`
- `budget` — cumulative notional cap (`budget $5000` / `budget off` / `budget reset`)
- `whitelist` / `unwhitelist`

### `risk` {#risk}

Shows the [enforced risk](./safety.md#enforced-risk-mode) settings the CLI
applies to your orders: whether the mode is on, the max loss, the slippage
buffer, whether Auto SL is on, the policy of each saved account (the global
max loss, its own max loss, or exempt) and how long ago the settings were read.
Read-only; change the settings in the web app.

| Command       | Does                                    |
| ------------- | --------------------------------------- |
| `risk`        | Same as `risk status`                   |
| `risk status` | Print the settings and how old they are |

### `autosl` {#autosl}

Shows [Auto SL](./safety.md#auto-sl) (automatic stop loss) and lets you turn it
off. Enable it in Enforced Risk settings in the web or mobile app. After setup,
the interactive CLI can maintain stops while the app is closed.

| Command         | Does                                                                                                                                                           |
| --------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `autosl`        | Same as `autosl status`                                                                                                                                        |
| `autosl status` | The setting, then per enabled account whether this CLI maintains it, another device does, or it is waiting for the lease, the last stop it placed or moved, and each position Auto SL [is waiting on](./safety.md#auto-sl), for what and since when |
| `autosl off`    | Turn it off for every device. Stops already placed stay where they are                                                                                         |

Type `autosl off` at the CLI prompt or run `tealstreet autosl off` in your
shell. If your settings changed on another device since the CLI last read
them, check `risk status` and try again.

### `spike` {#spike}

[Spike rules](./safety.md#spike-rules) place orders on their own when a price
moves by a set amount within a set time. They are the same rules as in the web
app and sync across your devices.

| Command                | Does                                                                                                      |
| ---------------------- | --------------------------------------------------------------------------------------------------------- |
| `spike` / `spike list` | Your rules and their state, the last firings and which app fired them, and which accounts this CLI runs   |
| `spike add …`          | Save a new rule. It starts turned off                                                                     |
| `spike edit <rule> …`  | Change a rule: type only the parts that change. The rule is turned off                                    |
| `spike arm <rule>`     | Turn a rule on                                                                                            |
| `spike disarm <rule>`  | Turn a rule off. What it already started is stopped, and its open limits are cancelled                    |
| `spike remove <rule>`  | Delete a rule                                                                                             |
| `spike help`           | Show how to write a rule                                                                                  |

`<rule>` is the rule's name, or the start of its id as `spike list` shows it.

```
spike add <symbol> move <300|1.5%> in <30s|5m> [up|down] [once|every <5m>]
          [name <word>] [account <name>] do <action> [then <action>]
```

| Part             | Meaning                                                                                                   |
| ---------------- | --------------------------------------------------------------------------------------------------------- |
| `move 300`       | The price moves by 300 in the quote currency. `move 1.5%` is a percentage                                 |
| `in 30s`         | Within this time, from `10s` to `15m`                                                                     |
| `up` / `down`    | Only a rise or only a fall. Without it, both count (`either`)                                             |
| `once`           | Fires once, then waits until you turn it on again (the default)                                           |
| `every 5m`       | Fires again after at least this long, `1m` or more. `repeat` means `every 5m`                             |
| `account <name>` | The account to trade on. Without it, the current one                                                      |
| `do <action>`    | Up to five actions, separated by `then`. Each waits for the one before it                                 |

| Action                                       | Does                                                                              |
| -------------------------------------------- | --------------------------------------------------------------------------------- |
| `close 50% [long\|short]`                    | Close part of the position                                                        |
| `reduce buy\|sell <size>`                    | A reduce-only order of this size                                                  |
| `open buy\|sell <size>`                      | Open or add to a position. [Auto SL](#autosl) must be on, so it carries a stop    |

Sizes are in coins. Each action is sent as a market order; add `limit` for a
limit at the trigger price (`limit 30s` cancels what is left after 30 seconds),
or `chase` to chase the price, which cannot open a position. An exchange that
cannot confirm order fills allows one action per rule. A rule saved earlier with
more does not run there, and `spike list` says so: keep one action, or make a
separate rule for each.

```bash
spike add BTC move 1% in 30s down name dip do close 50%
spike add ETH move 40 in 1m up every 10m do open buy 0.1 then close 100% short
spike arm dip
```

In your shell, `tealstreet spike add`, `edit` and `arm` connect to the account
first; add `-a <account>` for one that is not your default. Rules cannot be
changed from a webhook or from the web app's command bar.

---

## Watch modes &nbsp; _(standalone-only)_

| Alias | Long forms                                     | Shows                             |
| ----- | ---------------------------------------------- | --------------------------------- |
| `wa`  | `watch account`, `watch acc`                   | Margin + positions + orders combo |
| `wp`  | `watch positions`, `watch pos`                 | Live positions table              |
| `wo`  | `watch orders`, `watch ord`                    | Live orders table                 |
| `wm`  | `watch margin`, `watch balance`, `watch bal`   | Live margin                       |
| —     | `watch chart` &nbsp; _(shorthand `watch c …`)_ | Live ASCII chart                  |
| —     | `watch chase`                                  | Live chaser status panel          |

All of `wa`/`wp`/`wo`/`wm` accept `--all` / `-a` for multi-account view.
Exit: `Escape` or `Ctrl+X`. Refresh: 1000 ms.

See [Output → Watch modes](./output.md#watch-modes) for terminal-recovery
quirks.

---

## Listener subsystem &nbsp; _(standalone-only)_

Detailed in [Operations → Listener](../operations/listener.md) and
[Local hooks](../operations/hooks-and-webhooks.md). Listed here:

- `hook` / `hooks` / `hook create` / `hook revoke` / `hook rotate` / `hook show`
- `clients` / `clients list` / `clients revoke`

---

## Cross-trade &nbsp; _(standalone-only)_ {#cross-trade}

Changing login during account startup cancels the remaining boots and disposes
the old connections. It cannot activate the new login's same-named accounts.

Detailed in [Operations → Cross-trade](../operations/cross-trade.md). Top-level
binary surface:

| Form                                                                                   | Result                                                                                          |
| -------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| `tealstreet cross-trade list`                                                          | List configs in `~/.tealstreet/cross-trade.json`.                                               |
| `tealstreet cross-trade add --master <a> --copier <b> [--symbol] [--mode] [--enabled]` | Add a single-copier config. `--mode ∈ LimitSlippage \| Market \| Chase` (Chase skipped on CLI). |
| `tealstreet cross-trade enable <id>` / `disable <id>` / `remove <id>`                  | Mutate by id prefix (8 chars matches one row).                                                  |
| `tealstreet cross-trade run`                                                           | Foreground daemon. Boots accounts, runs the engine, blocks until SIGINT.                        |
| `tealstreet cross-trade status`                                                        | Read the heartbeat and print running/not + uptime + active configs.                             |

---

## Recording &nbsp; _(standalone-only)_ {#recording}

Detailed in [Operations → Recording](../operations/recording.md). REPL surface:

| Form                      | Result                     |
| ------------------------- | -------------------------- |
| `record <exchange>`       | Start orderbook recording  |
| `record start <exchange>` | Same — explicit            |
| `record stop <exchange>`  | Stop recording             |
| `record list`             | List configured recordings |
| `record stats [exchange]` | DB stats                   |

Alias: `rec`.

---

## Import / export

| Form     | Result                                                  |
| -------- | ------------------------------------------------------- |
| `export` | Write vars + aliases to `~/.tealstreet/cli-export.json` |
| `import` | Read same — replaces current vars + aliases             |

> Distinct from `tealstreet account export/import`, which dumps credentials.

---

## Scripts &nbsp; _(standalone-only)_ {#scripts}

Scripts live in `~/.tealstreet/scripts/` — one `.ts` file per script.
Open the directory in your editor for full IntelliSense via the
seeded `tsconfig.json` + `types.d.ts`. Full layout in
[Operations → Config files → Scripts](../operations/config-files.md#scripts).

| Form                                         | Result                                                                                                                                                                                                                                                 |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `script:<name>` &nbsp; (e.g. `script:hello`) | Run the loaded script. The `script:` prefix is required — bare `<name>` is never resolved to a script. Args after the name are parsed and handed to the script as `args`. Composes with [`retry N`](./workflow.md#retry) (idempotent scripts only, and only when nothing was sent), `@<x> = `, `set ec`, chain operators, and webhooks. |
| `script reload` &nbsp; (or `scripts reload`) | Re-scan `~/.tealstreet/scripts/` and rebuild the in-memory registry. Edits to script files don't auto-reload — run this after saving.                                                                                                                  |

**Grammar:** `script:<name>` with no space after the colon. `script: foo` is a parse error. `script:` with no name is a parse error. Invoking a name the loader didn't find errors loudly — it does NOT fall through to the regular command dispatcher.

If an account connection is replaced during a script run, later writes are
refused before sending and the run fails with an owner-change error. A write
that was already sent keeps its venue result: it is logged and its order ids
still link later fills. It is not retried
or canceled; inspect the account before starting a new run.

**Why a prefix?** Eliminates every name-collision case. Filenames like `~/.tealstreet/scripts/buy.ts` are legal; the builtin `buy` keeps working. Future CLI upgrades adding new builtins never silently shadow existing user scripts.

---

## The `tealstreet` binary

The CLI is also a standard command-line tool. With no args, it starts the
REPL. With a subcommand, it runs one-shot.

### Top-level flags

| Flag               | Effect                                 |
| ------------------ | -------------------------------------- |
| `-v` / `--version` | Print version and exit                 |
| `--update`         | Trigger updater                        |
| `--check-update`   | Version-check only                     |
| `--disable-all`    | Start REPL with all exchanges disabled |

### Subcommands

| Subcommand                                                                            | Aliases               | Purpose                                                                              |
| ------------------------------------------------------------------------------------- | --------------------- | ------------------------------------------------------------------------------------ |
| `interactive` _(default)_                                                             | `i`                   | Launch REPL. `-a <name>`, `--simple`, `--disable-all` accepted                       |
| `exec <command…>`                                                                     | —                     | One-shot. `-a <account>`, `-s <symbol>` for context scoping                          |
| `buy` / `sell` / `close` / `cancel` / `scale` / `chase` / `nuke` / `balance` / `stop` | —                     | Shorthand wrappers around `exec <verb> …`. All accept `-a` / `-s`                    |
| `login` / `logout` / `auth`                                                           | `whoami` (for `auth`) | Sign in through the browser, sign out, show who is signed in                         |
| `account` (group)                                                                     | `accounts`            | `list` / `add` / `remove` / `default` / `symbol` / `exchanges` / `import` / `export` |
| `cross-trade` (group)                                                                 | `crosstrade`          | Manage and run the cross-trade engine (configs at `~/.tealstreet/cross-trade.json`)  |
| `tasks list` / `tasks clear`                                                          | —                     | Persisted tasks from `~/.tealstreet/tasks.json` _(see warning below)_                |
| `record` (group)                                                                      | —                     | `start` / `stop` / `list` / `stats`                                                  |
| `update`                                                                              | —                     | `-c` / `--check` for check-only                                                      |
| `logs`                                                                                | `log`                 | `-c` / `--clear`, `-n <N>` lines                                                     |
| `commands`                                                                            | —                     | Every shell and trading command; `--json` for the full machine-readable catalog      |
| `autosl [status\|off]`                                                            | —                     | Show [Auto SL](#autosl), or turn it off for every device                       |
| `spike [command…]`                                                                    | —                     | Show and change your [spike rules](#spike). Accepts `-a` / `--json`                  |
| `risk [status]`                                                                       | —                     | Show the [enforced risk](#risk) settings the CLI applies                             |

> **`tealstreet autosl status` only reads the setting.** Auto SL is
> maintained by the interactive CLI (and your other devices), never by a
> shell command, so it reports no lease standing.

> **`tealstreet spike` never runs a rule.** Rules run while the interactive
> CLI or the web app is open.

> **`tealstreet tasks` is different from REPL `tasks`.** Top-level reads
> persisted task records from `~/.tealstreet/tasks.json`. REPL `tasks` lists
> live chasers + TWAPs from memory. Don't conflate them.

One-shot commands that need a price wait up to 10 seconds for the first one, so
an order right after connecting can be sized. These are `buy`, `sell`, `scale`,
`swarm`, `stop`, `trail`, `be`, `max`, `chase buy|sell`, new `twap`s, and any
chain that uses a price such as `$last`. If no price arrives, a warning names
the market and the command runs anyway. Other commands, such as `nuke`,
`cancel`, `close` and `balance`, never wait.

One-shot `exec` commands that start TWAPs keep the process alive until those
TWAPs finish, then disconnect the exchange session.

### Machine-readable output (`--json`) {#json}

For scripts and AI agents (CLI 0.10.18 or newer). With `--json`, stdout
carries exactly one JSON document; anything else the CLI prints goes to stderr.

| Command                          | Prints                                                                             |
| -------------------------------- | ---------------------------------------------------------------------------------- |
| `tealstreet whoami --json`       | `{ state: "signed_in" \| "not_logged_in" \| "expired", userId?, expiresInDays? }`  |
| `tealstreet account list --json` | `{ accounts: [{ name, exchange, default, testnet }], defaultSymbol }` — never keys |
| `tealstreet commands --json`     | `{ version, shell: [...], repl: [...] }` — every command with its examples         |
| `tealstreet exec --json '<cmd>'` | `{ ok, code, command, account?, symbol?, error?, output: [{ kind, text }] }`       |

`exec` and the shorthand trading commands (`buy`, `sell`, `close`, …) take
`--json`. Branch on `code`; `output` holds every line the command printed.
`OK` means sent, not filled: `nuke` and `close` return while closes may still be
in flight, so confirm with `ps` and `o`. Order ids are not in the result yet:
list them with `tealstreet exec --json 'o'`. A venue that rejects an order and
only logs it is reported `UNCONFIRMED`: its error line is in `output`, and the
safe next step is to look, not to retry.
Without `--json` the same cases exit with code 1.

Paradex, ApeX, KuCoin, MEXC, BloFin and Lighter accept or refuse an order a moment
after they answer. The CLI waits up to 5 seconds for that decision on the entry and on its attached stop and target.
A refusal is `COMMAND_FAILED` with the exchange's reason. If the entry went in and its
stop was refused, `error` says the position is open and has no stop, with the entry's
order ID. If no decision came in time, `error` says the exchange hasn’t confirmed the
order and names its ID: check your open orders before trying again.
So `COMMAND_FAILED` does not mean nothing was placed. Read `error` before retrying.
A chain step marked continue-on-error reports its failure as a `warn` line, so
the run can be `OK` with a warning inside `output`.

| `code`               | Meaning and next step                                                                                                |
| -------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `OK`                 | The command ran                                                                                                      |
| `COMMAND_FAILED`     | It ran and reported an error; see `error`                                                                            |
| `UNCONFIRMED`        | The command reported success but the exchange logged an error: check positions and orders before doing anything else |
| `NO_ACCOUNTS`        | Add an account, or sync from the web app                                                                             |
| `ACCOUNT_NOT_FOUND`  | Check `-a` against `tealstreet account list`                                                                         |
| `NOT_LOGGED_IN`      | Run `tealstreet login` (needed for proxy/tunnel routing)                                                             |
| `AUTH_EXPIRED`       | Run `tealstreet login` again                                                                                         |
| `KEY_REJECTED`       | The exchange refused the API key: check it, its permissions, its IP whitelist                                        |
| `CONNECTION_TIMEOUT` | Network timeout; retry                                                                                               |
| `CONNECTION_FAILED`  | Could not connect; see `error`                                                                                       |
| `USAGE_ERROR`        | Unknown option or missing argument; see `error`                                                                      |
| `INTERNAL_ERROR`     | The CLI failed unexpectedly; see `error`                                                                             |

Source: `apps/cli/src/index.ts`.

---

## MCP {#mcp}

The CLI does not run an MCP server. To let an AI assistant (Claude, ChatGPT or
any other MCP client) work with your Tealstreet account, connect it to the
hosted [MCP connector](/docs/trade/modules/mcp-connector).

---

## Multi-symbol fan-out

Most trading commands accept a leading **comma-separated symbol list**:

```text
buy WIFUSDT,ENAUSDT $100
chase sell %all% 20% reduce
last-price BTC,ETH,SOL
```

`%all%` (in `chase … reduce` only) expands to every position on the implied
side. See [Recipes → Fan out across symbols](../recipes/fan-out-symbols.md).

---

## Notes on accepted-but-no-op surface

A few keywords are accepted by the parser but don't yet have runtime effect.
Treat them as "doesn't break the command":

- `scale … cubic` / `… icubic` — accepted, distribution still even.
- `import` payload's `binds` field — read but discarded (reserved for hotkeys).
