# Phemex agent notes

Candle HTTP 429 responses and reads refused during the existing retry-after
pause retain `rateLimited` and `retryAfterMs`, for credentialed and public-only
sources. The SDK candle caller logs those refusals as warnings and owns retry
backoff; it still receives a rejection rather than a successful empty history.

Kline `to` is exclusive: a candle opening exactly at `to` is left out (live 2026-12-29). Callers and the
candle cache count it as included, so `kline_window` asks for one second more. Without it, each page read
beside stored candles lost its newest candle, and no reload brought it back (TEAL-1389). Phemex also
refuses, with code 30000, a `to` past min(resolution, 5 min) ahead of its clock and a `from` below 1.

Phemex moves a plain limit's price with one native `/g-orders/replace`, which keeps the order id;
the command reports that id, so a DELEGATED receipt settles applied, not Unknown (TEAL-212). Its
private frame reports the replaced version as `ReplaceToCanceled`/Canceled before the same id
`ReAdded`: that row never ends the order (`OrderRow::replaced_out`). Taken as terminal, it hid live orders.
The replace ack is `PendingReplace` (accepted, not applied), so it moves no row: the symbol's
`/g-orders/activeList` census at 250 ms and 2 s after its last ack moves a listed amended row's price,
unless a frame or snapshot outran the read (an outrun census asks once more) or the listed row is older
than the order's last frame, which already proved its price. A census due while one is out
still owes its orders, and a read that can't prove its price (foreign rows, the 20-row cut, a lagging
row listed at another price, which it still writes, or an omitted row, even from a whole read) reads again
on a growing backoff, up to 4 such reads; after those, or on a symbol whose rows can't be read, the amend
is reported unconfirmed. An order that has ended (gone, Closed or Canceled) owes no census; a pending
cancel or update has not ended it, so a listed price it kept off the row is still owed. A census that moves a row holds that row's
version and moves its fill quantities with its price, so an older frame can neither put its
price back nor leave a fill unstored. Like any write, a row move makes a private snapshot already
pending merge-only, since its rows may predate the move. A census that shows the accepted price
settles the amend, so the confirming census no longer owes it, unless an ack followed that read. A resize or bracket edit, which inherits the row's price,
waits while an accepted price is still owed. Frame-fed, no census runs: the price is owed until
the source's frames show it or end the order. However reads fail or are outrun, an amend still
unproven 30 s after its ack is reported unconfirmed and stops holding edits, and a reconcile
entry opened only for its census stops reading. An amended order
the census does not list stays in view (TEAL-226 model).

A standalone stop's or take profit's trigger moves the same way, with `stopPxRp` (TEAL-1158, live
2026-12-24, DOGEUSDT hedged): the id, size (0, whole position, included) and an omitted trigger source are
kept, and no cancel leaves the position bare. Its accepted answer is a blank template (`orderID` "",
`UNSPECIFIED`, `Created`/`Init`), so only the census or the `Untriggered`/`Registered` frame proves the
trigger. A crossed trigger answers `11044` and changes nothing. A refused replace, limit or stop, also sends
a frame with the same id `Rejected`/`ReplaceRejected` and no `ordType`: it never ends the order. A resize, an
attached leg and a stop that has begun filling keep the older path.

An entry's attached `stopLossRp`/`takeProfitRp` is position-scoped, and Phemex documents no
per-order mode (TEAL-478). On mainnet (2026-12-09, DOGEUSDT hedged Long) a 150 entry with SL
0.044 made one `<account>_DOGEUSDT_1_SL` stop of qty 0 (whole position); a 150 add with SL
0.046 replaced it with one 0.046 stop for the whole 300. A resting entry's stop exists only on
fill. Do not treat a Phemex attached stop as covering only its own order.

Every `perp_market24h_pack_p` row carries last, mark and index, so the handler records all three as
observed (`observe_ticker_fields`) even when unchanged. Without it a flat but live mark aged past
`FRESH_TICKER_MS` and the protective-edit guard refused the edit as "the mark price reference is stale"
(TEALSTREET-NEXT-F6S).

Order history (`/api-data/g-futures/orders`) decodes rows as mainnet returns them, not as the docs
describe (2026-12-13, TEALSTREET-NEXT-DQK): no row carries `stopPxRp`, so a conditional's trigger is
checked only when present (plain orders may send `"0"`); qty may be 0, and a qty-0 conditional is a
whole-position close that reads reduce-only; a reduce-only conditional with `stopDirection: UNSPECIFIED`
(seen on refused rows) reads `conditional`; and a venue-initiated close (liquidation,
deleverage) has `ordType: UNSPECIFIED`, read as market. One row failing decode fails its whole page, and
ingestion re-asks the same window every hour, so a strict check against a field the venue never sends
loses the account's order history for good. Unknown values (other directions, statuses, peg types) still
fail closed.

**A multi-leg placement is paced to Phemex's minute limit (TEAL-1219).** Phemex has no batch
place call, so each leg is one `/g-orders/create`. Creates, cancels, `activeList` and
`accountPositions` share one budget of 500 requests a minute per user. Live (2026-12-26) it is a
fixed window that refills whole at the minute, not a rolling one, and a create past it answers HTTP
429 / `39995`. The browser proxy does not expose the `x-ratelimit-*` headers, so pace without them:
61 legs go at once, later ones 200 ms apart across all ladders (`order_limit`, `sdk-rs/README.md`
"Order spacing"), at most 361 a minute
beside the 2 s account poll. Where the header is readable and shows 100 or fewer left, legs go 3 s
apart until it refills. Do not read the account after each leg: two reads a leg is what spent the
budget (341 legs: 313 creates and 388 reads, then a 429 at 76 s). It is read after the last leg.
A leg due during a 429 pause waits for it. No leg starts that could not be answered 5 s before the
caller's deadline, counting any wait for its turn; the command then ends with every leg's own result,
the rest never sent. One order split into many lots is paced the same way but keeps the flat 120 s wait,
so about 536 lots fit; past that it ends "Placed N of M orders" (TEAL-1227).
The TS reference paces the same way (`LadderPace`).

A 429 on a leg stays Unknown and is never resent, but it is an answer: its symbol is read back when
the pause ends. An unanswered leg waits for its signed expiry plus 5 s, unless its clOrdID is already
in view, which makes that read due at once (`Reconcile::landed`). `activeList` returned 312 rows in
one answer, so its 20-row cut (`RESTING_LIST_MAX_ROWS`) is more careful than Phemex needs.

An error code outside the documented refusals (`listed` in `trade_response_inner`, and `REFUSALS`) stays
Unknown, but its number is kept as `venueCode`: the shown text replaces Phemex's, and without the code
nobody could tell which answer ended a ladder (TEALSTREET-NEXT-FGQ). 11031 and 11032, the account's
conditional and active order limits, are refusals. Their sentences are the app's
`exchange-conditional-order-limit` and `exchange-open-order-limit`, so change both together.

The 32-job trading cap refuses new writes before any position-mode read or mutation is admitted.
It returns `rateLimited` / `notSent` with `PHEMEX_TRADING_CAPACITY`. A chaser stops on this
placement refusal. Once a slot frees, a new explicit request can proceed.
If a repricing cancel hits the cap, the chaser stops and warns that the refused
orders may still be open. Each leg records its refusal as soon as it answers.
Cleanup waits for an in-flight Phemex cancel before checking which IDs to send.
After a capacity refusal, a sibling whose cancel answered is reported possibly open only if its
row has not ended within `ROW_CLOSE_WAIT_MS`: the answer outruns the frame that ends it.
A TWAP halt after capacity refusal keeps chaser cleanup responsible for sibling
orders. Chaser completion waits for shutdown's outstanding cancels and reports
the orders whose cancellation is still unconfirmed.
DELEGATED receipts preserve the classification on a proven whole-command refusal.
The Rust chaser's capacity handling links into the Phemex WASM family.

**A moved stop answers its command only once the move shows (TEAL-1158).** Phemex accepts the replace
with a blank template, then sends one order row under the same id: `Untriggered`/`Registered`,
`tradeType: Replace`, the new `stopPxRp`, and no ending row for the old version (live 2026-12-24, sized,
whole-position and take-profit stops). Repeating the same move is accepted again, not refused. So the
command waits (`Job::stop_move`) for that row, the order's end, or an open-order read asked for after the
answer; answering earlier would let a caller see the old trigger and send the move twice.

A refused private `user.auth` (id 999) keeps Phemex's numeric error code as `venueCode` and claims no
auth kind, so it stays an unclassified `error` (TEAL-806, TEALSTREET-NEXT-ETN). Phemex documents no auth
failure, and live (2026-12-16) `6012 invalid login token` answered a wrong key, a wrong secret AND an
expired or too-distant expiry, which is our clock or signer; `6001 invalid argument` is a malformed
request. Neither proves the user's key, so do not map 6012 to `authInvalid`. The socket decoder
ignores reply text fields, including null or structured `msg` values.
An IP-whitelisted key authenticated from an unlisted IP: WS auth does not enforce the whitelist.

**The first private order list is judged from the login, not the dial (TEAL-933).** It answers the
subscription sent right after the login, so only an order change after that makes it unsafe. It is
never trusted while a write is unfinished (`trading.settled()`): it may show either side of that write,
and taken as the truth it lost a stop being moved. An unsafe list keeps rows it left out and
`loaded.ordersStale` stays set. Skipped working orders and replacements without a successor row
also leave the list incomplete. A list taken as current holds only rows the snapshot itself maps:
a cached copy never survives it. A row with a finished status ends its order and legs even when its
order type is unreadable, in a snapshot or an incremental frame. A working row it cannot read leaves
the list incomplete on the live stream too, as in a snapshot.
A frame refused before its orders land still holds coverage while replacement evidence is pending.
Reconnect with backoff for a new account snapshot once trading is settled, except while the list
is stale only because unreadable working orders still rest: a new snapshot would list them again, so
the stream is kept until they end or read, then refreshed once; a 15-minute backstop also
refreshes it once in case their end is never delivered. Each such order is told once through
the engine's `orders.unreadable` notice and cleared by `orders.readable` (TEAL-935). It holds its
own symbol only (TEAL-992): a snapshot whose one gap is such orders is taken as current for every
other symbol. It names every working order, so a stored row it leaves out is gone on a held symbol
too; only the orders it names but can't read keep their last known rows. An order on a
market it does not know, or any other gap, holds the account.
A symbol's own read (`/g-orders/activeList`) gives up after three answers with such a row, but every later ask
of a page still reads once (TEAL-1605): only a complete read ends that page's hold on the symbol's orders, closes too.
Keep the stream open while a stop replacement still needs it for the cancel, or a moved stop for its row.
A refused replace (`ReplaceRejected`) is no replacement: it never waits for a successor row or marks the
live list stale. A snapshot showing only that row for a live order cannot cover it.

A stop with a limit price goes out as `StopLimit` (stop-loss) or `LimitIfTouched` (take-profit): fires
at `stopPxRp`, rests at `priceRp`. Phemex documents both on `/g-orders/create` (TEAL-1178).

An untriggered trigger order's `leavesQtyRq` is `0`, not its size; `OrderRow::orders` ignores it
until the order fires, so `remaining` comes from the order size.

`10002` (`OM_ORDER_NOT_FOUND`) on a cancel covers a fill and a cancel alike, whole reply or batch row. A plain
cancel then ends as the order's own row says (TEAL-1262, `src/gone_order.rs`): `orders/by-order-id`, one read at
a time, none while a 429 pause runs. An accepted cancel whose row says `Filled` is "already filled" with no read.
A leg attached to an entry follows one cancelled with a zero `cumQtyRq`; any fill arms it, so the leg stays Unknown. See
"A cancel that finds its order already gone" in `sdk-rs/README.md`.

**The balance is loaded only once USDT and USDC are both settled (TEAL-1133).** Each is its own
`accountPositions` read. A currency is listed in `currency_balances` from its first read or `accounts_p`
row; until both are settled, the account total and `loaded.balance` wait, because a USDC position judged on
an unread balance of 0 gets a stop far too tight. A position push alone reads no balance. Once read, a
currency keeps its last value through failed refreshes and reconnects. A currency never read is settled by:
- **Code 11097 (`TE_CANNOT_FIND_WALLET_OF_THIS_CURRENCY`):** no wallet, so it is read and left out. While a
  position in that currency is stored the answer is not believed. Phemex documents the code but not that this
  endpoint sends it for an account with no USDC wallet, and no capture shows what it does send. For
  `positionsStale` the answer lists its own currency only, like any other read.
- **Three misses in a row** (any other error, rate limit or 20 s deadline), once the other currency is read:
  it is listed as NaN, "no reading", never 0, and the total is the other currency's. NX's `balanceUnread`
  and the Rust Auto SL resident (`BalanceReads`, TEAL-1091) then hold back that currency's markets alone.
  Leaving the row out would not do: both read a missing dollar row as the account's total.
Each miss is still the `Phemex <currency> account read: …` warning and is retried with backoff. With neither
currency read, nothing loads and the startup watch names the missing balance after 60 s.
Deliberate difference from the TypeScript reference (`fetchPositionsAndBalance`): it waits for both reads,
but fills a failed currency it never read with zeros and still marks the balance loaded. Rust does not.
No replay tape reproduces it, so `harness/accepted-differences.json`, which pins observed tape values,
has no entry.

A documented refusal of an order (`nothing_placed`, `src/trading.rs`) settles it at once. Every other code leaves it
unknown, and an unknown order holds back new orders on that coin, closes too. 11084, a second whole-position stop, was
missing there, so each refused one held back the trader's close for seconds. Never add a duplicate-id,
routing or internal code: that order may exist.

Phemex declares `closing_stops_only_close` (TEAL-1409): every stop and take profit it sends carries
`closeOnTrigger=true`, which Phemex documents as implicitly reduce-only. Keep that parameter on every new stop shape.
Market and limit closes are not declared. Live check 2027-01-02, USDT perpetual, one-way and hedge: closing the position
removes its stops and take profits, and a new one is refused without a position (11059 one-way, 11011 hedge) or on the
side of the open one (11060, 11011). One for twice the position is accepted in one-way mode and closes only what is
open; hedge mode refuses it (11011), so the engine reads the position and cuts a stop before it goes out beside an
unconfirmed order.
