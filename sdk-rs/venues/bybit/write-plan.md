# Bybit legacy parity and passive outcome reporting

Legacy TypeScript owns write behavior. Ordinary non-option orders have no new
whole-command price, precision or minimum-notional gate. Existing capability,
caller-ID and option preflight checks remain, alongside existing price formatting
and engine-owned custody, signing and physical classification.

Position-mode changes use the single linear/USDT request from both TS adapters,
discarding the requested symbol (`bybitinverse.exchange.ts:2318–2335`). Success
and refusal have no per-coin continuation.

Lot quantities come from the shared `num::split_lots` and add up to exactly the order (TEAL-1400): `26 / 5 / 1`
emits `[5, 4, 4, 4, 4, 4, 1]`, on perpetuals and Spot alike.
The first equal lot and the remainder carry the original TP/SL fields; middle
equal lots omit them, including the last lot when there is no remainder.
Inverse clamps the amount to the native maximum before allocation, so `25.6 / 10` emits `[10]`. An amount below the
minimum is refused, never raised to it (TEAL-1400).

Every ordinary and Hyro mutation has logical indices in the passive shared
`WritePlan::new/record/attach` journal. It holds no payload, admission callback,
next-write state or stop flag. The venue records pending rows as Unknown before
transport, then records classified native results. Native batch fallback is restricted to master's code 10001
trigger. Its singles
retain the original logical row indices and replace the earlier batch refusal
with the actual fallback fact. Other native refusal codes do not select singles.

After a definite refusal, Spot finishes the current caller order's lots, then
stops before the next caller order. Caught provider refusals retain TS continuation.
Linear/Inverse rows, chunks, fallback singles and special/option orders also
continue after definite refusals according to their TS paths. Hyro serial writes,
cancellation suffixes and single-setting commands stop where TS stops.

Genuine Unknown halts every affected action, including suffixes and batch fallback.
This is the recorded stop-after-UNKNOWN parity exception (Sean/daxx, 2026-11-08):
TS continues in Spot payload catches and Linear/Inverse special/batch catches, but
Rust preserves the duplicate-write fence. Errors retain placed and unknown rows
and the canonical text "We couldn’t confirm this change. Check your open orders before trying again.". The journal
reports these decisions without making them.

| Accepted effect | Correlation |
| --- | --- |
| Cancel | Existing native target ID |
| Cancel-all | Native category, symbol/coin and order-filter scope |
| Amend, attached-leg clear | Existing native parent/target ID |
| Trading-stop | Native category, symbol and position index |
| Leverage, margin mode, position mode | Native symbol/coin scope or setting endpoint |

A Partial TP/SL edit is one `/v5/order/amend` with the existing `orderId` and
`triggerPrice`, plus `qty` or `price` when they change. The trigger is rounded to the
market tick. The ack retains the existing row and requests the normal amend census. Any
refusal, `110060` included, and any uncertain reply ends the edit: nothing else is sent.

Only an edit across the mark price writes twice: Set Trading Stop adds the order of the
other kind, and its acceptance releases the cancel of the old one. A refused or
unconfirmed first write leaves the cancel unsent. A failed cancel leaves both open, and
the command's error says so. The [README](README.md) holds the rules and the live facts
(TEAL-1562).

The live probe on 2026-12-03 used minimum-notional DOGEUSDT positions. An immediately
triggering price returned `10001` and left the same untriggered stop at its previous
price. After natural execution, amend returned `110001` (`order not exists or too late
to replace`). Full stops keep their position-update path: Set Trading Stop, whose
payload uses native default Market execution and omits conditional Limit fields.

Attaching changes only optional `elements`; the engine owns aggregate outcome,
partial IDs and retry metadata. Unknown presentation adds the canonical shared
wording in venue-local code. The existing unproven-HTTP evidence hook copies the
journal when the engine seals before venue decoding. Reporting errors emit
diagnostics without refusing or terminating native dispatch.
An HTTP-200 mutation decoded by the venue as Unknown also emits the warning
event `order.outcome_unknown`, correlated by command ID. Its message and the
journal's Unknown row use "We couldn’t confirm this change. Check your open orders before trying again.".

Known legacy issue: ordinary missing/zero prices and below-minimum notionals can
follow accepted rows. Native batch errors can be followed by later writes. This
PR adds no atomic-admission policy. The earlier [split-plan invariant](https://github.com/Tealstreet/tealstreet-sdk/blob/docs/split-plan-invariant/docs/plans/SPLIT_PLAN_INVARIANT.md)
is superseded by the owner's legacy-parity and reporting-only decisions.

The engine retains its own canonical text when it seals an HTTP Unknown after
a prior refusal. Venue-authored Unknowns use "The outcome is unknown. Check Open
Orders". Transport pins assert the text produced by the sealing layer, the full
journal, placed-prefix IDs and suppressed suffix. P11's failure-projection fix
preserves later captured row facts when an earlier refusal supplies native details.
