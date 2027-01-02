# WOO X socket liveness

Private sockets use `safe_cex_engine::socket::Supervisor` with a ten-second
connection deadline and a separate ten-second authentication deadline. Native
heartbeats run every 6 seconds; 20 seconds without traffic closes the socket.
Pongs do not extend authentication. Rejected login closes and retires the socket
before scheduling capped exponential backoff with jitter. Stable authenticated
traffic resets backoff; merely opening a socket does not.

The existing public socket policy remains separate. Deterministic lifecycle
regressions are in `tests/socket_liveness.rs`; private replay tapes provide
scripted evidence, not live account connectivity evidence.

Ordinary orders and sized stops round the requested amount to the market step
before splitting into balanced native lots, matching the TS reference. An amount
of `1.0005` at step `0.001` becomes `1.001`; a native maximum of `0.3` produces
`[0.251, 0.25, 0.25, 0.25]`.

Multi-write placements keep an indexed reporting journal for every planned lot.
An uncertain lot retains accepted native IDs, marks the untouched suffix as
unsent, and reports `We couldn’t confirm this change. Check your open orders before trying again.` in the failure
and one command diagnostic, together with one `order.outcome_unknown` event.
The command stops after that lot without retrying or sending the suffix.
A whole-position pair's proven cancellation records its cancel effect and target
parent ID in the journal before any replacement outcome (see below).

## Stop-entry brackets (AGT-115)

Legs are placed as a separate positional TP/SL only after a limit/market entry. Stop,
take-profit (sized or whole-position) and trailing entries used to drop them;
`validate_places` now refuses the whole command before any request with the engine's shared `stop_entry_legs_refusal` copy.

## Entry-cancel TP/SL cascade (TEAL-182)

WOO keeps an entry's TP/SL as one separate `POSITIONAL_TP_SL` algo, so cancelling
only the entry used to leave it live (live control on the team key, TEAL-182).
Under TEAL-19 option c, cancelling an entry that has not filled at all also
cancels that algo; a partly filled entry keeps it. The design follows OKX's
(`../okx/README.md`, "Entry-cancel TP/SL cascade") and BingX's.

**The link.** WOO client IDs are integers. A single-lot bracket draws a random
15-digit stem starting with 8; the entry's `client_order_id` is the stem plus `1`
and the algo's `clientOrderId` the stem plus `2` (the highest, 8999999999999992,
stays below 2^53 − 1). Caller client IDs from 8000000000000000 to
8999999999999999 are refused before any write, and nothing else in the SDK mints
WOO client IDs. This client also remembers the links it placed, by native entry
ID, until the entry's row turns terminal, so a row that arrives without its
client ID still cascades. Ingestion marks every ordinary row that carried
`client_order_id` (null or 0 for a plain order); an entry never seen with the
field, or with a reserved ID that isn't an entry link, is read back after its
cancel, and WOO's row names its link or proves it
plain (null, 0 or a caller ID outside the range); a read-back that omits the
field warns.

**The cascade.** Only `CancelOrders` cascades; cancel-all already covers algos.
For a linked entry with no fill in the store, the entry's cancel is followed, in
the same command, by:

1. `GET /v1/order/{id}`: the entry must be `CANCELLED` with `executed` 0, with its
   own order ID, symbol and exact linked client ID. A fill above 0 ends the
   cascade and the algo stays. An entry still pending cancel is re-read twice,
   300 ms apart.
2. `GET /v3/positions`: WOO's positional TP/SL closes the whole position, and WOO
   allows only one per side and symbol, so one placed while a position was open
   protects that position too (ruling 6(b)). Any open position on the entry's
   symbol keeps the algo, and the command says it was kept. In hedge mode only
   a row whose `positionSide` and holding sign both name the other leg is let
   through. A failed or lost read, or a row without its symbol, keeps it too.
3. `GET /v3/algo/orders?symbol&algoType=POSITIONAL_TP_SL&status=INCOMPLETE`:
   exactly one row must carry the linked client ID. It is cancelled
   (`DELETE /v3/algo/order/{root}`) only if it is `NEW`, on the entry's symbol,
   reduce-only, on the closing side and the entry's position side, and every
   child is a reduce-only `CLOSE_POSITION` `STOP_LOSS`/`TAKE_PROFIT` on that side
   under the same root. An algo this command already cancels is not cancelled
   again. WOO's by-client-ID algo read answers 500, so the list is used. A
   nested `success: false` on the cancel is a refusal, as for any WOO mutation,
and a nested result that doesn't parse leaves the algo named as possibly open.

Nothing is left open silently. Each of these ends the command naming the entry
or algo that "may still be open": an entry not proven cancelled unfilled, a
read-back with another link or an unreadable fill, no linked algo or more than
one, an algo row failing the checks, a refused or lost algo cancel, and a lost
read (which keeps an Unknown outcome). A cancel that fails before its cascade
runs names that entry's TP/SL too when its link is already known (an entry
still to be read back has only the cancel's own failure), and past about 3.5 KB of detail the entries
are listed with "and N more". When a lost read or an unproven algo cancel makes
the outcome Unknown, its `order.outcome_unknown` event names that cascade
call's request (and the algo cancel's HTTP status), not the entry cancel, which
succeeded (TEAL-200).

Entries placed before this change, split entries (TEAL-185) and entries whose
algo was replaced by a later standalone stop (the replacement has no link) keep
today's behaviour or end with the warning.

**Residual.** As on OKX and BingX, a plain order whose caller ID was crafted in
the link range before this change reads as linked; only a matching reduce-only
positional algo carrying the exact linked leg ID would be cancelled. Between the
position read and the algo cancel, a position opened elsewhere could be left
unprotected. An entry cancelled by anything but this SDK (during the live check
a BTC entry on the shared team key was cancelled from outside the test, cause
unknown) leaves its algo open, and WOO then refuses the next bracket's TP/SL on
that side (-1012).

**Live check (team key, 2026-12-01).** A control on master left the algo open.
With this change, a DOGE bracket placed by one process and cancelled from a
fresh one removed the algo, confirmed by independent REST reads. With a 0.0001
BTC position open, cancelling an entry kept the positional algo and the command
said why. The account was left flat.

## Changing one leg of a whole-position pair

WOO keeps a side's whole-position stop and take profit in one `POSITIONAL_TP_SL` algo,
refuses a second one, and cancels both legs together. A lone leg's algo already lists the other
leg, inactive: its own ID, `isActivated: false`, no `triggerPrice`. It is not an order, so
snapshots and the stream leave it out without a skipped-row warning. So (`src/trading/swap.rs`):

- **A leg joins a lone one:** `GET /v3/algo/order/{root}` gives the inactive leg's ID, one
  `PUT /v3/algo/order/{root}` sets its `triggerPrice` and `triggerPriceType` (without the type WOO
  uses the last price), and fresh reads must show it beside the other. Nothing is cancelled.
  - Edit refused: the other leg is still in place, the message says so, nothing else is sent.
  - Edit unknown: settled by reading, never resent, never cancelled.
  - The leg never shows: `Unknown`, and the message says whether the other leg was still seen.
  - The first read shows no such leg: refused `NotSent`, never replaced by cancelling.
- **A resting leg moves, same trigger source:** the same edit, without the reads.
- **One leg of a pair is cancelled:** `PUT /v3/algo/order/{root}` with that child's `isActivated: false`,
  then a read must show it off (TEAL-1545). The other leg never leaves WOO and keeps its ID and price.
  - Edit refused: nothing changed, and nothing else is sent.
  - Edit unknown: settled by reading, never resent. Still on after the last read: `Unknown`.
  - Both legs off: WOO keeps the empty algo (two cancels at the same moment), so the root is cancelled.
  - `-1005` with `errorCode` 317123: the other leg is off already, and WOO refuses to switch off the last
    one. One read has to show that before the root is cancelled; otherwise the refusal stands and nothing is
    sent. If the cancelled root shows a leg switched on again, that leg is placed again.
  - The algo ended meanwhile, by another device or by WOO: the other leg went with it. The error says so, and
    nothing is placed, since both may have been cancelled on purpose.
- **Cancel and place again** only where no edit is known to do it: a resting leg changes its trigger
  source (untried live). The algo is
  cancelled, `GET /v3/algo/order/{root}` must say `CANCELLED` with nothing triggered, then the
  wanted legs are placed. Legs are taken from that read, not from our rows. `CANCEL_SENT` and a
  missing row prove nothing. Reads go up to 8, 250 ms apart, here and above.
  - Placement refused: the old legs go back once and are read back (`protection: restored`). If
    that is refused too, the message says there is no stop (`unprotected`).
  - Unknown answer (WOO's general `-1000`, `-1011` and `-1012` included): never resent. The
    message says the stop was cancelled and its replacement isn't confirmed.
  - Cancellation not proven: nothing is placed, and the message says the position may be
    unprotected. Stop triggered meanwhile: nothing is placed or put back.

Legs put back after a cancel have a new root and new IDs, and no link to an entry: a reused
client ID might be refused, which would cost the stop. An entry's cancel then warns that its TP/SL
may still be open. Auto SL reads such a stop as the trader's, so a trader's stop stays theirs; one
of Auto SL's own keeps protecting, but Auto SL no longer moves it after a refusal or a cancel. An
edit keeps every ID.

**Evidence (live, 2026-12-27, a linear perp at minimum size;** `tests/fixtures/whole-position-edit.json`**).**
Adding a take profit to a lone stop, and a stop to a lone take profit, answered `EDIT_SENT`; a read
about 200 ms later showed both with the first unchanged. The added take profit filled, closed the
position, and the stop went to `CANCELLED`. Refused: a child without its ID (`-1005`, 317134), a
second whole-position order (`-1012`, 90000, classified as a proven refusal only with its message),
a take profit already past the mark (`-1103`, 317078). After a cancel the first read already said
`CANCELLED`. A whole-position stop is accepted while flat, so no refusal (302138 included) is read
as "no position" here. Putting legs back after a refusal has not been tried live.

**Evidence (live, 2027-01-02, one-way mode, a linear perp at small size).** Each leg switched off answered
`EDIT_SENT`, and the next read showed it with `isActivated: false` and no price, the other leg unchanged.
Switched on again with a new price, it worked as before. Two edits at the same moment switched both off and
left the algo `NEW` with no leg on. A sized stop is accepted beside a pair; WOO lists it without
`isActivated`, which does not mean off. Hedge mode was not tried.

## Trailing-stop amends (TEAL-249)

A trailing stop is edited in place with `PUT /v3/algo/order/{id}`, never cancelled
and placed again: under the old cancel-then-place, a refused replacement left the
position without its stop. The body carries `callbackValue` (on a price move) and
`quantity`, which stays the whole closing-side position as legacy's replacement did.

**Live check (team key, PERP_BTC_USDT, 2026-12-03).** An edit answers
`{"status":"EDIT_SENT"}` and keeps the algo id; callback and quantity edits apply in
a second. The high-water mark (`extremePrice`) survives the edit, so the new callback
is measured from it, `extreme - price` for a sell, rather than from last as a fresh
placement is: measured from last, widening a stop after a pullback could put it
past the market. A price edit first reads the stop (`GET /v3/algo/order/{id}`) and
measures from the `extremePrice` WOO reports then, never from a stored mark: WOO is
not shown to push a row on every advance, so a stored mark can be stale. A read that
fails, omits the mark or no longer shows a working trailing stop refuses `NotSent`,
as does a mark behind the market (a sell's below its trigger reference, a buy's
above it), which would put the trigger past the market; the user is told to cancel
and re-place. WOO can still move the mark in the milliseconds between the read and
the edit; that window is an accepted residual. A price on the wrong side of the
mark is refused `NotSent` too, and so is a trigger at or through the market. That
check uses the trigger WOO will apply, the mark less the tick-rounded callback, so
rounding can't move a trigger that cleared the market onto it.
Every refusal answered 400 synchronously and left the stop working unchanged: a
value out of range or off the tick (`-1000`, `errorCode` 317065/317074, classified
`Rejected` only in that exact shape) and switching between value and rate (`-1005`).
Only `EDIT_SENT` proves the edit: a bare success or any other status, like any other
unclear answer, stays Unknown and the edit is never resent.

## Unknown-outcome telemetry

Unknown-outcome telemetry uses the optional static engine hook and a common
closed projection for WOO's existing venue-decoded failures. The legacy request
driver is unchanged. Fields match NX #9262: `command` is a bounded `woo.<id>`
label, `request` is the decimal internal request ID, `outcome` is `unknown`,
`placedOrderIds` contains at most 16 numeric IDs (1–32 digits), and
`unknownIndices` contains at most 16 indices in 0–65535. `status` is omitted
unless it is an integer HTTP status in 100–599. Lists also fit the engine's
field byte cap, so logging cannot truncate them into an invalid NX value.
The projection never copies URLs, endpoints, queries, signed bodies or native
error messages. Native independent leg failures emit only at command completion.
Multi-lot placements keep the split journal's existing `order.outcome_unknown`
event instead of this projection, so each command still emits once.
