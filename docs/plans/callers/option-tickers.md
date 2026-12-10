# Option quotes as tickers, with a greek convention (TEAL-424)

Design: NX `docs/plans/OPTIONS_ABSTRACTION_v1.md` §5.1, §5.2 and invariants 3 and 4.

**`OptionQuote` is retired (direct cutover).** `fetchOptionChain` answers
`OptionChainRow = { market, ticker }`, where `ticker` is an ordinary `Ticker` carrying
`option: TickerOption`. Bid, ask, last and mark stay in the ordinary ticker fields; on an
option a bid or ask of 0 is no quote.

| `Ticker.option` field      | Type                   | Notes                                     |
| -------------------------- | ---------------------- | ----------------------------------------- |
| `markIv`, `bidIv`, `askIv` | `number \| null`       | Fractions (0.62 is 62%)                   |
| `bidSize`, `askSize`       | `number \| null`       | Native amount at the touch                |
| `underlyingPrice`          | `number \| null`       | The index the venue priced against        |
| `forwardPrice`             | `number \| null`       | Per expiry, where published               |
| `greeks`                   | `OptionGreeks \| null` | Per one unit of the underlying            |
| `minPrice`, `maxPrice`     | `number \| null`       | The venue's matchable price band          |

**Unknown is never zero.** Every field above, and every greek, is `null` when the venue
did not publish it. An IV of 0 or below is a venue's "no quote" (Bybit sends `"0"`,
Binance `-1`) and reads `null`: no option trades at zero volatility.

**`OptionGreeks` gains `rho` and a closed `convention`.** `delta`, `gamma`, `vega`,
`theta` and `rho` are `number | null`; `units` stays the words. `AccountGreeks` carries the
same fields. A venue claims a convention only from a measurement or its own docs;
without one it is `unmeasured`. Nothing may sum greeks across conventions, or count an
`unmeasured` one.

| `convention` | Meaning                                                                                   |
| ------------ | ----------------------------------------------------------------------------------------- |
| `bsQuote`    | Black-Scholes: underlying units, per one quote move, quote per vol point, quote per day    |
| `paPremium`  | Price-adjusted, in the premium coin                                                       |
| `unmeasured` | Scale not established                                                                     |

**Assignments, measured 2026-12-09** against Black-Scholes on live BTC chains:

| Source                         | `convention` | Evidence                                                                                      |
| ------------------------------ | ------------ | --------------------------------------------------------------------------------------------- |
| Bybit chain (`/v5/market/tickers`) | `bsQuote` | 652 rows at `markIv`, `underlyingPrice`, zero rates: median error ≤ 0.03% on every greek; also 2026-10-14. Every measured row was USDT-settled: Bybit's BTC chain listed no USDC row that day |
| Bybit positions, coin greeks   | `unmeasured` | Whole-position and per-coin totals; nothing has measured their scale                          |
| Binance chain (`/eapi/v1/mark`) | `bsQuote`   | 658 rows at `markIV`, `exercisePrice`, `riskFreeInterest`: delta and vega 0.00%, gamma and theta 1.4%; also 2026-10-20 |
| Binance account greeks         | `unmeasured` | `/eapi/v1/marginAccount`; needs a funded options account                                      |
| Binance positions (TS reference only) | `bsQuote` | The chain's per-unit greeks times the signed size in the underlying; the Rust venue publishes no position greeks |

Neither venue publishes rho, a forward or (Bybit) a price band, so those are `null`.
Binance's band is `/eapi/v1/mark` `lowPriceLimit`/`highPriceLimit` ("Current lowest sell
price", "Current highest buy price"); its ticker carries no touch sizes.

**Frame:** `POSITION_GREEKS` (section 18) writes an unpublished greek as NaN and appends an
f64 `rho[n]` column and u32 convention codes (`0` unmeasured, `1` bsQuote, `2` paPremium).
Older readers ignore the tail; a frame from an older producer reads rho `null` and
`unmeasured`. `wire.mjs` exports the code table as `GREEK_CONVENTIONS`.

**Callers:** `packages/exchange-mcp` (`get_option_chain`, `get_account_greeks`) moves in
this change. NX moves its regenerated Monaco types in the companion PR.
