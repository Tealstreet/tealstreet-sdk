# Binance agent notes

Binance USD-M/COIN-M limit amends are one native modify, so a refused move leaves the
order resting; PM, Spot, Options and every stop keep cancel-replace. A PM or Spot limit
whose replacement would break PERCENT_PRICE is refused before its cancel. A post-only (GTX)
modify reads the live book first and is refused NotSent if the new price would execute,
because Binance would cancel the order rather than move it. Answer mapping,
the band check and the modify-count limit: `sdk-rs/venues/binance/README.md` "Limit amends" (TEAL-30).

Cancelling an unfilled single-lot Binance USD-M, COIN-M or PM bracket entry also cancels
its linked algo TP/SL (TEAL-178); a partly filled entry keeps them. Every fill source
feeds one bounded intake before its own checks, kept across commands by Binance ID;
history pages decode row by row. A client-ID-less fill is kept only for an order a held
row or running cascade shows may be a linked entry, and a report let go leaves doubt
for that held order alone, never a floor. Only a report with the
entry's Binance ID is its fill; a client-ID-only match, an unreadable or contradictory
figure or a dropped stream is doubt. Either outranks a zero-fill read.
REST-only engines have no stream to drop.
Link and failure rules: `sdk-rs/venues/binance/README.md` "Entry-cancel TP/SL cascade".
USD-M cascade cancels use the algo endpoint; its `-2011`/`-2013` settles the leg
(TEALSTREET-NEXT-ENQ). Native leg refusals and ambiguous 2xx replies retain their
journal outcomes and warnings while independent remaining legs continue. Unknown
is never resent; the engine-owned independent plan also continues bounded sibling
cleanup after transport/503 Unknown, retaining per-leg deadline warnings (TEAL-362).

A refused Spot user-data subscription names Binance's code and message, with any
`request ip` suffix cut (TEALSTREET-NEXT-EFC). A -1021 reads `/api/v3/time` once per socket
and resubscribes on that socket; a second -1021 or an unreadable time retires it. Other
refusals, such as -2015, retire straight away as before.

Every Spot ticker connection also carries `btcusdt@ticker` (one of its 1,024 streams), and the
engine's data-silence limit watches only that stream: BTC sends about once a second, while a
quiet market sends nothing for minutes. Without it a connection that answers probes but sends
no prices was never replaced (TEAL-1312). Do not watch the other tickers, or a connection of
quiet markets is redialled over and over. A borrowed copy never writes BTC's price, and probe
replies are `Control::Unwatched`.

Portfolio Margin declares `closing_orders_only_close` (TEAL-1409), proven live in both position modes: a reduce-only order
without a position is refused or, once triggered, rejected, and a larger one fills only the position. USD-M and COIN-M were
not checked and stay `false`. The variant tells them apart. In one-way mode a market close beside a full-size resting
reduce-only limit is refused with -4118.
