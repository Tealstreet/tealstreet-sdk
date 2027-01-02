# Backpack perpetuals

The sans-I/O venue engine runs visible PERP markets on Backpack. The SDK selects
it with `engine: 'rust'`. REST and private websocket authentication use an
Ed25519 seed encoded as base64. REST receive windows default to 60,000 ms and
clamp to Backpack's maximum; subscription signatures use 5,000 ms.

SDK/registry construction consumes keys and seeds into the owned provider and
passes only opaque signing refs to the venue, including for account startup and
private WS. Hosted RemoteSigner uses the device's Ed25519 capture codec; private
PayloadSigner remains unsupported. This activation is held for Sam's approval:
see `docs/plans/callers/backpack-hosted-signing.md` at the repository root.
Direct raw-options construction retains its existing compatibility path.

Caller client IDs are canonical decimal strings from `1` through `4294967295`,
except the bracket-link range `4110417920`–`4127195135` (below). They are sent as
JSON uint32 numbers. Preflight rejects unsupported shapes and
invalid IDs before any write. Amend cancels and replaces, preserving trigger
source and execution limit, and never reuses the original caller ID. A lost
write response is not retried. Post-only and time-in-force flags survive
reconciliation, amend and trigger repair. Attached protective stops remain market
orders, including after a gap.

Split dispatch follows the legacy TypeScript adapter in
`packages/safe-cex/src/__tests__/reference/backpack/backpack.exchange.ts`.
Legacy placements round without rechecking wire quantity bounds or native
maximum prices. Limit amends check published price bounds before cancelling. Independent rows, pairs, cancel batches and protective children continue
after a proven refusal; Unknown stops the remaining writes. A failed entry skips
its own protective children.
These inherited partial-placement cases remain known issues for Sam.

## Imported native attachments

The [private order stream](https://docs.backpack.exchange/#tag/Streams/Private/Order-update)
uses `a/b` for attached TP/SL triggers, `d/g` for their price sources, `j/k` for
execution limits and `I` for a related order ID. REST uses
`takeProfitTriggerPrice`/`stopLossTriggerPrice`, `takeProfitTriggerBy`/`stopLossTriggerBy`,
`takeProfitLimitPrice`/`stopLossLimitPrice` and `relatedOrderId`.
Both decoders admit these fields and expose attached trigger prices and sources.

Cancel-replace and automatic trigger repair cannot recreate these native linked
contracts faithfully. An observed attachment or related ID fences amendments
before cancellation with a visible `NotSent` refusal, leaving the native order
open for editing on Backpack. Later REST or stream omissions do not clear that
fence during the session. SDK-created standalone limit brackets keep their
existing client-ID linkage and amend behavior.

## Moved stops keep their trigger source (TEAL-1158)

Moving a stop-loss or take-profit (price, size or both) re-places it with the
`triggerBy` it rested on, read from REST `triggerBy` or stream `B`. Backpack's
[order API](https://docs.backpack.exchange/#tag/Order) lists `MarkPrice`,
`LastPrice` and `IndexPrice`. An order with no known source is placed on mark, the
SDK default. PARITY-EXCEPTION: legacy TS never read the source back, so it
re-placed every moved stop on mark.

## Limit amends (TEAL-239)

Backpack's [order API](https://docs.backpack.exchange/#tag/Order) documents execute,
query and cancel, but no native order modify. Before cancelling a resting limit,
we check its tick-rounded replacement price against the market's published
`minPrice`/`maxPrice` and `minMultiplier`/`maxMultiplier`.
[Limit Price Bands](https://support.backpack.exchange/technical-docs/trading/futures-specs#limit-price-bands)
defines the multiplier reference as the median of best bid, best ask and last
trade, for both sides. Mark and index prices are not that reference. A price
outside a bound is refused `NotSent`, leaving the original order open. A resize
checks the original price; conditional trigger edits keep their existing path.

The [live catalogue](https://api.backpack.exchange/api/v1/markets), checked on
2026-12-04, publishes these fields: SOL_USDC_PERP had `minMultiplier=0.25`,
`maxMultiplier=2`, `minPrice=0.01`, `maxPrice=1000` and `tickSize=0.01`.
No private trading probe was run; the rule and its reference are published and
the public endpoint confirms the parameters. This does not claim live order
acceptance at the boundary.

Only finite positive published bounds are used. If a multiplier is published
but any of the three active-price inputs is absent, nonpositive or nonfinite,
the amend is refused before cancellation. No reference price is guessed.
Absolute bounds also apply without published multipliers. Multiplier products
use bounded decimal arithmetic so an exactly-on-boundary wire price stays
allowed; an unrepresentable product refuses before cancellation. Catalogue limits update only with accepted catalogue rows, retaining
older limits alongside markets retained by a partial refresh. Prices can move
after this check, so a later ambiguous replacement reply remains Unknown and is
never retried. This is a deliberate parity exception: legacy TS cancels without
checking the published limit band.

## Amend size and put-back (TEAL-1160, TEAL-866)

Backpack has no order modify, so an amend cancels and places again. The amended size is
the order's new total, so the replacement is that total less every fill. Fills come from
the cancel reply's `executedQuantity` (documented as required, with `id` and `status`) or
the order stream, whichever is higher, so one that lands during the cancel counts.

- Nothing left: refused before the cancel when the known fills show it, otherwise nothing
  is placed and the error says the order had already filled.
- Below the market minimum: refused before the cancel when the known fills show it,
  otherwise the error says the rest was not placed.
- A reply without this order's ID, a terminal status and its fills: nothing is placed and
  the outcome is Unknown. A stop or take profit is still replaced for its planned size,
  because it is reduce-only and withholding it would leave the position unprotected.

A trigger-limit order stays one: the edited price moves its trigger, and its own limit
price and trigger source are kept. Both rules are deliberate parity exceptions: legacy TS
places the whole total again, and a trigger-limit as a plain limit at the trigger price.
Neither has been run live.

A take profit or trigger order whose replacement is refused is put back for what the
cancel's `executedQuantity` leaves unfilled, once an open-orders read shows no replacement
resting. With no cancel proof, a lost read or a refused put-back, the error says it was
removed and must be placed again. A market stop-loss is never cancelled first; see below.

## Moving a stop places the new one first (TEAL-1158)

A market stop-loss that has not triggered moves by placing the new stop first, with our client
ID, and cancelling the old one only once Backpack's answer names the new order's ID. Checked
live on 2027-01-02: two reduce-only market stops for the whole position rest side by side, and
a stop left behind is removed by Backpack once the position closes. Take profits and
trigger-limits were not checked, so they still cancel first and are put back if refused.

- New stop refused: nothing is cancelled, and the trader is told the old stop is still in place.
- No clear answer: one open-orders read looks the new stop up by our client ID. Found, the old
  one is cancelled; not found or unreadable, nothing is cancelled and the trader is told both
  stops may rest, at their two prices. A 408 or 5xx is sealed by the engine before this venue
  sees it, so it gets no read and says the same.
- Old stop not cancelled: the trader is told both rest. Neither write is ever sent again.
- Position closed meanwhile: the trader is told it closed and its stops were removed, not that
  the move failed. Backpack removes the stop left behind itself.

The messages are the engine's `stop_move` texts, shared with Hyperliquid. PARITY-EXCEPTION: legacy TS
cancelled first and placed after.

## Entry-cancel TP/SL cascade (TEAL-180)

A limit entry's SL and TP are standalone reduce-only trigger orders, so cancelling
only the entry used to leave them live. Under TEAL-19 option c, cancelling an
entry that has not filled at all also cancels its legs; a partly filled entry
keeps them unchanged. The design follows OKX's and BingX's
(`../okx/README.md`, `../bingx/README.md`, "Entry-cancel TP/SL cascade").

**The link.** Backpack client IDs are uint32, so the link lives in the bits. A
bracket's IDs share the top byte `0xF5` (the link namespace) and a random 21-bit
stem; the low three bits name the order's part. The entry's mark names the legs
it was placed with (`1` both, `2` stop-loss, `3` take-profit); each leg's is `4`
(stop-loss) or `5` (take-profit). A caller client ID in that namespace is refused
before any write, generated plain IDs skip it, and a new stem never shares a
linked ID with an order the store knows or a stem this client minted lately (the
last 4,096), so brackets in one batch or still in flight never share a leg ID. Backpack never splits an entry (an
amount above the market maximum is refused), so every limit bracket is single-lot.
Market orders keep Backpack's native attached TP/SL and are not linked.

**The cascade.** Only `CancelOrders` cascades; cancel-all already cancels every
order on the symbol. When the command covers a linked entry with no fill in the
store, it runs as one serial Plan instead of independent calls, and its preflight
carries a read role. After each linked entry's cancel:

1. The cancel reply proves it when its row has the entry's ID, `Cancelled` (or
   `Expired`) and `executedQuantity` 0. A row with a fill above 0 ends the
   cascade: the legs stay.
2. A reply without that row is read back from order history
   (`GET /wapi/v1/history/orders?orderId`) and decided the same way.
3. Each leg the entry names is read by its linked client ID
   (`GET /api/v1/order?clientId`). It is cancelled only if Backpack reports it
   `New`, `TriggerPending` or `PartiallyFilled`, with the exact linked ID, the
   entry's market, a trigger price, `reduceOnly` and the opposite side, and this
   command does not already cancel it. Its cancel counts only when the reply is
   that leg's own terminal row.

Legs come from Backpack, not the store, so a cancel from any client (web,
mobile/hosted, CLI) finds them. The entry's link is read from its store row, or
from the links this client placed (the last 256). If neither knew it, the cancel
reply decides: a linked `clientId` fails the command naming that entry's legs as
"may still be open", and so does a reply that doesn't report `clientId` at all
for an unfilled limit whose client ID the store never knew. A reply carrying
`clientId` (`null` or a valid uint32 outside the link namespace), a fill, or a plain client ID in the store
rules a link out.

Nothing is left open silently. Each of these ends the command naming the entry
or leg that "may still be open":
- a refused or unproven leg cancel, naming the leg's order ID;
- an entry not proven cancelled unfilled, or a failed read-back;
- a named leg Backpack has no open order for (404): the entry names it, so it was
  placed or its placement may still be in flight, and an absence never proves it
  gone. A leg whose placement was refused is therefore named again on its entry's
  cancel, as is a leg whose trigger was moved (the replacement gets no link);
- a leg row that fails the checks above, or in an unknown state;
- a lost read, or a lost or engine-sealed leg cancel, which keeps its Unknown
  outcome.

A failed request shows Backpack's own reason and code (`refusal_text`), never its whole reply. The engine's
`diagnostic::venue_reason` makes it one short line and names a gateway's HTML page instead of quoting it; Phemex, BingX and
WEEX use it for a refused key.

After a proven unfilled entry cancel, failed leg cancels continue bounded
independent sibling cleanup, including transport loss and HTTP 408/5xx Unknown
(TEAL-362; `sdk-rs/README.md`). The original Unknown journal row remains and its
cancel is never resent. Entry failures, failed follow-up reads and the cleanup
deadline still stop with unresolved-leg warnings. Backpack documents no refusal
codes, so every refused write is already Unknown and stopped a cancel batch
before this change; what is new is that a call that fails before it is sent
(for example, signing) also stops it, where it used to let later cancels
continue. Every cancel the command never attempted then reports not cancelled,
with the cause, in its `elements` row and in the terminal text, including when
the engine seals a 408/5xx itself. Every terminal also names earlier unresolved legs and every
cascade call left unsent. Past about 3.5 KB of detail it lists the linked entries
instead, ending in "and N more"; the list of cancels never attempted keeps its
own share of that budget. The cascade's reads and leg cancels add no
`elements` rows.

Entries placed before this change, and entries whose price was moved (the
replacement gets no link), keep today's behaviour: their legs stay open.

**Residual.** A plain order placed before this change whose caller or generated
ID happened to fall in the link namespace with an entry mark reads as linked.
Cancelling it unfilled reads its phantom legs, finds none and warns that they
"may still be open". If software outside this SDK also placed a reduce-only
trigger order on the opposite side with that exact linked leg ID, it would be
cancelled. This SDK never gives legs caller IDs. Two clients on one account
could also mint the same 21-bit stem for open brackets on the same market and
side (about one in two million per pair). Backpack refuses a client ID already
in use, so the second bracket's leg would be refused at placement, and
cancelling the second entry would then cancel the first bracket's leg.

**Live check: passed 2026-12-07, 03:16 UTC.** Team key sheet row 48
(`tsTestBackpack`), mainnet through the Tealstreet tunnel. `yarn keys test 48`
first authenticated and read about $98.45; it returned Partial because the TS
order-book consumer rejected unsorted frames. The cascade probe used the Rust
engine directly and separate signed REST reads, without that book consumer.

TEAL-180 already landed in [#3981](https://github.com/Tealstreet/tealstreet-sdk/pull/3981),
so the control used its pre-merge master `d2417ba0ffb017be60a24062a48e389d0c77ae9c`;
the fixed build used `6b44b2da202b1a2139fe465f61741036abb7afb5`.
Both placed a post-only SOL_USDC_PERP buy of 0.41 at 49.15, with TP 79.87 and
SL 36.86, and proved zero entry fill before cancelling only the entry:

| Run | Entry | Take-profit | Stop-loss | After entry cancel |
| --- | --- | --- | --- | --- |
| Control | `85851406541` | `85851407312` | `85851409207` | Both legs remained `TriggerPending`; separately cancelled during cleanup |
| Fixed | `85851417232` | `85851417906` | `85851419092` | Both legs cancelled by the same command; no open orders |

The fixed entry carried client ID `4115026953`; its TP and SL carried
`4115026957` and `4115026956`. The engine queried each untriggered leg by its
linked client ID and cancelled that leg's native ID. Successful command
completion also exercised the terminal-row proof on each leg's cancel reply.
The control's cancel replies reported `clientId: null`. Independent signed
`GET /api/v1/orders` and `GET /api/v1/position` returned `[]` after each run's
cleanup: **zero orders, zero positions**. This live check covers zero-fill
cancellation; partial-fill and lost/unknown-link behavior remain covered by the
crate's regression tests.

Prepared protective put-backs retain the same rounded quantities without an
extra rounded-wire bounds check.

The engine's `WritePlan` observes dispatch and reports indexed outcomes without
adding a validation gate or choosing continuation. Proven placements retain
native IDs, ambiguous writes remain unknown, and skipped children are not sent.
The command's terminal error retains the journal and accepted IDs after the
legacy loop finishes. A failed write is never resent.

Engine-sealed Unknowns use the optional engine telemetry hook, including
frame-fed and transport-loss completion. Venue-decoded Unknowns use the same
`order.outcome_unknown` projection once; it replaces `backpack.write.unknown`.
Transport completion leaves reporting to the hook to avoid duplicates.
The NX #9262 fields are a bounded `command.<ID>` label, literal `unknown` outcome,
and comma-separated placedOrderIds and unknownIndices capped at 16 entries each.
Placed IDs also retain only a prefix of whole entries within the engine’s
512-byte string-field limit. Order IDs allow 1–32 decimal digits; indices allow
0–65535. Invalid projected
lists are omitted, while the complete journal retains every row and identity.
The hook adds request (`^[0-9]{1,20}$`, only the internal request ID) and optional
integer HTTP status in 100–599. Absent or invalid status is omitted. No URL,
endpoint, query, body, signed payload or additional field is projected.
Hosts supply the venue and account context.

Accepted cancel and leverage effects use `Applied`, with existing cancel targets
kept separate from newly created IDs. Legacy cancel-replace uses the requested
total and edited price after cancellation, without a fill or reference veto.
Protective put-back kept per Sam's decision, SPLIT_PLAN_INVARIANT.md exception 2:
a definite coded refusal of a protective replacement can read open orders and
put back the untouched original once, only after proving the replacement absent.
Unknown replies stop without another write. Background missing-trigger-source
repair continues its separate legacy cancel/re-place behavior.

Account leverage is global. Position mode is fixed hedged, and margin mode is
fixed cross; requests for another mode return an error. A streamed position has no
leverage field, so its leverage is `1 / f` (initial margin fraction) to two
decimals: 0.4 is 2.5x. PARITY-EXCEPTION (TEAL-1251): legacy TS rounds it to a whole
number, so 2.5x read as 3x until the next account read. Private reconciliation
runs every ten seconds. Failed reads preserve prior state; stream revisions
protect newer data from delayed snapshots. Execution IDs suppress duplicate
fills. Missing trigger sources on existing protection orders are repaired by
sequenced cancel/replace jobs.

Ticker statistics support documented opening-price/quote-volume fields. Best
quotes come from bookTicker; partial depth changes never replace them, and null
book sides clear stale quotes.

Failed startup reads retry independently with bounded exponential delays. The
SDK uses its synchronized clock for Backpack authentication and supports custom
class-based transports.

Depth snapshots accept exact string or integer sequence IDs. The first buffered
update must bridge the snapshot; later updates must begin at the next sequence.
Three consecutive failed recovery attempts clear only the affected book.

History reads return fills, orders, funding payments and public trades. Other
income ledgers return an explicit unsupported error. Pagination rejects repeated
pages and stops with an error if the bounded walk cannot complete.

Tests use documented payloads and public deterministic signing keys. Generate
the private replay tape with `corepack yarn -s rust:private-tape-backpack`; the
public fixture comes from a read-only live recording. Gate corrections for TS
mapping and throttling defects are declared in `../../harness/gate.mjs`.

## Causal open-orders read (TEAL-1006)

`refreshes_orders` is true: an accepted [`GET /api/v1/orders`](https://docs.backpack.exchange/)
commits an account cover. Without a symbol it returns every open order in one unpaged answer, and
its rows carry the trigger fields. The cover speaks only for markets the client carries: an order
on any other market (spot, hidden, delisted) is skipped, does not block the cover and is never
claimed as absent. A failed read, a carried row that does not map, a row naming no market, a
working order on a market whose catalogue row was malformed, or an order change or placement
answer while the read was out leaves it without a cover; an overtaken refresh reads again after
one second.

A read that proposes or settles a trigger repair commits its cover first, so uncertain-order holds
lift meanwhile. Only a read that starts a repair, or retires one whose order has gone, then withdraws
its causal token, and the next read answers the ask. A repair that just waits for its order withdraws
nothing. An uncertain write starts no extra read, as before.
