# Tickers by interest (TEAL-943)

A Bybit account streamed `tickers.<symbol>` for every listed market, whether or not
anything read them. `setTickerInterest` lets a host say what it reads.

| Call                                | Streams                                                          |
| ----------------------------------- | ---------------------------------------------------------------- |
| never                               | Every ticker, as before (CLI, mobile, hosted)                    |
| `setTickerInterest(['BTCUSDT', …])` | Those, plus everything in the next table                         |
| `setTickerInterest([])`             | Only what is in the next table                                   |
| `setTickerInterest('all')`          | Every ticker. Use it while something listing all markets is open |

| Always streamed                              | Added by                           |
| -------------------------------------------- | ---------------------------------- |
| Open positions and live orders               | The engine                         |
| Symbols with an open book, candles or trades | The engine                         |
| Running chasers and TWAPs                    | `RustEngineExchange`               |
| The feed's busiest market, beside any other  | The engine, to keep the feed alive |

- **Call it on the page's exchange.** A worker mirror sends it on as `ui:state`
  `{ tickerInterest }`, and the worker keeps it for a recovered engine. Name every symbol
  read, including alerts, favourites, conversion pairs and anything a script reads.
- **A host sends changes at once.** A newly named ticker is subscribed straight away, and a
  released one is kept for 30 s, so naming it again within that time moves nothing.
- **Naming `'all'` prices the list from one REST read** while hundreds of subscribes are
  paced out. A row the stream has already delivered keeps its streamed price. Naming symbols
  makes no such read: each is priced by its own stream's first message.
- **An undeclared symbol is not frozen.** Its row is read over REST every 30 s. That is a
  display price: it never counts as a fresh reference for a protective order.
- **Only Bybit linear, inverse and spot read this**: they declare `helpers.tickerInterest`
  in `construction-rules.json`, and only their builds decode the command. Every other venue,
  HyroTrader included, streams exactly what it did before whatever is named, `'all'`
  included. Kraken, MEXC, WEEX and BingX spot still follow `setActiveTickerSymbols` alone:
  they have neither the 30 s read nor the price read below, so a narrower set would let an
  order be priced from an old row.
- **An order reads an old price again before using it.** Once an interest was named, a conditional
  order, an `exec` command, a chaser and a TWAP limit slice read a price nothing streams
  before using it. An `exec wait` on a price does too, and the symbol then streams for 30 s
  at a time. If the read fails the order is refused as not sent, with the reason, and a
  chaser's resting order stays where it is, though its length limit still ends it on the
  last known price. A wait whose price arrives after its timeout sends nothing, and one
  already met by something else reads no price. A read does not break a `for=` hold; a
  condition seen false meanwhile does. A TWAP slice stays scheduled during its read,
  so a pause, stop or restore treats it as unsent; after a resume it is priced again.
  One exception: a page engine fed by a worker counts the rows of a worker refresh, or of the
  full table sent after a frame gap, as just seen. For 5 s a conditional order there can use
  a row the worker itself had not heard lately.
- **Options** are not named here. They stream for `setActiveTickerSymbols` and
  `setOptionInterest`, as before (`option-tickers.md`).
- **Hosted and shared-feed accounts** are not narrowed: a hosted client sending the command
  is told it is unsupported, because one engine serves several clients. That covers only the
  server's engine. A COSIGNED account also runs an engine in the page, which does narrow, so
  a host must not name an interest there.
