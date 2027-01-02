# Backpack agent notes

Backpack's `/api/v1/depth` lists bids from the lowest price up, so the best bid is last (TEAL-1566). `apply_depth_seed`
sorts both sides itself: `Book` needs bids from high to low and never sorts. Keep test books in Backpack's real order.

Cancelling an unfilled Backpack limit bracket entry also cancels its linked TP/SL legs
(TEAL-180), as on OKX; a partly filled entry keeps them. Link and failure rules:
`sdk-rs/venues/backpack/README.md` "Entry-cancel TP/SL cascade".

Limit amends check Backpack's published price bounds before cancelling (TEAL-239).
The multiplier reference is median(best bid, best ask, last), not mark or index;
see `README.md` "Limit amends". Never invent bounds from absent catalogue fields.

An amend places the new total less all fills, read from the cancel's own reply; never the
whole total (TEAL-1160). See `README.md` "Amend size and put-back".

A market stop-loss moves by placing the new stop first and cancelling the old one only once
Backpack named the new order's ID (TEAL-1158); take profits and trigger-limits still cancel
first. See `README.md` "Moving a stop places the new one first".

Backpack declares `closing_orders_only_close` (TEAL-1409): it shrinks or expires a reduce-only order rather than let it turn
a position. `enforces_reduce_only` stays false, since attached legs are not proven.

Ask `has_account` whether an account's own reads load orders, positions and balance, never `options.key`: the registry
passes the signer as `identity` and no key. Only without an account are the lists marked loaded while empty (TEAL-1555).
