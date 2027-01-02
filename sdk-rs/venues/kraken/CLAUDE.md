# Kraken venue notes

Spot auth refusals retain their typed `VenueError` through `auth.rejected`,
startup failure and `request.failed`. Permission refusals remain `authPermission`;
invalid keys or exhausted signature refusals retain `authInvalid`.
Definitive read refusals use the native auth codes ahead of HTTP classification;
invalid keys or signatures take precedence over permission denial in mixed replies.
Native invalid-nonce read refusals also retain `authInvalid` ahead of HTTP status;
nonce errors alone do not authorize terminal credential rejection or a resend.
Terminal write credential refusals retain `authInvalid` in auth/startup diagnostics;
the command's own classified error and outcome remain unchanged.

Permission guidance names only the closed private read path and its documented
Kraken permission: Balance needs `Funds permissions - Query`, OpenOrders needs
`Orders and trades - Query open orders & trades`, and GetWebSocketsToken needs
`WebSocket interface - On`. The original native error text and event codes remain
available to NX diagnostic consumers. Retry, deactivation and write policies stay
independent of this diagnostic context. See the venue README for source links.

A reconciliation read Kraken refuses with `cancelOnly` (HTTP 409, the venue pausing new orders) is
`venueUnavailable`, reads "Kraken is in cancel-only mode; new orders are paused" and keeps its venue
code; the 5 s poll and heal backoff recover once Kraken leaves it (TEALSTREET-NEXT-F9W). A status that
already decides another kind (401, 403, 408, 429) keeps it and the generic wording; a 5xx is
`venueUnavailable` anyway, so it reads as cancel-only too.

A write refused for cancel-only mode (native `cancelOnly` error, or a `marketIsCancelOnly`
send/edit status) is a definite `Rejected` refusal reading "Kraken is in cancel-only mode;
new orders are paused", never Unknown. Only these two documented refusals are mapped.

Kraken Spot counts orders per pair and drains the count: 60 at 1/s (Starter), 125 at 2.34/s, 180 at
3.75/s. The API does not say which tier an account has, so `order_limit` uses the lowest (TEAL-1219).
Spot has up to four jobs under way (`engine/src/beside.rs`, TEAL-1372); a long placement goes on only when
no other job waits. A nonce refusal is signed again once, except for an opening. A symbol cancel also names the last long placement's ids, whose rows may not have streamed,
and goes on past `EOrder:Unknown order`.

`editStatus.orderId` is nullable in Kraken's docs. An edit answered with a documented refusal status
and no order id is `Rejected` with that status; success, an undocumented status, a status that cancels
the resting order (`postWouldExecute`, `iocWouldNotExecute`) or another order's id stays Unknown (TEAL-1062).

Kraken names the index trigger differently by direction: `sendorder` takes `index`, order rows answer
`spot`. Both are `IndexPrice`; `mark` and `last` are the same each way.

Futures sends several commands at a time where `engine/src/beside.rs` allows it (TEAL-1372): every answer is matched
by `request.command`, never by "the active job". Futures requests are signed without a nonce, so their order is free.

Futures book sizes are Kraken's plain contracts, never multiplied by `contractSize` (TEAL-1400). Every contract
listed on 2026-12-30 had size 1, so the old scaling changed nothing then.
