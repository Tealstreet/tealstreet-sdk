# Tickers by interest (TEAL-943)

A Bybit account streamed `tickers.<symbol>` for every listed market, whether or not
anything read them. `setTickerInterest` lets a host say what it reads.

| Call                                | Streams                                                         |
| ----------------------------------- | --------------------------------------------------------------- |
| never                               | Every ticker, as before (CLI, mobile, hosted)                   |
| `setTickerInterest(['BTCUSDT', …])` | Those, plus everything in the next table                        |
| `setTickerInterest([])`             | Only what is in the next table                                  |
| `setTickerInterest('all')`          | Every ticker. Use it while something listing all markets is open |

| Always streamed                                | Added by                        |
| ---------------------------------------------- | ------------------------------- |
| Open positions and live orders                 | The engine                      |
| Symbols with an open book, candles or trades   | The engine                      |
| Running chasers and TWAPs                      | `RustEngineExchange`            |
| The feed's busiest market, beside any other    | The engine, to keep the feed alive |

- **Call it on the page's exchange.** A worker mirror sends it on as `ui:state`
  `{ tickerInterest }`, and the worker keeps it for a recovered engine. Name every symbol
  read, including alerts, favourites, conversion pairs and anything a script reads.
- **A host sends changes at once.** The engine keeps a released ticker for 30 s, so a list
  opened and closed quickly moves no subscription.
- **Opening a list prices it from one REST read** while hundreds of subscribes are paced
  out. A row the stream has already delivered keeps its streamed price.
- **An undeclared symbol is not frozen.** Its row is read over REST every 30 s. That is a
  display price: it never counts as a fresh reference for a protective order.
- **Bybit linear, inverse and spot** read this: they declare `helpers.tickerInterest` in
  `construction-rules.json`, and only their builds decode the command. Venues that honour
  `setTickerSymbols` (Kraken, MEXC, WEEX, BingX spot) get the same set there, where an empty
  set still means every ticker. Every other venue ignores it, and so does HyroTrader.
- **Options** keep their own interest (`option-tickers.md`). Naming a ticker interest never
  drops an option the host has active or in a chain view. An option named only in the ticker
  interest streams until the next call leaves it out.
- **Hosted and shared-feed accounts** are not narrowed: a hosted client sending the command
  is told it is unsupported, because one engine serves several clients.
