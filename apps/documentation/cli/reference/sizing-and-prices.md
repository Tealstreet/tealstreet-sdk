---
title: Sizing & prices
sidebar_position: 4
---

# Sizing & prices

The grammar that fills `<size>` and `<price>` slots in every trading command.

---

Order arguments must all belong to the command's grammar. Extra words or
numbers refuse the command before a write. For entry brackets, use
`buy $100 at 50000 stop 49500 tp 51000` (or the corresponding `sell` form).
`stop PRICE` and `tp PRICE` use the price forms below; `sl=PRICE` and
`tp=PRICE` are refused with a hint.

## Numbers

Every number you type, whether a size, price, offset, percentage, trigger, leverage,
slice count or other setting, is read **in full or refused**. Nothing is sent from a
number the CLI could only partly read.

| You type                                | Result                                                                |
| --------------------------------------- | --------------------------------------------------------------------- |
| `1000`, `0.5`                           | Read as typed. A dot is the only decimal mark                         |
| `1,000,000`, `1,234.56`                 | Read as 1000000 and 1234.56: the commas can only be grouping          |
| `87,500`                                | Refused: `87,500 is unclear: type 87500 or 87.500`                    |
| `1,5`, `0,5`                            | Refused: `Type 1.5 instead of 1,5`                                    |
| `1.234,5`                               | Refused: `Type 1234.5 instead of 1.234,5`                             |
| `0.5abc`, `1.2.3`, `1e5`, `0x10`        | Refused: not a plain number                                           |

The same rules apply in the terminal, in the web app's CLI tab, and to numbers held in
[variables](./aliases-and-vars.md).

## Size

| Form     | Meaning                                                |
| -------- | ------------------------------------------------------ |
| `$1000`  | USD notional, prefix form                              |
| `1000$`  | USD notional, suffix form                              |
| `50%`    | Percent — scope depends on command class _(see below)_ |
| `50%bal` | Explicit percent of **free balance**                   |
| `50%pos` | Explicit percent of **open position**                  |

A `$` or balance-percent `buy` / `sell` size is converted to coin at the
order's limit or `best` price, and a `$` size for a sized `stop` at its `at`
price, rounded to the venue's price tick. Market orders use the last price;
inverse contracts don't depend on price. An explicit stop size that rounds
below the lot step is refused; only an omitted size requests a full-position stop.

For a multi-symbol `buy` / `sell`, every leg is sized and validated before
the first order is sent. A sub-lot size or invalid price on any leg refuses
the whole command without placing earlier legs.

`scale` gives each rung an equal dollar share, converted at that rung's price,
so lower bids buy more coin. Position-percent and inverse sizes still split
evenly in contracts. Each share is allocated before rounding **down** to the
lot step, so rounding cannot increase its allocation. The remainder stays
unallocated. If any share is below one lot, the whole ladder is refused before
placement. For example, `$210 into 3` at a price of `100` with a one-unit lot
refuses rather than submitting three one-unit orders worth `$300`.

### Default percent scope

Bare `50%` doesn't mean the same thing for every command:

| Command class                                          | Default scope |
| ------------------------------------------------------ | ------------- |
| `buy` / `sell` / `scale` / `swarm` / `chase` (entries) | balance       |
| `buy` / `sell` with `reduce` (closing)                 | position      |
| `close` / `stop` (exits)                               | position      |

A `reduce`-only `buy`/`sell` is closing, not opening, so a bare `%`
resolves against the **open position** (e.g. `sell 50% reduce` closes
half your position), not free balance. Use `%bal` or `%pos` explicitly
when you want to override the default.

In hedge mode you can hold a long and a short on one symbol. A `reduce` order's
percent is then taken from the side it closes: `swarm buy 50% into 2 reduce` buys
back half of the **short**. An entry's `%pos`, and the leverage behind its `%bal`,
come from its own side when you hold it, else from the position you hold.

### Every price and size is rounded to the venue before it is sent

Whatever you type is snapped to the market's real tick size and lot step
before it leaves your machine:

| You type            | What is sent                                                                    |
| ------------------- | ------------------------------------------------------------------------------- |
| a limit price       | rounded to the market's tick size                                                |
| a stop `trigger`    | rounded to the market's tick size                                                |
| the size of an opening order | rounded **down** to the market's lot step                               |
| the size of a closing order  | rounded to the nearest lot step                                         |
| a size below one lot | **rejected** — `order size 0.0004 rounds to 0 for 'BTCUSDT'`                    |

A `reduce`-only market close is the one exception to the last row: a residual
position smaller than one lot step keeps its raw size, so dust can still be
closed rather than becoming uncloseable.

Three rules follow from the venue rather than from your input:

- **On Hyperliquid spot every size rounds DOWN**, a sell too, so an order can
  never ask for more than the wallet holds.
- **On MEXC, an order that closes rounds DOWN to whole contracts.** This covers
  `close`, `reduce` and a stop with a size, in dollars or percent.
- **On nine venues a `reduce`-only order is shrunk** against the reduce-only
  orders already resting ahead of it, which they would otherwise reject:
  bitunix, weex, mexc, bitget, bitrue, woo, hyperliquid, grvt and coinbase.
  The flag is `autoDownSizeReduceOrders` in `exchangeMetadata.ts` — read it
  there rather than trusting this list.

This is the same rounding the web app and the mobile app apply — one
implementation, so the three cannot disagree about a number.

### Bare numbers are rejected

```text
buy 100        # ❌ "USD or % required"
buy $100       # ✅
buy 100$       # ✅
buy 0.01 BTC   # ✅ — bare number in the SIZE slot is raw contracts, when no other size shape matches
```

A bare number where a PRICE was meant is rejected at any magnitude — `buy $100
50000` and `sell 33$ 0.051533 reduce` both ask "did you mean `at <price>`?"
rather than dropping the number and going out at market. This used to apply
only to numbers ≥ 100, a threshold that assumed BTC-shaped prices: on a coin
quoted in cents the check never fired and the order silently market-filled.

That check runs over the tokens AFTER the size, so a bare size in its own slot
(`buy 0.01 BTC`, `buy BTCUSDT 0.01`) is untouched by it.
Source: `TradingBaseCommand.ts`, `BaseBuySellCommand.ts`.

### `tokenLooksLikeNonSymbol` filter

Tokens that already parse as size or percent (`$100`, `100$`, `50%`) are
**filtered out** of symbol resolution before the parser ever tries to
resolve a market. This stops `1000$` from being absorbed when an exchange
happens to have a base symbol of `"1000"` (some Binance memecoin pairs).

Source: `TradingBaseCommand.ts:282-301`.

### Inverse contracts

For inverse markets (Bybit inverse, Bitget inverse, …) sizing
uses **notional ÷ contractSize** instead of notional ÷ price. `contractSize`
defaults to 1 and should be populated by the exchange adapter for venues
with non-1 contract sizes (Binance Coin-M, Deribit, …).

Source: `TradingBaseCommand.ts:166-208`.

---

## Price

| Form                         | Meaning                                                    |
| ---------------------------- | ---------------------------------------------------------- |
| `50000`                      | Absolute price                                             |
| `+100`                       | Relative offset (added to last)                            |
| `1%`                         | Percent offset (anchor × (1 + pct/100))                    |
| `$anchor`                    | Constant — `$entry`, `$last`, etc.                         |
| `$anchor +N` / `+N%` / `-N%` | Anchor with [inline offset](./variables.md#inline-offsets) |

### Negative offsets

**A token starting with `-` is refused for now on order commands**, and nothing
is placed: `buy`, `sell`, `close`, `stop`, `be`, `trail`, `move`, `scale`, `bump`,
`chase`, `twap`, `swarm`, `nuke`, `cancel`, `leverage` and `kill`.

| Refused              | Use instead                                    |
| -------------------- | ---------------------------------------------- |
| `buy $100 stop -1%`  | `buy $100 stop $last -1%` or `stop 49500`      |
| `stop -1%`           | `stop $entry -1%` or `stop 49500`              |
| `be -0.5%`           | `be $entry -0.5%`                              |
| `move <id> -5`       | `move <id> 49995`                              |
| `bump -5`            | No replacement yet; `move` each order          |
| `stop $entry -3*$ticksize` | `stop $entry-3*$ticksize`                |

An anchor with an offset, such as `$last -1%`, is allowed because it becomes one
absolute price before the command runs. **Anchors read the focused symbol**, so
with a symbol override like `buy $250 SOLUSDT at ...` pass an absolute price.

See [Variables](./variables.md) for the full list of price anchors and
which ones support inline offsets.

---

## Trailing modifiers

Per-command modifier vocabulary. All are optional; whether they can stack
depends on the command's grammar.

| Modifier                            | Used by                                                     | Effect                                                               |
| ----------------------------------- | ----------------------------------------------------------- | -------------------------------------------------------------------- |
| `at <price>`                        | `buy`, `sell`                                               | Convert to limit at given price                                      |
| `stop <price>`                      | `buy`, `sell`                                               | Bracketed stop loss attached to the entry                            |
| `trigger <abs-price>`               | `stop` (paired with `at`)                                   | Limit-stop — trigger differs from limit                              |
| `to <length>`                       | `chase`                                                     | Terminate-at distance (abs / `N%` / `$N` / `N$`)                     |
| `into <N>`                          | `scale`, `swarm`, `twap`                                    | Slice count                                                          |
| `over <minutes>`                    | `twap`                                                      | Time horizon                                                         |
| `from <p1> to <p2>`                 | `scale`, `cancel`                                           | Price range (scale: ladder; cancel: filter)                          |
| `reduce`                            | `buy`, `sell`, `scale`, `swarm`, `chase`, `twap` _(parsed)_ | Reduce-only                                                          |
| `po`                                | `buy`, `sell` (limit only)                                  | Post-only — see [Workflow → `set po`](./workflow.md#chain-modifiers) |
| `best`                              | `buy`, `sell`                                               | Limit at best bid (buy) / best ask (sell)                            |
| `taker`                             | `scale`                                                     | Drop the default post-only TIF                                       |
| `irregular`                         | `swarm`                                                     | Randomise slice weights in `[0.5x..1.5x]`                            |
| `chaser`                            | `twap`                                                      | Run a chaser per slice                                               |
| `keep`                              | `chase cancel`                                              | Stop chaser but leave the resting order                              |
| `last` / `top` / `bottom` / `first` | `cancel`, `bump`                                            | Sort-and-pick selectors                                              |
| `from <p1> to <p2>`                 | `cancel`                                                    | Price-range filter (limits only)                                     |

`scale` is linear-only. After its price range it accepts `reduce`, `taker`,
or both, followed by an optional symbol scope. `cubic`, `icubic`, and other
distribution names are not implemented; they are rejected with
`modifier '<x>' is not implemented; supported: reduce, taker`.

---

## Putting it together

A few full sentences to anchor the grammar:

```text
buy $100 at $bid +0.1% po reduce
chase sell %all% 20% reduce to 1%
scale buy $1000 into 10 from $last -0.25% to $last -1% reduce
twap chase buy $500 into 5 over 30 reduce timeout 30% next fail next
cancel buys ro from 49000 to 50000
```

If a sentence parses, the result lines up with the table above. If it
doesn't, drop one modifier and try again — the parser bails fast on
ambiguity rather than guessing.
