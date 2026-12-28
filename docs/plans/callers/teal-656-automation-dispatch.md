# Box automation dispatch (TEAL-656, checkbox 3)

`POST /proof/automation/dispatch` on every exchange box runs one trigger action on an
existing DELEGATED resident. It is the box half of REALTIME_EVENTS_v1 §13.2b. The router's
front door, index DO and ledger keyspace (checkbox 4, NX) are its only caller.

## Request

Access-checked like every `/proof/*` route, but outside their shared rate limit (below). Access alone is not enough: the body is

```json
{ "envelope": "<base64 of the envelope JSON bytes>", "signature": "<base64 Ed25519 signature>" }
```

The router Worker signs `tealstreet/automation-dispatch/v1\0 || envelope bytes` with a key only
it holds. Boxes hold the public half in `TEALSTREET_AUTOMATION_DISPATCH_PUBLIC_KEY` (base64,
32 bytes). Without a key that decodes the route answers 503 `unavailable`. Body limit 16 KiB.

The envelope (closed: an unknown field is refused, in `action` and everything nested in it too):

| Field           | Meaning                                                                                                                                                    |
| --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `v`             | `1`                                                                                                                                                        |
| `owner`         | The user id                                                                                                                                                |
| `accountDigest` | The account join id (`account-signing-mode`'s `accountDigest`), 64 hex                                                                                     |
| `venue`         | The exchange the automation was made for, as its `ExchangeName`                                                                                            |
| `triggerId`     | The DO's trigger id                                                                                                                                        |
| `automationId`  | The automation's id                                                                                                                                        |
| `source`        | `webhook`, `alert` or `study`                                                                                                                              |
| `intentId`      | The UUIDv7 the DO minted and claimed just before this dispatch                                                                                             |
| `fingerprint`   | `sha256(tealstreet/automation-action/v1\0 + canonical({action, intentId, venue}))`, hex                                                                    |
| `limits`        | `{ maxOrderUsd?: number, symbols?: string[] }`: an action that opens needs `maxOrderUsd`; `symbols` are the account's own market symbols (`Market.symbol`) |
| `riskRevision`  | The DO's newest risk-policy revision (§14)                                                                                                                 |
| `expiresAtMs`   | At most 10 s after the box's clock                                                                                                                         |
| `action`        | One `cli-core` `ClassifiedOrderAction`, or a chase start (below)                                                                                           |

The canonical form is the delegated order fingerprint's (`order_contract::canonical_value`):
sorted ASCII keys, ECMAScript number text, `-0` as `0`. The intent follows the socket's rules:
at most 10 s old and 5 s ahead.

`action` is exactly what `classifyOrderCommand` returns per segment: `order` (`side`, `symbol`
as written, `size`, `entry`, `reduceOnly`, `postOnly`, optional `stopLoss`/`takeProfit`) and
`close` (`target`, optional `size`). `sdk-rs/hosts/server/tests/data/automation-dispatch-v1.json`
holds the classifier's output for every TEAL-566 example, and `fingerprints`: one row per venue and
action with the hash both sides must compute. A cli-core test keeps it current, a Rust test runs each
example and recomputes each hash, and the router can read the same rows. A chase start is `{ "kind": "chase", side, symbol, size, reduceOnly,
maxAttempts }`; the classifier carries none yet.

## Failures without a receipt

`400 {reason: "invalidEnvelope"}`, `403 {reason: "badSignature" | "expired" |
"fingerprintDiffers"}` and `503 {reason: "unavailable"}`. Nothing ran, and the DO settles the intent
not-sent. Access's own `403` and a `413` body carry no JSON reason: nothing ran, but the DO reads them
as unknown. This route never answers `429`. A `500 {reason: "unknown"}` (the route's task failed, or the
intent already belongs to another action) or
no answer at all proves nothing: the DO keeps the intent unknown and reconciles it.

## One at a time per account

The box runs one dispatch at a time per account (`owner` and `accountDigest`), in arrival order
(`automation_lanes.rs`). The router stops waiting after 60 s and then sends the next one, which would
otherwise overlap a first still waiting on the exchange.

- Accounts run side by side. Hand-placed orders, running algos and Auto SL never take a turn.
- The envelope's and the intent's expiry are read again when the turn comes, and a wait never outlasts
  them (at most 10 s). A dispatch that expired waiting is a 200 receipt, `refused` with
  `reason: "expired"` and `outcome: "notSent"`.
- At most 8 dispatches wait per account. One beyond that is `refused` with `busy`, `notSent`.
- **Rate.** Each owner has its own, counted on dispatches whose signature verified and which are not
  repeats: 320 at once, then 80 a second, which covers 300 triggers a minute of 16 actions each. Past
  it a dispatch is `refused` with `busy`, `notSent`, like one beyond the waiting limit.
- The market, positions and every check below are read after the turn comes.
- **A repeat** is the same `intentId` with the same `fingerprint`. While its first copy waits or runs,
  and for 60 s after it ended, it gets that copy's answer and runs nothing, even past its own expiry.
  If the first copy ended without an answer the repeat gets `500 unknown`. `triggerId` is not the key:
  every action of one `;` chain carries the same one. Refusals are remembered too, `busy` included.
  An account remembers 8192 intents, more than the rate admits in that time; when full, the oldest
  finished one is forgotten, never one still running.
- **The longest hold is 120 s** (`TURN_MAX`). No leg starts more than 10 s after the intent was
  minted, and each venue request ends by its own limit (20 s, a signature 5 s), so orders of one
  request each hold about 35 s at worst. The cap covers an order that chains several requests or a
  call that never answers. At the cap the receipt is `unknown` and the next dispatch may start.
- **An order can leave the box after its deadline.** The deadline decides whether an order may start.
  One that started in time can still wait behind others for the exchange connection and go out a
  little later, unless the venue fences its writes. That is accepted. The dispatch then reports what
  the exchange answered, or `unknown` if no answer came. It never reports `expired` or not sent, and
  nothing is ever sent again.
- The turn is held by the route and by the work it hands to the algo host, and ends when both are
  gone: finished, dropped, panicked, or the account disposed. A chase gives it back once started.
- Turns and answers are in memory: a box restart forgets both, and the router's ledger stays the
  primary dedupe.

## Receipt (200)

```json
{ "intentId", "triggerId", "outcome": "placed" | "applied" | "started" | "refused" | "unknown",
  "venueOrderId", "clientOrderId", "jobId", "symbolInput", "market": { "symbol", "step" } | null,
  "error": { "message", "outcome", "reason"?, "revision"?, "choices"? } | null, "orders"? }
```

- `symbolInput` is the symbol token as written, `market` the market it named
  (`exact`, `tradingView`, `canonical` or `baseQuote`), `null` when it named none, on an account refusal
  or on a global close.
- One order's receipt is built by the socket's own builder (`intent_receipt`, split from
  `settle_intent`), so `placed`, `refused` and `unknown` mean what they mean on the socket.
- With `limits.symbols` set, `close longs` / `shorts` / `all` closes only positions in those
  markets and leaves the rest alone; none of them open is a close with nothing to close.
- `close longs` / `shorts` / `all` and a symbol close are one action: one reduce-only market
  order per position under the one intent. `applied` when every order placed, `refused` when
  none was sent, else `unknown`; `orders` lists each. A close with nothing to close is
  `applied` with `orders: []`.
- A chase is `started` with its `jobId` once the resident created the job. The DO still records
  the intent unknown, as it does every algo dispatch.

Refusals carry `error.outcome: "notSent"` and a closed `error.reason`: `noSession` (no DELEGATED
resident for the owner), `accountNotFound` (residents, none with that digest on that `venue`), `noMarket`
(with `choices`, the closest markets, when there are any), `noStockMarket`,
`ambiguousSymbol` and `contractMultiplier` (with `choices`, at most five of the account's markets),
`symbolNotAllowed`, `overSizeCap`, `sizeUnavailable`, `invalidSize`, `invalidPrice`,
`noPosition`, `positionsStale`, `balancesStale`, `ambiguousClose`, `notLoaded`, `riskPolicyStale` (with `revision`, the DO's),
`enforcedRiskOn`, `bracketUnacknowledged` (a governed opening's farthest-bracket fold, TEAL-837:
`teal-837-farthest-bracket-fold.md`), `expired` (the envelope or intent aged out during that
round trip), `draining`, `fenced`, `busy`, `unavailable`.

## What the resident checks, in order

1. The box is not draining; the owner has a DELEGATED resident; one has the digest; that account is
   on the envelope's `venue` (else `accountNotFound`, before any symbol is read); the venue has the
   DELEGATED write capability; the router lease has not fenced it.
2. Market (`safe_cex_symbols::named_market`, below), then the allowlist, then the size: every CLI form (`$N`,
   `N$`, `N%`, `N%bal`, `N%pos`) converted as `parseSizeAndConvertIfUsd` converts it,
   `baseToNativeContracts` included, rounded as `roundParsedSize`. A limit converts at its own
   price, `best` and a chase at the side's best price, a market order at the last price.
3. The size cap, on the rounded order's USD notional (inverse: contracts × contract size), with the
   exceptions listed below. A buy is measured at its own price, or the last price for a market order; a
   sell at the higher of its limit and the current bid, or the last price without a bid. With neither
   it is `sizeUnavailable`. An action that opens and names no `maxOrderUsd` is `overSizeCap`: on spot every
   buy opens, reduce-only or not, and no sell does; elsewhere every order or chase opens unless it is
   reduce-only and the venue enforces that itself (`Capabilities::reduce_only_enforced`). A close
   never opens. The cap applies to each order by itself, never to their sum. It refuses the whole action; it never
   shrinks an order to fit. A linear
   market quoted in anything but a USD quote (`safe_cex_symbols::USD_QUOTES`) cannot be compared
   with it and refuses `sizeUnavailable` when a cap is set.

   What can only shrink a position may exceed the cap (TEAL-566), whether it is over it or cannot be
   compared with it:
   - a reduce-only order or chase on a market where the venue enforces reduce-only itself, cut to the
     position it reduces when the list is current; with an out-of-date list it goes as written and the
     venue holds it to the position;
   - a close leg, which is never more than its position. Where the venue does not enforce reduce-only the
     list must be current (`loaded.positionsStale` false). The box reads the positions again once,
     plans again, and refuses `positionsStale` if the list is still out of date;
   - a spot sell of no more than the account's free balance of the base coin, as the exchange reports it
     (Kraken's includes coins in resting orders; the exchange refuses to sell them twice). The balance must
     have been read whole since the private stream's last gap (`Store::currency_balances_current`). If not,
     the box waits for the read every spot venue makes by itself after a reconnect, plans again, and
     refuses `balancesStale` if there was none. A venue that never reports such a read
     (`currency_balances_read`) is refused after its first gap.

   Reading again adds at most 10 s: 5 s for the answer and 5 s for the second plan. The deadline of step 6
   still holds, so a dispatch that waited past it is `expired`, `notSent`. A read that fails or gets no answer
   is logged with its cause, and the second plan judges what the store holds. If this box lost the account's
   lease meanwhile, the reason is `fenced`.

   Where the venue does not enforce reduce-only, a close is fitted to the position when it is planned. If the
   position shrinks before the order lands, the order can overshoot and open the other side, by at most the
   position's size at planning.

   The audit line of every dispatch and of each of its orders carries `capExempt`, what let it over the cap
   (`reduceOnlyEnforced`, `closeCurrentList`, `closeEnforced`, `spotHeld`, or `null`), and `capped`, true when
   an amount was cut to its position. The receipt carries neither.

   Everything else keeps the cap, an opposite order without reduce-only and a reduce-only order the venue
   does not enforce included.
4. The enforced-risk interim (§14), for the openings of step 3 outside spot. Closes pass, and so does
   every spot order, reduce-only or not, as when placed by hand. A
   missing or older reported revision refuses `riskPolicyStale`; enforced risk on refuses
   `enforcedRiskOn`.
5. A governed order opening (not yet reachable: step 4 refuses it) asks the farthest-bracket record
   under every label the box knows for the account and rechecks expiry, intent age, drain,
   DELEGATED mode and fence after the answer (TEAL-837, `teal-837-farthest-bracket-fold.md`).
   `expired` can then arrive inside a 200 receipt, not only as a 403 at verify.
6. Before the hand-off the resident must still be DELEGATED (else `noSession`). The algo host
   starts no leg at or past the deadline (the intent's time plus 10 s, or `expiresAtMs` if
   sooner) or once the resident key stopped signing: before the first leg that is `expired` or
   `noSession`; a later close leg is that leg's `refused`/`notSent`, and the action is `unknown`
   if an earlier leg was sent. On a venue that fences its writes (`fences_command_writes`) each
   command also carries both as its send authority, so a leg queued past either is not signed.
   Every order leg and chase start also passes the user's own drain check, as hand-placed ones do
   (`draining`).
   A shutdown waits for an order already sent, within its own limit, and reports the result; a later
   close leg is `refused`/`notSent`, and an action the host never started is `draining`. A chase start rechecks the deadline, the resident key and the account's owner.
   Close legs are independent: each goes out after the last one's answer. On a venue that decides
   after its answer (Paradex) they then share one wait of at most 5 s for every decision (TEAL-1287).
   A chase is capped at its planning quote; it then reprices a fixed size, so its notional
   follows the market.

**The reported policy** is the highest `risk.policy` a client sent (`Running::automation_risk_policy`).
Until one arrives, every automated opening outside spot refuses `riskPolicyStale`. Closes, spot orders and reduce-only
orders the venue itself enforces run; a reduce-only order it does not enforce is an opening and is refused.

## The market a symbol means

A symbol is matched whenever its meaning on this account is clear (Sam, TEAL-566). It is refused only
when nothing fits or several markets fit equally well. Another asset with the same letters does not fit. A
refusal names the markets the user can write instead, because nobody is there to correct a guess: this
is where it differs from the CLI's `resolve_market`, which picks one by volume.

- The account's own symbol or id always names its market, and is the only way to name a dated one.
- A crypto exchange's prefix is only a hint. People chart one exchange and trade another, so
  `BINANCE:BTCUSDT.P` on a Bybit account is Bybit's `BTCUSDT` perp.
- **A stock, forex, index or commodity exchange's prefix** (`safe_cex_symbols`' `listing_of`) means only
  markets the venue marks as that kind, or a Hyperliquid builder DEX's market of something the core does not
  list. `NYSE:W` is Wayfair, so it is `noStockMarket` where the account lists only the coin W. A stock's
  country counts where the venue gives one. Only Bybit's labels reach the box today; on another
  exchange a stock needs its own symbol.
- **A prefix nobody knows** is a hint when the symbol names its quote (`XYZ:BTCUSDT`). A bare ticker behind
  one is `noMarket`, naming the closest markets.
- `.P`, `-PERP`, `-SWAP` and a ccxt settle coin always name a perp. An exchange's plain pair
  (`BINANCE:BTCUSDT`) is the spot pair, as on the chart, or the perp when the account trades only perps.
- The written quote wins. Where the account does not list it, another USD quote stands in
  (`USD_QUOTES`): `BTCUSDT` on Hyperliquid is `BTC-PERP`.
- **An inverse contract must be named**: by the account's own symbol, id or TradingView ticker, by `.PI`, `PI_`
  or a coin as ccxt settle, or as another exchange's inverse perp (`BYBIT:BTCUSD.P`, `BITMEX:XBTUSD`,
  `BTC-USD-SWAP`). Any other USD chart (`COINBASE:BTCUSD`) is the linear market, although OKX quotes its
  inverse swaps in plain `USD`. When only an inverse one is left it is `noMarket`, naming it.
- A Hyperliquid builder market is listed as `XYZ|TSLA-PERP`, and `action.symbol` may hold that `|`. A
  prefix that names a DEX in `safe_cex_symbols::HYPERLIQUID_BUILDERS` (`xyz:TSLA`) is part of the name,
  so another DEX's market is not it. `HIP3NEWDEX:` and `NEWDEX|` name a DEX even when that list does not have it
  yet, on any exchange: that DEX's own market, else `noMarket`. Without one, a builder market counts only when no core market fits.
  Any other DEX's markets need one of those forms, since anyone may open a DEX called `nasdaq`.
- **A contract multiple is never crossed.** `PEPEUSDT` where the account lists `1000PEPEUSDT` is
  `contractMultiplier`, naming that market, because size and price would be a thousand times off. The
  same multiple in another spelling matches (`1000SHIB` / `SHIB1000`, and Hyperliquid's `KPEPE` / `1000PEPE`).
- Several that fit are `ambiguousSymbol`, naming them: `BTC` on an account with USDT and USDC perps.

The user's own mapping in the router is applied before the envelope is signed, so it overrides all of
this. The receipt and the order audit carry the written symbol and the market or the choices.
`tests/data/automation-symbols.json` holds the cases, the same rows as the router's copy.

## Obligations

- **NX router (checkbox 4):** sign every dispatch as above, compute the fingerprint with the
  same canonical form (a parity test against the shared fixture's `fingerprints`), write a mapped
  market and every `limits.symbols` entry as the account's own `Market.symbol`, send outside
  `exclusive()` with a 60 s deadline, and settle not-sent only on the refusals above (a 4xx or
  `503`), never on a `500` or a timeout. Provision
  `TEALSTREET_AUTOMATION_DISPATCH_PUBLIC_KEY` on every box before the front door opens.
- **Not here yet:** counting a running dispatch as signing work for a resident transfer's seal
  (`RESIDENT_TRANSFER_v1` §4) waits for that protocol; the route already runs to completion when
  the router's fetch disconnects.
