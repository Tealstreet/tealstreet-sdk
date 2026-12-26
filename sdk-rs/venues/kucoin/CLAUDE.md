# KuCoin agent notes

KuCoin Classic Futures has no order modify. A limit amend, including a bracketed entry,
reads the contract's live `buyLimit`/`sellLimit` before its cancel and refuses `NotSent` past
it or when it cannot be read. The edge moves with mark, so a refusal after the cancel still says
the order was cancelled (TEAL-242). See `sdk-rs/venues/kucoin/README.md` "Futures limit amends".

KuCoin accepts a reduce-only market order larger than the position, then cancels it unfilled with
no reason. The private order event is the only signal, so the engine reports it from there, matched
by client order ID (TEAL-1092). See the README's "Reduce-only market closes larger than the position".
