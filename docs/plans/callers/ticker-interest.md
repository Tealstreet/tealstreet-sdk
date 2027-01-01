# Tickers by interest (TEAL-943)

A Bybit or Bitget account streamed a ticker for every listed market, whether or not
anything read them. `setTickerInterest` lets a host say what it reads.

| Call                                | Streams                                                         |
| ----------------------------------- | --------------------------------------------------------------- |
| never                               | Every ticker, as before (CLI, mobile, hosted)                   |
| `setTickerInterest(['BTCUSDT', …])` | Those, plus everything in the next table                        |
| `setTickerInterest([])`             | Only what is in the next table                                  |
| `setTickerInterest('all', visible)` | Bybit: every ticker. Bitget: `visible`, the rest read every 2 s |

| Always streamed                              | Added by                           |
| -------------------------------------------- | ---------------------------------- |
| Open positions and live orders               | The engine                         |
| Symbols with an open book, candles or trades | The engine                         |
| Running chasers and TWAPs                    | `RustEngineExchange`               |
| The feed's busiest market (Bybit)            | The engine, to keep the feed alive |

- **Call it on the page's exchange.** A worker mirror sends it on as `ui:state`
  `{ tickerInterest, visibleTickers }`, and the worker keeps it for a recovered engine. Name
  every symbol read, including alerts, favourites, conversion pairs and anything a script reads.
- **It returns whether the venue follows it.** `false` means every ticker streams as before, so a
  host has nothing to keep naming.
- **A host sends changes at once.** A newly named ticker is subscribed straight away, and a
  released one is kept for 30 s, so naming it again within that time moves nothing. Bitget
  sends changes at most every 3 s and within an hourly allowance per connection: a symbol
  that has to wait shows its 5 s price and counts as old, except one the account holds or
  has an order in, which has its own share.
- **Say `'all'` only while something lists every market**, and pass as `visible` the rows on
  screen plus every symbol you would name without the list. Bybit ignores `visible`. Bitget
  sends about 9 full rows a second for each symbol, 0.32 MB a minute, so all 922 USDT markets
  would be 300 MB a minute: it streams `visible` and reads the other rows together every 2 s.
  Name rows once scrolling settles; each one streams for 30 s after it leaves the list.
- **On Bybit, naming `'all'` prices the list from one REST read** while hundreds of subscribes are
  paced out. A row the stream has already delivered keeps its streamed price. Naming symbols
  makes no such read: each is priced by its own stream's first message.
- **An undeclared symbol is not frozen.** Its row is read over REST every 30 s on Bybit and
  every 5 s on Bitget. That is a display price: it never counts as a fresh reference for a
  protective order. Bitget reads nothing for a public engine that names no symbol at all.
- **Only Bybit linear, inverse and spot, and Bitget USDT, USDC and coin-margined futures (classic
  and unified accounts) read this**: they declare `helpers.tickerInterest`
  in `construction-rules.json`, and only their builds decode the command. Every other venue,
  HyroTrader included, streams exactly what it did before whatever is named, `'all'`
  included. Kraken, MEXC, WEEX and BingX spot still follow `setActiveTickerSymbols` alone:
  they have neither the 30 s read nor the price read below, so a narrower set would let an
  order be priced from an old row.
- **An order reads an old price again before using it.** Once an interest was named, a conditional
  order on Bybit, a trailing stop on Bitget, an `exec` command, a chaser and a TWAP limit slice
  read a price nothing streams before using it. An `exec wait` on a price does too, and the symbol then streams for 30 s
  at a time. If the read fails the order is refused as not sent, with the reason, and a
  chaser's resting order stays where it is, though its length limit still ends it on the
  last known price. A wait whose price arrives after its timeout sends nothing, and one
  already met by something else reads no price. A read does not break a `for=` hold; a
  condition seen false meanwhile does. A TWAP slice stays scheduled during its read,
  so a pause, stop or restore treats it as unsent; after a resume it is priced again.
- **A page engine agrees with its worker on what is live.** The worker's frames name the symbols it
  streams. On the page a streamed row is live however quiet its market is, and every other row
  is old from the moment it arrives, so an order placed there reads the price again first.
- **Before a host sizes or prices anything itself, it asks.** `isTickerStale(symbol)` says whether
  the stored price may be old, and `await fetchTicker(symbol)` returns a current one: the stored row
  while it streams, else one read from the venue, which works when Bitget's hourly allowance is
  spent. It rejects when the price could not be read, so show that and do not fall back to the row.
  Both answer from the store where every ticker streams, DELEGATED accounts included, so no venue
  check is needed.
- **One worker can serve several pages.** Each page's list is kept apart and the worker streams what
  any of them reads. Disposing a page's exchange releases its list.
  A page that names nothing gets old rows too once another page on its worker named some, so
  `isTickerStale` asks the engine, never the page's own list. A SharedWorker is not told that a tab
  closed, so a page that ends without disposing leaves its list there until the worker stops. That
  only streams more than needed.
- **Options** are not named here. They stream for `setActiveTickerSymbols` and
  `setOptionInterest`, as before (`option-tickers.md`).
- **Hosts that name nothing keep every ticker.** The CLI, exchange-mcp and the hosted server
  price orders and algos straight from the stored tickers, so a narrower default there could
  price one from an old row. Mobile runs no engine of its own (DELEGATED).
- **Two public engines name an empty interest themselves**, since they only answer candle or
  book reads: the page's candle source (`fetchPageCandles`), which used to stream every ticker
  a second time beside the account's own engine, and the CLI's order-book recorder.
- **Hosted and shared-feed accounts** are not narrowed: a hosted client sending the command
  is told it is unsupported, because one engine serves several clients. That covers only the
  server's engine. A COSIGNED account also runs an engine in the page, which does narrow, so
  a host must not name an interest there.

## Counting deliveries: `setTickerReceipts` (TEAL-750)

A quiet market and a dead feed leave the same row in the store. A price trigger must tell
them apart, and must not act on a mid or mark shown where a trade price is missing.
`exchange.setTickerReceipts(symbols)` asks for every delivery of those tickers, equal prices
included; `store.subscribeTickerReceipts(listener)` hears them after their frame is
published, without waking `store.subscribe`. `setTickerReceipts([])` stops it. Never called,
nothing changes on the wire.

| Field          | Meaning                                                                                      |
| -------------- | -------------------------------------------------------------------------------------------- |
| `last`         | The row's last price in that frame                                                           |
| `lastIsTrade`  | `last` is a trade print                                                                      |
| `lastReported` | `last` was in the delivery and is current; false when only other fields came and it was kept |

- **A receipt says the venue sent something for that symbol.** After a reconnect wait for one
  with `lastReported` before trusting the price. Some venues report an unchanged last
  without saying so; there `lastReported` waits for the next price change.
- **No receipt is not proof the feed is dead.** Some venues send nothing while nothing
  changes, so a host also reads the public socket's health.
- **`lastIsTrade` is false** where the venue fills `last` with something else, said through
  `Venue::last_is_trade`. After a reconnect the last four start over, so an older print never counts:
  - Derive: always, its last is the mark.
  - Hyperliquid: the mid until an open book or candle stream prints. The first message of each
    subscription replays old prints, so it never counts; the next one does.
  - GRVT: the mark until the first trade.
  - Kraken futures: while the only last known came from the REST read and equals the mark.
  - Polymarket: the midpoint until a trade event, and again if a later midpoint read replaces it.
- **Not counted:** a snapshot, a replaced ticker table, the 30 s display read above, and the
  one-symbol price read an algo or trigger asks for (Bybit, Bitget).
- **A frame whose ticker sections were refused delivers no receipts**: its rows kept older prices.
- The symbols keep streaming whatever `setTickerInterest` and `setActiveTickerSymbols` name.
- **Hosted accounts and shared public feeds have none yet.** The shared server refuses the
  command. An engine on a shared, disabled or frame-fed public feed (the COSIGNED page engine
  too) answers with an `engine-event` of code `ticker_receipts.unsupported` each time symbols are
  named: treat every rule as not running. A symbol that never gets a receipt has no usable price.
- The wire section is `TICKER_RECEIPTS` (38), `[ticker row, flags]` u32 pairs. A page mirror
  sends the list on as `ui:state` `{ tickerReceipts }` and the worker keeps it for a recovered
  engine.
