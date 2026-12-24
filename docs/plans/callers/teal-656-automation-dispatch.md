# Box automation dispatch (TEAL-656, checkbox 3)

`POST /proof/automation/dispatch` on every exchange box runs one trigger action on an
existing DELEGATED resident. It is the box half of REALTIME_EVENTS_v1 §13.2b. The router's
front door, index DO and ledger keyspace (checkbox 4, NX) are its only caller.

## Request

Access-checked like every `/proof/*` route. Access alone is not enough: the body is

```json
{ "envelope": "<base64 of the envelope JSON bytes>", "signature": "<base64 Ed25519 signature>" }
```

The router Worker signs `tealstreet/automation-dispatch/v1\0 || envelope bytes` with a key only
it holds. Boxes hold the public half in `TEALSTREET_AUTOMATION_DISPATCH_PUBLIC_KEY` (base64,
32 bytes). Without a valid key the route answers 503 `unavailable`. Body limit 16 KiB.

The envelope (closed: an unknown field is refused):

| Field           | Meaning                                                                                                          |
| --------------- | ---------------------------------------------------------------------------------------------------------------- |
| `v`             | `1`                                                                                                              |
| `owner`         | The user id                                                                                                      |
| `accountDigest` | The account join id (`account-signing-mode`'s `accountDigest`), 64 hex                                           |
| `venue`         | The exchange the automation was made for, as its `ExchangeName`                                                  |
| `triggerId`     | The DO's trigger id                                                                                              |
| `automationId`  | The automation's id                                                                                              |
| `source`        | `webhook`, `alert` or `study`                                                                                    |
| `intentId`      | The UUIDv7 the DO minted and claimed just before this dispatch                                                   |
| `fingerprint`   | `sha256(tealstreet/automation-action/v1\0 + canonical({action, intentId, venue}))`, hex                          |
| `limits`        | `{ maxOrderUsd?: number, symbols?: string[] }`: `symbols` are the account's own market symbols (`Market.symbol`) |
| `riskRevision`  | The DO's newest risk-policy revision (§14)                                                                       |
| `expiresAtMs`   | At most 10 s after the box's clock                                                                               |
| `action`        | One `cli-core` `ClassifiedOrderAction`, or a chase start (below)                                                 |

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
"fingerprintDiffers"}` and `503 {reason: "unavailable"}`, and Access's own 4xx refusals. Nothing
ran. The DO settles the intent not-sent. A `500 {reason: "unknown"}` (the route's task failed, or the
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
- The market, positions and every check below are read after the turn comes.
- **A repeat** is the same `intentId` with the same `fingerprint`. While its first copy waits or runs,
  and for 60 s after it ended, it gets that copy's answer and runs nothing, even past its own expiry.
  If the first copy ended without an answer the repeat gets `500 unknown`. `triggerId` is not the key:
  every action of one `;` chain carries the same one.
- **The longest hold is 120 s** (`TURN_MAX`). No leg starts more than 10 s after the intent was
  minted, and each venue request ends by its own limit (20 s, a signature 5 s), so orders of one
  request each hold about 35 s at worst. The cap covers an order that chains several requests or a
  call that never answers. At the cap the receipt is `unknown` and the next dispatch may start.
- The turn is held by the route and by the work it hands to the algo host, and ends when both are
  gone: finished, dropped, panicked, or the account disposed. A chase gives it back once started.
- Turns and answers are in memory: a box restart forgets both, and the router's ledger stays the
  primary dedupe.

## Receipt (200)

```json
{ "intentId", "triggerId", "outcome": "placed" | "applied" | "started" | "refused" | "unknown",
  "venueOrderId", "clientOrderId", "jobId", "symbolInput", "market": { "symbol", "step" } | null,
  "error": { "message", "outcome", "reason"?, "revision"? } | null, "orders"? }
```

- `symbolInput` is the symbol token as written, `market` the market it named
  (`exact`, `tradingView`, `canonical` or `baseQuote`), `null` on `noMarket`, on an account refusal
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
resident for the owner), `accountNotFound` (residents, none with that digest on that `venue`), `noMarket`,
`symbolNotAllowed`, `overSizeCap`, `sizeUnavailable`, `invalidSize`, `invalidPrice`,
`noPosition`, `ambiguousClose`, `notLoaded`, `riskPolicyStale` (with `revision`, the DO's),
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
3. The size cap, on the rounded order's USD notional (inverse: contracts × contract size), every
   close leg included (at the last price). It applies to each order by itself, never to their sum. It refuses the whole action; it never
   shrinks, so a position larger than the cap is not closed by the automation. A linear
   market quoted in anything but a USD quote (`safe_cex_symbols::USD_QUOTES`) cannot be compared
   with it and refuses `sizeUnavailable` when a cap is set.
4. The enforced-risk interim (§14), for openings only: reduce-only orders and closes pass. A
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
   A chase is capped at its planning quote; it then reprices a fixed size, so its notional
   follows the market.

**Interim placeholder.** The resident's reported policy comes from TEAL-656 checkbox 1 (SDK
#4425, `Running::automation_risk_policy`). Until that lands, `reported_risk_policy` returns
none, so every automated opening refuses `riskPolicyStale`; closes and reduce-only orders run.

## The exact market

A symbol opens or closes only the market it names. Nobody is there to correct a guess, so this is
stricter than the CLI's `resolve_market`, which aims for a match:

- The account's own symbol or id always names its market, and is the only way to name a dated one.
- A Hyperliquid builder market is listed as `XYZ|TSLA-PERP`. `action.symbol` may hold that `|`, so a
  mapped builder market arrives as the account lists it. `tests/data/automation-symbols.json` is the
  router's own list of symbols and what each names, copied unchanged and checked by a Rust test.
- A written quote must be the market's quote: `BTCUSDT` never lands on a USDC market.
- `.P`, `-PERP`, `-SWAP` and a ccxt settle coin name a perp. This exchange's TradingView prefix with
  a plain pair (`BYBIT:BTCUSDT`) names the spot pair, as it does on the chart.
- An `EXCHANGE:` prefix must be the account's own exchange. The router maps other exchanges'
  symbols before it signs; one that arrives unmapped is refused.
- Text that fits several markets names none. A bare base (`BTC`) works only with one listing.

Anything else is `noMarket`, never the closest match.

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
