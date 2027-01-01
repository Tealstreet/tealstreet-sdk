# Reduce-only market orders

`Market.reduceOnlyMarket` says the venue accepts the SDK's reduce-only MARKET
order for this market. Native metadata always sets it; the TypeScript field is
optional so existing callers' Market and capability literals stay valid. It is
independent of `enforcesReduceOnly`, which covers enforcement across order
shapes, and of `closingOrdersOnlyClose`, which covers plain orders only. Hosts must
read the market field; a venue capability alone cannot distinguish a mixed
catalogue's spot and derivative markets. Missing or older metadata is false,
including `reduceOnlyMarket(undefined)` and absent SCXF market flags.

Native `Capabilities.reduce_only_market` is the conservative venue default and is exported as `reduceOnlyMarket` in the capability manifest.
The per-market field is authored by each native catalogue mapper and carried in
SCXF market flag bit 7. The capability uses bit 0 of the fourth capability word,
which used to be zero padding. Older producers therefore decode as false without
changing frame size. This metadata does not change order admission or NX gates.
A close or `nuke` reads it: where it is false, a close sized from an out-of-date position list waits for a
fresh read, on venues that have one (TEAL-1180).

## Evidence and values

Reviewed 2026-12-12. `true` below is supported by the linked first-party API
contract and the SDK's native MARKET request encoding. Where a venue names a
marketable IOC order instead of a distinct MARKET wire type, this refers to the
SDK's existing MARKET encoding. Spot rows are false; a margin-only close feature
is not assumed to apply to ordinary spot markets. Demo aliases share the parent
API contract; HyroTrader has its own service and is not inferred from Bybit.

| Venue / market type                                           | Value | API evidence                                                                                                                                                                                                                                                                                                                                                                              |
| ------------------------------------------------------------- | ----- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ApeX Omni perpetuals                                          | true  | [Create order](https://api-docs.pro.apex.exchange/): MARKET type with reduceOnly                                                                                                                                                                                                                                                                                                          |
| AsterDEX perpetuals                                           | true  | [Futures API v3](https://github.com/asterdex/api-docs/blob/master/V3%28Recommended%29/EN/aster-finance-futures-api-v3.md): MARKET type with reduceOnly                                                                                                                                                                                                                                    |
| Backpack perpetuals                                           | true  | [Execute order](https://docs.backpack.exchange/): Market type with reduceOnly                                                                                                                                                                                                                                                                                                             |
| Binance USD-M, COIN-M, Portfolio Margin derivatives           | true  | [USD-M new order](https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Order), [COIN-M new order](https://developers.binance.com/docs/derivatives/coin-margined-futures/trade/rest-api/New-Order), [PM new order](https://developers.binance.com/docs/derivatives/portfolio-margin/trade/New-UM-Order): MARKET and reduceOnly / closing position side |
| Binance spot and options                                      | false | Spot has no derivative reduce-only flag; the SDK's [options capability](../sdk-rs/venues/binance/src/options.rs) has no MARKET orders                                                                                                                                                                                                                                                     |
| BingX perpetuals                                              | true  | [Swap trade API](https://github.com/BingX-API/api-ai-skills/blob/main/skills/swap-trade/api-reference.md): MARKET with reduceOnly in one-way mode                                                                                                                                                                                                                                         |
| Bitget USDT, USDC and inverse derivatives                     | true  | [Classic place order](https://www.bitget.com/legacy-docs/classic/contract/trade/Place-Order), [UTA order management](https://www.bitget.com/docs/catalog/trading/order-management): market + reduceOnly / close tradeSide                                                                                                                                                                 |
| Bitrue                                                        | false | Default until measured                                                                                                                                                                                                                                                                                                                                                                    |
| Bitunix perpetuals                                            | true  | [Place order](https://www.bitunix.com/api-docs/futures/trade/place_order.html): MARKET and reduceOnly                                                                                                                                                                                                                                                                                     |
| BloFin perpetuals                                             | true  | [Place order](https://docs.blofin.com/index.html): market and reduceOnly; hedge mode uses closing position side                                                                                                                                                                                                                                                                           |
| Bybit linear, inverse, options, and demo                      | true  | [Create order](https://bybit-exchange.github.io/docs/v5/order/create-order): Market and reduceOnly apply to linear, inverse and option                                                                                                                                                                                                                                                    |
| Bybit spot                                                    | false | reduceOnly does not apply to spot in the same API contract                                                                                                                                                                                                                                                                                                                                |
| Coinbase Advanced / CFM and spot                              | false | Known unsupported for the requested capability                                                                                                                                                                                                                                                                                                                                            |
| Coinbase international / DRB perpetuals                       | true  | [Current OpenAPI](https://docs.cdp.coinbase.com/api-reference/coinbase-deribit-app-api/adv-starbase-openapi.json): private/buy and private/sell accept market and reduce_only; the venue default stays false for Advanced/CFM                                                                                                                                                             |
| Crypto.com perpetuals                                         | true  | [Exchange API](https://exchange-docs.crypto.com/exchange/v1/rest-ws/index.html): MARKET with REDUCE_ONLY execution instruction                                                                                                                                                                                                                                                            |
| Derive perpetuals                                             | true  | [private/order](https://docs.derive.xyz/api-reference/orderbook/privateorder): market and reduce_only                                                                                                                                                                                                                                                                                     |
| GRVT perpetuals                                               | true  | [Create order](https://api-docs.grvt.io/schemas/api_create_order_request/): is_market and reduce_only                                                                                                                                                                                                                                                                                     |
| Hyperliquid perpetuals, including builder perps               | true  | [Exchange endpoint](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint): reduce-only r on IOC limit orders used for MARKET                                                                                                                                                                                                                              |
| Hyperliquid spot                                              | false | Spot is excluded from the derivative capability                                                                                                                                                                                                                                                                                                                                           |
| HyroTrader                                                    | false | Default; no independently verified contract                                                                                                                                                                                                                                                                                                                                               |
| Kraken Futures                                                | true  | [Send order](https://docs.kraken.com/api-reference/order-management/send-order): mkt and reduceOnly                                                                                                                                                                                                                                                                                       |
| Kraken spot                                                   | false | SDK spot route has no reduce-only MARKET support                                                                                                                                                                                                                                                                                                                                          |
| KuCoin futures                                                | true  | [Add order](https://www.kucoin.com/docs-new/rest/futures-trading/orders/add-order): market and reduceOnly                                                                                                                                                                                                                                                                                 |
| KuCoin spot                                                   | false | SDK spot route has no reduce-only MARKET support                                                                                                                                                                                                                                                                                                                                          |
| Lighter and Robinhood derivatives                             | true  | [Official signer client](https://github.com/elliottech/lighter-python/blob/main/lighter/signer_client.py): create_market_order accepts reduce_only                                                                                                                                                                                                                                        |
| MEXC perpetuals                                               | true  | [Contract submit](https://mexcdevelop.github.io/apidocs/contract_v1_en/): type 5 MARKET with native close side                                                                                                                                                                                                                                                                            |
| OKX swaps and futures, including EU and demo aliases          | true  | [Place order](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order): market and reduceOnly / closing position side                                                                                                                                                                                                                                                   |
| Orderly perpetuals and KodiakFi / Mode / What / WOOFi aliases | true  | [Create order](https://orderly.network/docs/build-on-omnichain/restful-api/private/create-order): MARKET and reduce_only                                                                                                                                                                                                                                                                  |
| Paradex perpetuals                                            | true  | [Order instructions](https://docs.paradex.trade/trading/orders/order-instructions): reduce-only supports every order type                                                                                                                                                                                                                                                                 |
| Phemex perpetuals | true | [Contract trading API](https://phemex-docs.github.io/): Market with reduceOnly |
| Polymarket                                                    | false | Known unsupported                                                                                                                                                                                                                                                                                                                                                                         |
| TxFlow                                                        | false | Known unsupported                                                                                                                                                                                                                                                                                                                                                                         |
| WEEX perpetuals                                               | true  | [API support](https://www.weex.com/help/articles/slyw8x8boizrqvojz0ap3p52): /capi/v3/order accepts MARKET and reduceOnly                                                                                                                                                                                                                                                                  |
| WOO X perpetuals                                              | true  | [Send order](https://docs.woox.io/): MARKET and reduce_only; documented perpetual-only                                                                                                                                                                                                                                                                                                    |

## Live checks

Live verification is recorded separately from API evidence. A failed startup,
authentication, DNS lookup, or unfilled/refused opening does not verify reduce-only
MARKET support and does not turn documented support into a negative result.

The following live checks submitted small market entries followed by reduce-only
market closes through the existing SDK reference path (not a test-order endpoint):

| Venue          | Market     | Native amount | Entry order                          | Reduce-only MARKET order             |
| -------------- | ---------- | ------------- | ------------------------------------ | ------------------------------------ |
| Bitget         | TRXUSDT    | 37 TRX        | 1515607437825032192                  | 1515607450353418240                  |
| Bitunix        | LINKUSDT   | 0.28 LINK     | 2131712775520337920                  | 2131712783632183296                  |
| Kraken Futures | PF_DOGEUSD | 252 DOGE      | a3716945-7b77-4b09-9780-a91f92d422ec | a3716948-57f1-4a20-bab3-e59c79efcfff |
| Hyperliquid    | DOGE-PERP  | 252 DOGE      | 633114241467                        | 633114256046                        |

These are acceptance checks, not evidence that every order shape is enforced.
They do not change `enforcesReduceOnly`.

### Production engine checks, 2026-12-23

These ran through the production Rust engine build (`145407dcb3`). Each venue
opened a small long with a market order and closed it with a reduce-only MARKET
order of the exact size. A second long was then closed with a reduce-only MARKET
order three times its size. The captured requests carried that full size, so the
result is the venue's own handling; Lighter's request body was not readable. No
venue flipped the position.

| Venue / market                    | Exact-size close | Close larger than the position                                     |
| --------------------------------- | ---------------- | ------------------------------------------------------------------ |
| Bybit linear, inverse and options | filled, flat     | accepted, filled only the position, flat                           |
| OKX swaps                         | filled, flat     | accepted, filled only the position, flat                           |
| Phemex perpetuals                 | filled, flat     | accepted, filled only the position, flat                           |
| BloFin perpetuals (hedge mode)    | filled, flat     | accepted, filled only the position, flat                           |
| WOO X perpetuals                  | filled, flat     | accepted, filled only the position, flat                           |
| ApeX Omni perpetuals              | filled, flat     | accepted, filled only the position, flat                           |
| AsterDEX perpetuals               | filled, flat     | accepted, filled only the position, flat                           |
| Lighter (Robinhood) perpetuals    | filled, flat     | accepted, filled only the position, flat                           |
| KuCoin futures                    | filled, flat     | order ID returned, then canceled with no fill; position stays open |
| Paradex perpetuals                | filled, flat     | rejected with `REDUCE_ONLY_WILL_INCREASE`; position stays open     |

On KuCoin and Paradex a close must not be larger than the position: the venue
closes nothing instead of the part that fits.

These venues still rest on the API evidence above:

- Binance refused the available key (key, IP or permissions).
- GRVT loaded, but the account's builder fee authorization is too low for the
  engine to place an order.
- Backpack loaded with no balance. Lighter itself was not traded, only its
  Robinhood deployment.
- BingX, Derive, Orderly and its aliases, WEEX and Coinbase international had no
  complete key. MEXC, OKX EU and Crypto.com were not tested.
- HyroTrader remains false.
- Apart from Bybit options, spot, options and demo variants were not separately
  traded. Venue and alias
  values are pinned by the manifest tests. Per-market values are pinned by the
  venues' catalogue tests: Hyperliquid spot rows beside its perps, Binance
  spot, options, USD-M and COIN-M, Bybit spot, HyroTrader, linear, inverse and
  option, and OKX swap and X-Perp futures. OKX loads no other instrument type,
  so it has no `false` row.

## A full close beside resting reduce-only orders

Does a resting stop or reduce-only limit take size away from a full market close?
Reviewed 2027-01-01. "Live" was measured with orders, "docs" is the venue's own
text, and "not known" means neither was found. What the SDK sends per venue is
pinned by `packages/script-api-core/src/order/fullCloseBesideResting.test.ts`.

| Venue                                  | Resting orders take size from the close                                                                                   | Basis                                                                                                                                             |
| -------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bitget unified, hedge and one-way mode | no; it fills whole and cancels them                                                                                       | live; one-way 2027-01-01                                                                                                                          |
| Bitget Classic, hedge mode             | yes; only the free part fills and the order reports success, but a limit holding the whole position is canceled           | [docs](https://www.bitget.com/docs/catalog/classic-contract-trade/classic-contract-trade)                                                         |
| Bitget Classic, one-way mode           | yes as recorded in `sdk-rs/venues/bitget/tests/close_locked.rs`; the docs say older reduce-only orders are canceled first | live and docs disagree                                                                                                                            |
| Bitunix, hedge mode                    | no; it fills whole and cancels them                                                                                       | live                                                                                                                                              |
| Bitunix, one-way mode                  | not for a plain reduce-only close; the SDK also sends `positionId` and `tradeSide`, which is not measured                 | live 2027-01-01, but not the request the SDK sends                                                                                                |
| Hyperliquid                            | no; it fills whole and cancels them (`reduceOnlyCanceled`)                                                                | live 2027-01-01                                                                                                                                   |
| OKX                                    | no; the better price wins, the others are cut or canceled                                                                 | [docs](https://www.okx.com/en-us/help/x-basic-order-types)                                                                                        |
| Bybit                                  | no; the order furthest from the market is cut or canceled                                                                 | [docs](https://www.bybit.com/en/help-center/article/Reduce-Only-Order)                                                                            |
| Binance, hedge mode                    | no; it fills whole and a limit for the full size expires, stop and take profit stay                                       | live 2027-01-01, Portfolio Margin USD-M                                                                                                           |
| Binance, one-way mode                  | yes; the close is refused with -4118, and the engine cancels the closing limits and sends it once more                    | live 2027-01-01, Portfolio Margin USD-M, with a limit, a stop and a take profit resting together; which of them causes it is not measured         |
| Paradex                                | no; resting ones larger than what is left are canceled                                                                    | [docs](https://docs.paradex.trade/trading/orders/order-instructions)                                                                              |
| KuCoin                                 | probably not; resting ones larger than what is left are canceled after the fill                                           | [docs](https://www.kucoin.com/support/4415374025497)                                                                                              |
| BloFin                                 | not clear; it may adjust the new order or a resting one                                                                   | [docs](https://docs.blofin.com/index.html), amend result 3                                                                                        |
| MEXC                                   | probably; positions report `frozenVol`                                                                                    | [docs](https://mexcdevelop.github.io/apidocs/contract_v1_en/) name the field, not the rule                                                        |
| Bitrue                                 | probably; positions report `pendingCloseVolume`                                                                           | [docs](https://www.bitrue.com/api_docs_includes_file/futures/index.html) name the field, not the rule                                             |
| Every other venue                      | not known                                                                                                                 | nothing found                                                                                                                                     |

The 2027-01-01 checks opened a small long (LTC, about $16), rested a reduce-only stop
and limit, then sent a reduce-only market order of the full size: once with a stop of a
quarter to two thirds and a limit of half to two thirds, once with both at the full
size. Every position went flat in one order and nothing stayed resting. In one-way mode
Bitget unified and Bitunix accept that close without naming an order: `orderId` is null,
on Bitunix `clientId` too, so the engine answers with the client ID it sent.
