# WEEX write uncertainty

The engine seals dispatched HTTP 429, 408 and 5xx writes as unknown before
native authentication/refusal codes can override the outcome. Native code
`429` inside HTTP 200 is also unknown, in both envelopes and per-order rows.
These rate failures direct the caller to Check Open Orders while retaining
native diagnostics; they never authorize a resend or protective put-back.
Reads and documented refusals on non-ambiguous statuses keep their existing
classification.

Venue-decoded Unknown replies report `We couldn’t confirm this change. Check your open orders before trying again.`
in the terminal failure and correlated command diagnostic, and emit one
`order.outcome_unknown` event. The indexed journal retains accepted IDs, the
uncertain elements and the unsent suffix. It observes the existing dispatch
policy; payload sizes and write order still follow the legacy TypeScript.

Engine-sealed and venue-decoded Unknowns share the NX #9262 telemetry projection:
`command` is a `weex.<command ID>` label, `outcome` is `unknown`, and `request`
is the released decimal engine request ID. `placedOrderIds` and `unknownIndices`
are CSV strings capped at 16 entries, drawn only from indexed Placed and Unknown
journal entries. Native IDs must contain 1–32 ASCII digits; indices must fit
`u16`. Missing journals produce empty lists. Cancellation targets and client IDs
are excluded. Numeric `status` is included only for HTTP statuses 100–599.
No raw diagnostic, URL, endpoint, query, body or signed payload is projected.
Every Plan terminal, the fill-during-cancel replacement guard included, first
reports a retained native Unknown; bulk cancellation waits for both families and
yields to engine-owned Unknown publication, so the command emits once. Placed-ID lists
also stop at a whole ID before the engine's 512-byte string cap.

Orders without a caller client ID send one rounded native payload even above
the market maximum, matching legacy `weex.exchange.ts:1041,1112`; the venue's
refusal is surfaced without splitting or retrying. Caller IDs retain the TS
base class's whole-batch maximum-size preflight (`base.ts:1211-1223`).

## Stop-entry brackets (AGT-115)

`/capi/v3/placeTpSlOrder` has no tp/sl fields, so a stop or take-profit entry dropped its
attached legs. `plan_orders` now refuses the whole command before any write with the engine's shared `stop_entry_legs_refusal` copy. A
`conditional` entry still carries them as `presetStopLossPrice`/`presetTakeProfitPrice`.

## Cancelling one attached leg (TEAL-1128)

A pending conditional entry carries its take profit and stop loss under its own `algoId`; the engine
lists them as `<entry>__tp` and `<entry>__sl`. [`DELETE /capi/v3/algoOrder`](https://www.weex.com/api-doc/catalog/core-trading-futures/api/rest-api/transaction-api)
takes only that id, so cancelling one leg used to cancel the entry and the other leg and report
success. `/capi/v3/modifyTpSlOrder` requires a trigger price above zero and cannot clear a leg, and
`/capi/v3/placeTpSlOrder` acts on a position, which a pending entry does not have yet. Placing a
second entry first could fill both.

A cancel naming a leg without its entry therefore leaves that leg in place. With other orders in the
same command ("cancel all stops"), those are cancelled first and the command then fails naming the
legs that stayed; with nothing else to cancel it is refused `NotSent` (TEAL-1169). An order WEEX
refuses to cancel does not stop the ones after it, and the error names each; an unclear reply does.
Naming the entry, with or without its legs, still cancels it once. Position TP/SL are placed one leg
per order, each with its own id, so cancelling one leaves the other resting.

PARITY-EXCEPTION: legacy TS cancels the entry. No WEEX key was available, so this follows WEEX's
documented requests and rows, not a live check.

## Which rows close (TEAL-1145, TEAL-1169)

`placeTpSlOrder` only ever closes, so a TP/SL row is listed reduce-only when its plan, category or flag
names it one, marked or not. An order-channel row that omits all three keeps what the list said.
`<entry>__tp` and `<entry>__sl` are listed with the closing side: their row carries the entry's.

## Limit amends (TEAL-244)

The private [Order Channel](https://www.weex.com/api-doc/catalog/core-trading-futures/api/ws-streams/private)
reports `setOpenTp`/`setOpenSl` without the attached trigger prices. Such a row cannot
authorize cancel-and-replace: an amend refuses before cancellation until each leg's
presence or absence is explicit. Missing flags are unknown, including on REST
[Open Orders](https://www.weex.com/api-doc/catalog/core-trading-futures/api/rest-api/transaction-api)
rows; a subsequent REST omission cannot clear this fence. A socket update can revoke
that knowledge even for an order placed in this session; cached placement parameters
do not override it. Imported REST-only orders without protection evidence also refuse.

WEEX documents no modify for a regular futures order (`/capi/v3/modifyTpSlOrder` edits
only TP/SL plan orders), so a limit amend stays cancel-then-place. If WEEX refused the
replacement after the cancel landed, the order was lost. Before that cancel, the
tick-rounded replacement price is now checked against the catalogue's
`buyLimitPriceRatio`/`sellLimitPriceRatio` ([exchangeInfo](https://www.weex.com/api-doc/products/futures/Market_API/GetContractInfo)),
the same check Bitget uses (TEAL-31).
WEEX does not name the band's reference price. A buy above `(1 + ratio)` times, or a sell
below `(1 - ratio)` times, any live mark, last or index price is refused `NotSent`, and the
order is left untouched. Resizes are checked at the order's own price. If no ratio is
published or no price is live, nothing is guessed. Conditional triggers are not checked.

PARITY-EXCEPTION: legacy TS cancels and replaces without a check. No WEEX key was
available, so this band has not been checked live, and WEEX documents no band refusal
code. A replacement refused after the cancel is still a loss: it reads "cancelled and its
replacement was declined" for a documented refusal, and stays Unknown otherwise. It is
never resent.

## No causal open-orders read (TEAL-1006)

`refreshes_orders` stays false. [`openOrders`, `openAlgoOrders` and `trailing/openOrders`](https://www.weex.com/api-doc/catalog/core-trading-futures/api/rest-api/transaction-api)
return at most 100 rows a page and state no sort order, total or next-page marker, so nothing
shows that a list held still between two pages, and one symbol can hold more than 100 orders. The
docs also do not say whether `openAlgoOrders` lists trailing stops placed on WEEX itself, which
have their own endpoint. A read that can miss a resting order must not prove one absent.
