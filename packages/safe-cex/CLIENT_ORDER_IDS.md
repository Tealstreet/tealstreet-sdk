# Client order IDs by venue

What each venue does with a client order ID, for anything that needs to find an
order whose placement response was lost. Surveyed 2026-10-11 from the adapters;
field names marked † come from payload types, not a live check. The contract
itself is in `CLAUDE.md` → "Client order ID contract".

**Minted** is what `exchange.mintClientOrderId(opts)` returns: the venue's own
generated format, so broker attribution carried by the ID survives. It returns
`undefined` for a venue that refuses caller IDs, a shape it refuses (anything
but plain Limit/Market; Paradex also refuses `close`), an order above the
market's max size, or an unknown market.

The Rust wrapper applies the same caller-ID preflight as each TS adapter.
Binance, Binance PM and Phemex preserve the rules and broker-attributed mint
formats below; caller IDs reach the engine unchanged. An invalid order anywhere
in a batch prevents the entire batch from reaching the engine. Lighter rejects
caller IDs before any engine command.

| Venue                        | Caller rule              | Minted              | Attribution          | Where the ID lands on a mapped `Order`                    |
| ---------------------------- | ------------------------ | ------------------- | -------------------- | --------------------------------------------------------- |
| Binance                      | `[.A-Z:/a-z0-9_-]{1,36}` | `x-s3vFFRQp…`       | in the ID            | `info.clientOrderId` (REST), `info.c` (WS)                |
| Binance Spot                 | `[A-Za-z0-9_-]{1,36}`    | `x-s3vFFRQp…`       | in the ID            | **`Order.id`**                                            |
| Binance Options              | `[A-Za-z0-9_-]{1,36}`    | generic, no prefix  | none                 | `Order.clientOrderId`                                     |
| Binance PM                   | `[.A-Z:/a-z0-9_-]{1,32}` | `x-s3vFFRQp…`       | in the ID            | **`Order.id`**                                            |
| OKX (+EU, demo)              | `[A-Za-z0-9]{1,32}`      | `4415b2ef965e42BC…`; stops `ts` + 30 | ID + `tag`  | `info.clOrdId`                                            |
| BloFin                       | `[A-Za-z0-9]{1,32}`      | `b3cdedc0a20880ba…`; stops `ts` + 30 | ID + body `brokerId` | `info.clientOrderId`                       |
| Phemex                       | `.{1,40}`                | `Tealstreet_…`      | in the ID            | `info.clOrdID`                                            |
| Bybit (+demo, inverse, spot) | `[A-Za-z0-9_-]{1,36}`    | `ts…`               | header               | `info.orderLinkId`                                        |
| Bitget (+inverse, USDC)      | `[.A-Z:/a-z0-9_-]{1,32}` | `ts` + 30 alnum     | header               | `info.clientOid`                                          |
| KuCoin, KuCoin Spot          | `[A-Za-z0-9_-]{1,40}`    | `ts…`; futures sized stops and entries with a stop `ts-…` | header               | `info.clientOid` † (WS)                                   |
| BingX                        | 1–40, no uppercase       | `ts…` (lowercase)   | header               | `info.clientOrderId` (REST), `info.c` (WS)                |
| Bitrue                       | `.{1,31}`                | `ts` + 29 alnum     | header               | `info.clientOrderId` (REST), `info.c` (WS)                |
| WEEX                         | `[.A-Z:/a-z0-9_-]{1,36}` | `ts…`               | none                 | `info.clientOrderId` †                                    |
| Coinbase (+spot)             | `\S{1,128}`, not `close` ‡ | `tealstreet-…` ‡    | none                 | `parentId`, `info.client_order_id`                        |
| ApeX Omni                    | `\S+`                    | `ts…`               | body `brokerId`      | `info.clientOrderId` / `info.clientId`                    |
| Bitunix                      | `\S+`                    | `ts…`               | none                 | **`Order.clientOrderId`**, `info.clientId`                |
| Paradex                      | `.{1,64}`, not `close`   | `ts_…`              | header               | `info.client_id`                                          |
| Orderly family               | `(?!-).{1,36}`           | `ts…`               | body `broker_id`     | `info.client_order_id` / `info.clientOrderId` †           |
| WOO                          | positive safe integer    | 15-digit number     | body `broker_id`     | `info.client_order_id` (v1) / `info.clientOrderId` (v3) † |
| Crypto.com                   | `.{1,36}`                | `ts…`               | none                 | **dropped** — mapper keeps no `info`                      |
| Backpack                     | uint32                   | 9-digit number      | header               | **dropped** — mapper keeps no `info`                      |
| GRVT                         | decimal, < 2^63          | 9-digit number      | builder fee          | **`Order.id`**                                            |
| Hyperliquid (+spot)          | `0x` + 32 lowercase hex  | random `0x…`        | builder fee          | **`Order.clientOrderId`** (WS and REST)                   |
| TxFlow (testnet)             | 1–64 UTF-8 bytes, no `0x` prefix | `ts_…` | none configured | `Order.clientOrderId` (WS and REST) |

KuCoin Futures refuses a caller's ID that starts with `ts-`: that start marks the stops this SDK may make smaller (TEAL-1543).

OKX mints with the account's sub-broker code instead when `extra.okxBrokerId`
is a valid OKX `tag` (1-16 alphanumerics); the engine sends the same code as
`tag`. Anything else keeps `4415b2ef965e42BC`.

Hyperliquid is the one venue that honors (and mints for) every shape it places,
stops and brackets included; only a trailing stop, which it does not support,
mints nothing. It also puts a cloid on every order it sends, so the WS handler
can identify its own orders — see `src/exchanges/hyperliquid/CLAUDE.md`.

‡ Coinbase Advanced Trade takes no reduce-only flag and reports none, so the
engine reads a derivative row whose ID starts `tealstreet-ro-` as reduce-only
(TEAL-955). The engine mints that prefix for a reduce-only or close order, and
`mintClientOrderId` (Coinbase, not Coinbase Spot) for a reduce-only one; a
close takes no caller ID. The engine refuses the prefix, before sending, on an
order that is not reduce-only.

**Refuse caller IDs** (`mintClientOrderId` → `undefined`): Lighter, Kraken
(+spot), MEXC, AsterDEX, HyroTrader, Polymarket.

## Lookup

`exchange.findOrderByClientOrderId(symbol, id)` checks the store, then the
venue, and matches with `orderCarriesClientOrderId` — the ID's location on the
mapped `Order` in the table above. It never writes the store. The base version
scans `fetchOrders([symbol])`, which lists OPEN orders only and on several
venues returns the store on failure, so its miss is `definitive: false`: it
cannot tell an order never placed from one already filled or cancelled. A venue
override that asks about closed orders too is still never definitive (below). A venue that refuses caller IDs always misses without a
request. A venue fetch that fails can throw (Backpack) — treat that as "could
not check". A match is returned with its status, which may already be filled
or cancelled, so read `order.status` rather than assuming it is open. Crypto.com and Backpack drop the ID from their mapped orders, so their
lookup can never find one.

**A "does not exist" answer is never definitive, on any venue (TEAL-43).** No
venue documents a bound on when an accepted order becomes visible to its query:
OKX says an `sCode` 0 order "may not entered matching engine at this point in
time" and bounds that only by an opt-in `expTime` header the SDK does not send;
Binance documents 503 "execution status UNKNOWN … could have been a success"
and no query-visibility guarantee. So **OKX** (+EU, demo; `GET
/api/v5/trade/order` by `clOrdId`, `51603`), **Binance USD-M/PM** (`GET
/fapi/v1/order` / `/papi/v1/um/order` by `origClientOrderId`, `-2013`, silent so
a lookup never toasts "Order does not exist"), **Phemex** (an empty
`/api-data/g-futures/orders/by-order-id`) and **Paradex** (an empty open+history
scan) all answer a miss with `definitive: false`. Each still uses the primary
key. **A found refusal row is not definitive either (TEAL-43, follow-up).** No
venue keeps a client ID unique for good: Binance and GRVT only among open
orders, OKX returns "only the latest" order for a reused `clOrdId`, Phemex and
Paradex leave the scope undocumented, and a caller may supply its own ID. A
live capture (2026-12-01) showed Hyperliquid resting two open orders under one
cloid and answering `orderStatus` with a third, `badAloPxRejected`, send under
it. So Binance `REJECTED`/unfilled `EXPIRED*`, Phemex unfilled
rejected/expired/cancelled, Paradex refused or non-user-cancelled unfilled,
Hyperliquid `*Rejected` and GRVT `REJECTED` rows all answer
`{found: false, definitive: false}`. Phemex adds such a row as `ended`, which proves how an
order ended only to a caller that already holds that order's venue ID. Bybit is not definitive either: its order
history lags, so a just-filled order can be missing from both endpoints.
**Hyperliquid** asks `orderStatus` by cloid, which sees filled and cancelled
orders and never writes the store (its `fetchOrders` would); the venue accepts a
nonce up to two days old, so nothing bounds when a send still in flight can land.

No venue therefore answers "never placed": callers tell the user to check open
orders — the web resolver's rule is in `apps/web/src/order/CLAUDE.md`, and the
TWAP restore re-places a slice only on a definitive miss, which no venue gives.

## Gaps this leaves

- **Few venues look up closed orders** (OKX +EU/demo, Binance USD-M/PM,
  Phemex, Paradex, Hyperliquid, GRVT). Every other venue scans open orders, so a
  filled or cancelled order is invisible to it.
  Several expose a single-order endpoint that could be wired the same way
  (KuCoin `byClientOid`, Crypto.com `ORDER_DETAIL`, Backpack `ORDER_QUERY`,
  Binance Spot `ORDER` with `origClientOrderId`).
- **The ID's location differs by venue** (`Order.id`, `parentId`, several
  `info.*` names, sometimes different between REST and WS on one venue), so a
  matcher needs a per-venue accessor rather than one field.
- **Crypto.com and Backpack drop it entirely**, so their orders can only be
  matched by shape (symbol, side, size, price, time).

## Standalone stops (TEAL-550)

OKX, Bitget and BloFin also honor a caller ID on one standalone stop-loss or take-profit (no attached legs,
no trigger price other than its own price), sent on the venue's own conditional-order field and
mapped back from its REST and WS rows. `isStandaloneStopClientOrderShape` is the shared TS shape;
`mintClientOrderId` returns an ID for it there. Brackets and trailing stops still refuse. Only the
Rust adapters honor this shape; the retained TS references keep their regular-only guard. Bitget
mints a fixed `ts` + 30 alphanumerics, so Auto SL can always rewrite the prefix in place; for a
whole-position stop that mint starts `tsfullpos`, the only thing that makes the engine send and read it as
one (TEAL-1189). A stop that is given a size never goes out under that prefix: the engine mints another. OKX and
BloFin mint the same `ts` form for a stop (`ClientOrderIdRule.mint` receives the order) and keep
their broker-prefixed mints for every other shape; their `tag` / `brokerId` body field still carries
attribution. OKX and BloFin merge a full-position leg with the opposite full leg into one order,
which keeps one ID, so that merge is refused `NotSent` when either leg carries a caller ID. The
engine tells its own IDs by the broker prefix (on OKX, the account's code or the default one), which
is why a stop's mint must not carry it; a caller that sends a broker-prefixed ID is read as the SDK.
Because NX asks for a mint on every manual stop, the OKX and BloFin TS rules honor only sized stops:
a whole-position stop gets no caller ID there, so it keeps an engine ID and still merges with the
other full leg as before. Bitget unified accounts merge two marked full legs into one order that keeps
the first one's ID (TEAL-1189); Classic never merges and honors both. An edit that the venue
performs as cancel and re-place (giving a Bitget UTA full-position stop a size) gives the replacement a generated
ID, as every cancel+replace does; NX still adopts untagged stops on an Auto SL side.

## Protective orders and child namespace continuity

Hyperliquid and Bitrue honor a caller ID on the entry/native protective order. When an entry supplies an ID,
its independently minted SL/TP children retain its namespace: Hyperliquid preserves `0x` plus the first eight
hex digits (92 random bits remain); Bitrue preserves at most eight ASCII characters and its fresh
suffix characters. A leg-specific final character differs from the parent and other child even when random bytes repeat.
Short minted suffixes are zero-padded to at least the caller length (or prefix plus one character), within
native limits, so even empty entropy output retains the namespace and distinct leg marker. Child IDs stay
distinct within the bracket and are included
in execution receipts before the write. Without a caller ID, generation is unchanged. No product-specific tag is
interpreted by the SDK. Native and retained TS payload tests exercise both paths.

| Venue / shape | Caller ID support in this change | Native constraint / evidence |
| --- | --- | --- |
| Hyperliquid / spot, sized and position TP/SL | Supported; existing behavior | `0x` + 32 lowercase hex digits; [exchange endpoint](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint) |
| Hyperliquid bracket children | Parent namespace preserved on distinct child IDs | Same format and length as the entry |
| Bitrue sized protective/close stop | Supported on one unsplit native order | Fewer than 32 characters; [futures order API](https://www.bitrue.com/api_docs_includes_file/futures/index.html) |
| Bitrue bracket children | Parent namespace preserved on distinct child IDs | Native `triggerOrderCreateParams[].clientOrderId`; same fewer-than-32-character limit |
| Bybit / inverse / demo / HyroTrader positional TP/SL | No caller ID field at this endpoint | [Set Trading Stop](https://bybit-exchange.github.io/docs/v5/position/trading-stop) creates system-owned child orders; no `orderLinkId` parameter |
| Bybit entry-attached SL/TP | No independently selectable child ID | [Place Order](https://bybit-exchange.github.io/docs/v5/order/create-order) provides the entry's `orderLinkId`, not a child ID |
| OKX / EU / demo standalone SL/TP | Supported on one conditional algo (TEAL-550); refused where a full leg would merge into one algo | Native `algoClOrdId`, up to 32 alphanumerics, echoed on REST and WS rows (live 2026-12-13); [OKX API](https://app.okx.com/docs-v5/en/) |
| OKX / EU / demo bracket children | Not supported: the legs' `algoClOrdId`s carry the bracket link | `attachAlgoClOrdId` exists natively |
| Bitget / inverse / USDC standalone SL/TP | Supported on one Classic TPSL plan or UTA `tpsl` strategy (TEAL-550) | `clientOid` on [place TPSL order](https://www.bitget.com/docs/catalog/classic-contract-plan/classic-contract-plan) and UTA `place-strategy-order`, echoed on UTA REST and WS rows (live 2026-12-13; Classic not measured) |
| BloFin standalone TP/SL | Supported on one TP/SL order (TEAL-550); refused where a full leg would merge with the held opposite one | [BloFin API](https://docs.blofin.com/index.html), `clientOrderId` on TP/SL, echoed on REST and WS rows (live 2026-12-13) |
| Other venues | Unchanged | Existing table above and each adapter's shape guard remain authoritative; no new protective-ID support is claimed |

Numeric and broker-attributed ID formats are not rewritten by this change. Callers must still use
`mintClientOrderId` to discover supported shapes, and must not infer protective support from ordinary-order
support. Bitrue amendments still cancel then replace: callers requiring continuous protection must place a new
stop before cancelling the original and retain the original when the new placement is refused.

The distinctness guarantee is bracket-local for caller ASCII namespaces. An unrelated caller can deliberately
choose any venue-valid ID, including a derived child ID; neither these stateless helpers nor the venue APIs
reserve an exclusive SDK namespace. Random suffixes reduce accidental cross-bracket collisions, but do not
prove global uniqueness against arbitrary user-selected IDs.
