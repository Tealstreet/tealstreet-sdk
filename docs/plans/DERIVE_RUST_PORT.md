# Derive Rust port (TEAL-229)

Derive (formerly Lyra) **v3** perpetuals. Spot and options are out of scope for
the paid integration. Follow `VENUE_PORT_BRIEF.md`. The closest templates are
Paradex (DEX, REST-polled candles, `public.rs` split) and GRVT (EIP-712 secp256k1
orders, session login). Mainnet, preview and production stay disabled until beta
admission.

Derive v3 replaced the v2/Lyra API: settlement is a ZK app batching to Ethereum
L1, there is no Derive L2 or LightAccount wallet, and the owner is an EOA or
multisig. Use only the v3 docs (`https://docs.derive.xyz/llms-full.txt`). The
official `derivexyz/derive-rs` SDK is an oracle for tests, never a dependency
(its `MAINNET_SPOT_VAULT` constant is wrong).

## PR sequence

1. Identity (#4029): `ExchangeName::Derive`, metadata, symbol converter.
2. Crate, signing primitives, public data, registration, public tape (this plan).
3. Private read: session login, subaccount, balance, positions, orders, streams.
4. Trading core: place, cancel, nonce allocator, order pacer, Unknown outcomes.
5. Amend and trigger orders.
6. History queries.
7. Beta admission.
8. Hosted/DELEGATED signing (mobile).
9. CLI.

A crate cannot land alone: `harness/ci-selection.mjs` maps every
`sdk-rs/venues/*` directory to a WASM family, so the crate ships with its family.

## Endpoints

| | Mainnet | Testnet |
|-|-|-|
| REST (POST, bare params body) | `https://api.derive.xyz/v3/<method>` | `https://testnet.api.derive.xyz/v3/<method>` |
| WebSocket (JSON-RPC) | `wss://api.derive.xyz/v3/ws` | `wss://testnet.api.derive.xyz/v3/ws` |
| Chain id (EIP-712) | 1 | 11155111 (Sepolia) |

REST responses are a JSON-RPC envelope: `{"id": ..., "result": ...}` or
`{"id": ..., "error": {"code", "message", "data"}}`, even over HTTP. Public reads
are limited to 5 TPS per IP.

## Signing (`src/sign.rs`, done)

The EIP-712 domain is `Matching` / `1.0` / chain id /
`0xeB8d770ec18DB98Db922E9D83260A585b9F0DeAD`. Then:

```
digest = keccak(0x1901 || DS || keccak(TYPEHASH, subaccountId, nonce, module, keccak(data), expiry, owner, signer))
```

TRADE_MODULE data is seven static words: `abi.encode(asset, subId, limit·1e18,
amount·1e18, maxFee·1e18, subaccountId, isBid)`. Decimals carry at most twelve
fractional digits. The wire string is formatted from the signed word. Login is
EIP-191 over the decimal millisecond timestamp.

## Public data mapping (PR 2)

Both the Rust venue and the test-only TS reference
(`packages/safe-cex/src/__tests__/reference/derive/`) implement exactly this
mapping. The replay gate compares them without Derive-specific normalisation.

### Markets: `public/get_all_instruments {instrument_type:"perp", expired:false, page_size:1000}`

- Rows sit under `result.instruments`. Pages are read until `page == result.pagination.num_pages`.
- Keep only rows with `instrument_type == "perp"` and
  `instrument_name == base_currency + "-PERP"`. Risk-universe suffixed names
  (`ETH-PERP-42`) are excluded, so one symbol maps to exactly one instrument.
- `Market` fields:
  - `id` = `instrument_name`; `symbol` = `base_currency + quote_currency` (`ETHUSDC`).
  - `base` = `base_currency`; `quote` = `quote_currency`; `active` = `is_active`.
  - `precision.amount` = `amount_step`; `precision.price` = `tick_size`.
  - `limits.amount` = `{min: minimum_amount, max: maximum_amount}`.
  - `limits.leverage` = `{min: 1, max: perp_details.srm_perp_margin_requirements.max_leverage}`.
    When that is absent, use `1 / im_perp_req`; when that is also absent, use `1`.
    There is no `limits.price`.
  - `contract_size` = 1, `is_perpetual` = true, `is_spot` = false,
    `is_inverse` = false, `is_expiring` = false.
  - `taker_fee` = `taker_fee_rate`; `maker_fee` = `maker_fee_rate`.
- A row with a non-positive or non-finite step, tick or minimum is excluded.
  Duplicate ids or symbols fail the seed.
- Each market's signing identity is kept for PR 4: `base_asset_address`,
  `base_asset_sub_id`, `base_fee`, the fee rates.

### Tickers: seed with `public/get_tickers {instrument_type:"perp"}`, then stream `ticker_slim.<id>.1000`

The seed lives at `result.tickers[<instrument_name>]`; a stream update at
`params.data.instrument_ticker`. Both use the slim keys:

- `bid` = `b`, `ask` = `a`, `mark` = `M`, `index` = `I`.
- `last` = `M`. The slim ticker has no last-trade price, and Derive marks are
  fill-anchored.
- `percentage` = `stats.p × 100`, because `p` is a fraction.
- `open_interest` = `stats.oi`; `volume` = `stats.c` (contracts, 24 h);
  `quote_volume` = `stats.v`.
- `funding_rate` = `f` (hourly), with 0 when null. `funding_time` = the next
  top-of-hour, in ms, after `t`.
- Apart from `f: null`, missing or null numbers keep the previous value. In the seed they start at 0.

### Books: `orderbook.<id>.1.100`

Every message is a full snapshot (`bids` and `asks` as `[price, amount]`
strings), published about every 100 ms. Replace the whole book on each message.
Drop a message whose `publish_id` is not greater than the last applied one for
that instrument. There is no REST seed and no gap recovery; the next snapshot
heals.

### Candles: REST only. Derive has no candle channel.

- `public/get_tradingview_chart_data {instrument_name, start_timestamp,
  end_timestamp, period}` takes timestamps in **seconds** and `period` as a
  decimal string of seconds.
- Allowed periods are `60 300 900 1800 3600 14400 28800 86400 604800`
  (1m 5m 15m 30m 1h 4h 8h 1d 1w). Every other interval refuses before any request.
- A row maps to `{timestamp: timestamp` (seconds, as every safe-cex candle), `open: open_price, high: high_price,
  low: low_price, close: close_price, volume: volume_contracts}`, sorted
  oldest-first. Buckets without trades are absent and are not synthesised.
- `FetchCandles` without `from` reads `[to - interval × min(limit ?? 500, 1000), to]`, where `to`
  defaults to now. With `from`, it reads `[from, to]`.
- Live candles poll the same endpoint, once immediately on the first listener for a
  `(symbol, interval)` and then 10 s after each poll completes. Each poll reads
  `[now - 2 × interval, now]` (seconds). The first successful poll emits only the newest
  row. Later polls emit, oldest first, every row with a later `timestamp` than the
  last emitted row, or the same `timestamp` with any changed value. A failed poll is
  reported and retried on the next tick. Polling stops when the last listener leaves.

### Sockets

Frames are sent byte-for-byte as below, because the replay gate compares subscriptions:

- **On open**, send one frame for every market's ticker, in market order:
  `{"id":<n>,"method":"subscribe","params":{"channels":["ticker_slim.<id>.1000",...]}}`.
  Then send one frame per active book listener, in listen order:
  `{"id":<n>,"method":"subscribe","params":{"channels":["orderbook.<id>.1.100"]}}`.
- A book listener registered before markets load is held and sent with the on-open frames.
- **On the first book listener** for a symbol while open, send that same book frame.
  **When the last listener leaves**, send
  `{"id":<n>,"method":"unsubscribe","params":{"channels":["orderbook.<id>.1.100"]}}`.
- `<n>` is a per-connection counter that starts at 1 and increments per frame.
- Replies carrying an `id` are acknowledgements. A reply with `error` is reported, not retried.

- One public socket, `SocketChannel::Public`, at the WS URL.
- Subscribe with `{"method":"subscribe","params":{"channels":[...]},"id":n}`.
  Notifications arrive as `{"method":"subscription","params":{"channel","data"}}`.
- The server pings about every 180 s; answer those pings. Also send the text frame `ping` 30 s
  after open and after each heartbeat. The server replies with the text `pong`, which is ignored.
- A connection may hold at most 10,000 channels, and an IP at most 4 connections.

### Read-only option markets and quotes (TEAL-432)

- Opt in with the existing SDK `enableOptionMarkets` setting. The public catalogue
  reads `public/get_all_instruments` with `instrument_type: "option"` and
  `expired: false`, across all risk universes. Private accounts scope that
  public request to the selected subaccount's `risk_universe_id`.
- A complete paginated listing appends its rows to the perp catalogue. An
  empty listing or Derive code `12001` completes with no option markets. Active
  status comes from the instrument. The venue instrument name is both the ID
  and the option symbol. Expiry is `option_details.expiry * 1000`; strike,
  call/put, index and settlement price also come from the details. Options
  carry a contract size of one and cash settlement in the quoted asset.
- `fetchOptionChains` groups active rows by underlying and chain. The ID is
  `<currency>-USD` in PRIME (risk universe 1), with `@<id>` elsewhere.
  `fetchOptionChain` uses the catalogue to resolve the chain and its selected
  UTC dates, then joins the relevant `public/get_tickers` option responses by
  instrument ID. The endpoint takes a currency and `expiry_date` (YYYYMMDD).
- `ticker_slim.<instrument>.1000` sends the same quote fields as the REST
  snapshot. The direct engine subscribes to listed active options named by
  ticker interest or an open order book. Perps keep their normal subscriptions.
  Option fields travel in sparse SCXF section 37, `OPTION_TICKERS`, indexed by
  the existing ticker table. Each row has 4 little-endian u32 header words
  (ticker row, Greek convention code, units string ref, padding) and 14 f64s
  (mark/bid/ask IV; bid/ask size; index/forward; min/max price; delta/gamma/theta/
  vega/rho). NaN encodes absent numbers. Code and string ref are both
  `u32::MAX` for a missing Greeks object. A zero bid or ask clears that side's
  IV and size. IVs are fractions.
- The mainnet capture at 2026-12-16 17:04 UTC covered 5,700 unexpired options
  over six pages. The replay fixture retains selected ETH, BTC and ZEC
  instrument and expiry snapshots and a live ETH WebSocket quote. Its
  TypeScript reference and Rust venue compare against the same mapped rows.
  A native mainnet smoke test sent the SDK's public requests and loaded 18
  chains, 36 quotes for one ETH expiry, and an ETH ticker from the live socket.

Derive's Greeks use `bsQuote`. Across nine mainnet expiry snapshots (ETH, BTC
and ZEC), compare ticker Greeks to Black-Scholes/Black-76 at the reported
forward, mark IV and time to the listed expiry (365 calendar days per year).
Median relative errors, for published magnitudes greater than 1e-6, were
0.005% for forward-based delta (486 samples), 0.039% for gamma per USDC move
(446), 0.021% for vega per volatility point (470), and 0.361% for theta per day
(486). Rho is the venue's published premium-times-years measure, carried
without rescaling. The SDK carries the measured convention with each quote.

Public references: [Instruments](https://docs.derive.xyz/api-reference/market-data/publicget_all_instruments),
[per-expiry tickers](https://docs.derive.xyz/api-reference/market-data/publicget_tickers),
[slim channel](https://docs.derive.xyz/api-reference/channels/tickerslim), and
[risk universes](https://docs.derive.xyz/trading/managers-and-risk-universes).

### NX follow-on

- Expose `supportsOptionsToggle` for Derive when wiring the existing account
  setting. Surface the instrument selector's Options category once the
  account lists options. Use `fetchOptionChains` for the underlying, chain and
  expiry picker. Request `fetchOptionChain({ underlying, chain, expiry })`
  for the selected expiry and layer fresher `Ticker.option` updates over it.
- Use `setOptionInterest(viewId, symbols)` for visible rows and release it
  when the view closes. The SDK's option symbol is the exact Derive
  instrument name, which can go through normal active-symbol selection and
  order book display. Respect `isReadOnly` while TEAL-434 adds writes.
- TEAL-425 covers catalogue refresh and retained expired rows. TEAL-433 and
  TEAL-435 cover account-held option interest and private option positions.
  TEAL-439 covers shared hosted snapshots and upstream interest. Keep the
  UI and device/hosted enablement tied to those follow-ons.

## Private account (PR 3)

Credentials follow the NX wallet-venue form, as Hyperliquid's do:
- `applicationId` is the owner wallet, a public address the venue reads.
- `key` is the session key's address. Startup checks it against the signing key.
- `secret` is the session key, the only custody.

Local signer setup takes `secret` and leaves `key` alone. The account form's generic
`subaccount` field, the numeric subaccount ID, picks a subaccount; a non-numeric value
fails construction.

- **Login.** Every private REST call carries `X-DeriveWallet`, `X-DeriveTimestamp`
  and `X-DeriveSignature` (EIP-191 over the millisecond stamp), signed fresh at
  dispatch. The private socket sends `public/login` with the same fields and id
  `"login"`. That reply is the only auth evidence; interests wait for it.
- **Subaccount.** `private/get_subaccounts {wallet}` when none is configured:
  one id is used; none refuses startup ("deposit on Derive first"). Derive gives every wallet
  a [fallback subaccount](https://docs.derive.xyz/trading/managers-and-risk-universes#the-fallback-universe)
  in risk universe 0 that cannot trade, so several ids are the normal case:
  `private/get_all_portfolios {wallet}` tells which one that is and it is left out. If several
  remain, or that read is refused, startup is refused and names the ids. Error codes 14xxx
  (authentication) and 16xxx (restricted region, disabled account) fail startup before the first
  snapshot; any other refusal is reported in Derive's words and read again.
- **Snapshot.** `private/get_trigger_orders {subaccount_id}` and then
  `private/get_subaccount {subaccount_id}` at startup, on a `balances` or `trades`
  frame, and every 10 s. The second carries positions, open orders and margin:
  - balance total = `subaccount_value`, free = `max(initial_margin, 0)`,
    used = `max(total − free, 0)`, upnl = sum of position PnL;
  - positions are perps only, id = symbol, cross margin, one-way, leverage from the
    row (1 when absent). Each position's leverage is that market's setting; a
    market with no position keeps its last setting;
  - the position list is complete (`positionsComplete`, TEAL-1200) when every row is shown or
    is a plain zero. An option, an unlisted market, or a zero size with a `mark_value` leaves it
    incomplete. A failed, unreadable or rate-limited read, and one marked `failed_to_fetch`,
    withdraw it and keep the stored rows. So do a `trades` or `balances` frame (the second also
    reports position changes) and a write reply that filled or may have. Only a
    `get_subaccount` sent after them restores it;
  - open orders commit only if no streamed order row landed while the read was in
    flight. Otherwise another read follows;
  - after a [rate-limit refusal](https://docs.derive.xyz/reference/rate-limits) (error codes
    -32000 to -32099, or an HTTP 429) no snapshot read goes out until the wait it names
    (`"data": "Retry after 3120 ms"`) has passed, or 10 s without one. The pair then starts
    again from the trigger list.
- **Streams.** `{id}.balances`, `{id}.orders` and `{id}.trades` in one subscribe
  frame. An open or untriggered order row upserts; filled, cancelled, rejected and
  expired rows remove it. A trade is one fill keyed by `trade_id` (a replayed frame
  is not a second fill), with its fee and realized PnL. `label` is the client
  order id, after the closing mark on a reduce-only trigger (see Trigger orders).

## Trading (PR 4)

Writes run one at a time through an engine serial plan, in `src/trading.rs`.

- **Orders.** `private/order` with the order fields, `referral_code`, and the
  signed `nonce`, `signature_expiry_sec`, `signer` and `signature`. The same request
  carries the session-login headers. The step in `src/order_sign.rs` fixes the nonce
  and expiry at dispatch:
  - nonce: the engine's `DERIVE` domain, keyed by the session-key address:
    `floor(ms) × 10^6`, or one more than the last nonce;
  - expiry: the dispatch second plus 100 days for a resting order (gtc,
    post_only), or 300 s for market, IOC and FOK. Derive allows at most 120 days,
    and an order leaves the book 5 s before its expiry.
- **Order shape.** Limit takes `gtc`, `post_only`, `ioc` or `fok`. Market sends
  no `time_in_force`; its `limit_price` is the ticker's `maxp` for a buy or
  `minp` for a sell, rounded inward to the tick. `reduce_only` is accepted only on
  market, IOC and FOK, as Derive requires. `clientOrderId` is the `label`
  (1 to 64 bytes, unique among open orders; at most 59 on a reduce-only trigger,
  whose label starts with the closing mark, see Trigger orders). Trigger, protective, STP and
  option fields are refused before sending.
- **`max_fee`** is a cap, not the fee charged:
  `2 × max(maker, taker) × max(limit, index) + base_fee / amount`, rounded up to
  0.000001.
- **Replies.**
  - A `result` at HTTP 200 is accepted. An order reply's `order_id` completes the
    command, and the row updates the store.
  - A JSON-RPC error envelope below HTTP 500 is Rejected, except -32603
    (internal error) and 9000/9001 (order and engine confirmation timeouts, which
    Derive documents as "accepted; query order state before resubmitting").
  - Anything else is Unknown and is never resent.
  - Every write is followed by a subaccount snapshot.
- **Cancel.** `private/cancel {order_id, subaccount_id, instrument_name}` and
  `private/cancel_by_instrument {subaccount_id, instrument_name}`.
- **Amend** (PR 5) is `private/replace` for a resting limit order:
  - the new order is for the size still open (`amount − filled`), at the new price;
  - it keeps the old order's post-only flag and label;
  - `expected_filled_amount` is the current fill, so Derive refuses the replace if
    the old order filled further in the meantime;
  - the new `order_id` completes the command.
  - A reply that cancelled the old order but carries `create_order_error` fails
    the command with no outcome, because the old order is gone.
- **Trigger orders** (PR 5): StopLoss and TakeProfit are market orders with
  `trigger_type` `stoploss`/`takeprofit` and `trigger_price_type` `mark`. The
  trigger is `triggerPrice`, or else `price`.
  - Any trigger type other than mark is refused; Derive supports only mark.
  - The limit is the live band scaled from the mark to the trigger:
    `trigger × maxp / mark` for a buy and `trigger × minp / mark` for a sell,
    rounded inward. Derive refuses a trigger whose limit is unfillable (11055).
  - The signature lasts 60 days; Derive requires 30 to 90.
  - Untriggered orders are not in `open_orders`, so each snapshot reads
    `private/get_trigger_orders` first; both lists commit together. The order matters: a
    trigger that fires moves from that list to the book, never back, so one that fires
    between the reads is still in the book. If it is in both, the book row is kept. After a
    failed trigger read, positions and balance still refresh and orders do not.
    The pair commits one account read cover, dated from `get_trigger_orders`' release
    (TEAL-1006). It does not see TWAP orders: they are only in `private/get_algo_orders`,
    which this read does not fetch, and this adapter places none. A failed list, a carried row
    that does not map, a row naming no market, or an order change or write answered while the
    pair was out proves none. An order on a market the client does not carry, such as an option,
    is skipped and never claimed as absent; an overtaken pair is read again at once.
  - They cancel through `private/cancel_trigger_order {order_id, subaccount_id}`.
    Cancel-by-symbol also cancels each stored trigger on that symbol after
    `cancel_by_instrument`, because one left behind can still fire.
  - Derive refuses replacing a trigger (11054); amend accepts only limit orders.
  - No Derive order row says reduce-only, under any name. A trigger sent `reduce_only` therefore
    carries a label starting `tsro:`, followed by the caller's id if there is one; the row returns
    it, and maps to reduce-only with the mark taken off the id. A caller id that starts with the
    mark, or is too long to share the 64 bytes with it, is refused before sending.
  - The mark counts only on a row with a `trigger_type`. Any other order with that prefix can open
    a position: it reads as not reduce-only and keeps its label whole, also through a replace.
  - Reduce-only market, IOC and FOK orders carry no mark, because they never rest. Their
    short-lived open rows and their order history therefore read as not reduce-only.
  - An unmarked trigger (placed on Derive's site, by another tool, or before TEAL-1145) is not
    known to close. Its size and side against the position prove nothing: Derive leaves a
    trigger in place when the position closes, and without `reduce_only` it then opens one.
- **Not yet:** conditional limit orders, attached TP/SL, leverage, margin type and
  position mode. These are refused as unsupported.

## History (PR 6)

`Query::Fills` reads `private/get_trade_history`, `Query::OrderHistory` reads
`private/get_order_history` and `Query::Income` reads trades, then
`private/get_funding_history`. All three page by number from 1 with `page_size` 1000.

- **Window end fixed at the first page.** `to_timestamp` (`end_timestamp` for funding) is the
  caller's `to` or the command time, and every later page sends the same value, so rows
  that land during the walk cannot shift a page.
- **Stop at `num_pages`.** The venue answers a page past `num_pages` with the last page,
  so a walk that relied on an empty page would loop. When another page is still needed, a
  nonempty page of only repeated identities stalls the walk as incomplete; a repeated final
  page completes it, and an empty page before the last continues it.
- **Order history has no instrument filter.** The symbol is applied locally. It holds only
  terminal orders; live trigger orders come from `get_trigger_orders`.
  Derive sets `rejectOrderHistoryFilters`: the venue has no order id or status filter,
  so a read asking for either is refused rather than answered unfiltered.
- **Income.** Each trade gives `REALIZED_PNL` (`realized_pnl_excl_fees`) and `COMMISSION`,
  or `REBATE` when the fee is negative, with ids `<trade_id>:pnl` and `<trade_id>:fee`.
  Funding events give `FUNDING_FEE` with id `<batch_uuid>:<instrument>:<timestamp>`, only
  once their `batch_status` is `Settled`: a batch still in progress or failed at any stage
  has not reached the account. A funding page names no subaccount; each event does, and one
  naming another subaccount fails the read. The funding event's `pnl` is the periodic perp
  settlement. It is not income: it would double
  count the trades' realized PnL. An `incomeType` filter skips any stage it excludes.
- **Limits.** A window with `from` and no `limit` walks to its start. Otherwise the default
  is 1000 rows. Rows are sorted newest first and truncated.
- **Live check pending.** The newest-first page order is assumed from the docs. The first
  funded-account read must confirm it, because stopping a walk early at `limit` depends on it.

## Beta admission (PR 7)

Derive joins the Rust beta roster (`BETA_VENUES`, `beta-venues.mjs`), and its
WASM family joins the generated beta loader. The construction rule sets
`betaAdmitted: true`. Only local session-key accounts are admitted: remote and
payload signing stay disabled until hosted signing (PR 8), so beta admission
refuses an account that is not `publicDataOnly` and is configured with a signing callback.
A `publicDataOnly` account is admitted even with a callback, which it never uses. Hosted
signing (PR 8) lifts the refusal for server signing, but not for an SDK `remoteSigner`; see
below. Production availability remains a separate gate, in NX's exchange metadata.

## Hosted signing (PR 8)

COSIGNED and DELEGATED follow the wallet-venue pattern of GRVT, Hyperliquid and TxFlow.
Every Derive sign request opens with `Sha256{statement}`: `derive-login/1` (the login
stamp and owner wallet) for headers and the socket login, and `derive-order/1` for an order
or replace. An order statement carries the owner, network, subaccount, nonce, expiry, login
stamp and the trade data. The venue derives its own digests from the statement through the
same derivation the device runs, so the two cannot disagree. Only the device also binds the
nonce to the stamp: the engine's nonce comes from the raw host clock and its stamp from the
calibrated protocol clock, which sit apart after a suspend or a clock correction, and a LOCAL
order must still sign then. A COSIGNED device would refuse such an order; that is one of the
gaps COSIGNED waits on.

- **Device (`hosted_wallet`).** `derive-address` returns the session key's address only for
  the device's own wallet. `derive-login` and `derive-order` rebuild the digests for the
  device's own wallet, its own signer address and its account's network. They refuse any
  of these:
  - a stamp more than 60 s from the device clock;
  - an expiry past 120 days or already passed;
  - a nonce off the stamp;
  - an unknown or duplicate field.

  The module is fixed to the trade module, so no statement can sign a transfer or a
  withdrawal.
- **Remote signer.** `Family::Derive` (native) and the TS `remoteSignerProvider` bind the
  address at setup. Each forwards a login (one signature) or an order (action and login) and
  returns `[sha256, address, signatures]`; an order's receipt carries its nonce as decimal
  text. The venue's login and order steps both check that the hash is their own statement's
  and that each signature recovers over their own digest; the order step also checks the
  bound address. `rust.derive-hosted-provider.wasm.test.ts` drives a keyless engine through
  the TS provider to the device's WASM, against local custody.
- **Server.** `remoteSigning` is enabled, so DELEGATED is available on the server. The
  account identity is the session key's address under the owner wallet and subaccount. A
  DELEGATED init's session key address must be the sealed secret's own address. This settles
  TEAL-503: a second session key for the same wallet is a separate account.
- **COSIGNED stays excluded** in the proof catalog until a live Hosted test passes with a
  funded account. NX keeps Derive LOCAL (`AWAITING_LIVE_TEST`) until then.

## Attribution

New orders and replacements send the crate's `REFERRAL_CODE` as `referral_code`
and omit `extra_fee`. Derive's public referral registry lists the case-sensitive
code `tealstreet` for Tealstreet's wallet. Fee-share credit still needs a fill to verify.

## Limits (PR 4)

- Retail wallets get 1 TPS of matching flow (orders, replace, cancels) with a
  burst of 5 per 5 s window, per wallet across every connection. Each
  (wallet, instrument) bucket has 1 token/s and capacity 5.
- Rejections are `-32000` with `data` = `"Retry after {ms} ms"`.
- Chase, scaled and TWAP surface the limit to the user instead of queueing for
  long.
