# GRVT order sizing

New orders follow the legacy TypeScript formatter: round the requested amount
to the market step and send one order containing one leg, including when the
rounded amount exceeds the advertised maximum. The venue's refusal is returned
to the caller. `KNOWN-ISSUE: TS sends above-max; venue refuses`.

The reference is
`packages/safe-cex/src/__tests__/reference/grvt/grvt.exchange.ts:1415`
(rounding) and `:1556` (single payload). Replacement preflight still checks the
maximum, matching `:2007`; protective put-back retains its existing validation.
The six above-max cases and native refusal propagation are pinned in
`tests/trading.rs::legacy_ts_above_max_create_is_one_payload_and_surfaces_venue_refusal`.

New-create failures include an indexed journal of native creates (parent and
bracket children), retaining acknowledged client IDs and marking the unissued
suffix `notSent`. An ambiguous reply returns
`We couldn’t confirm this change. Check your open orders before trying again.`, retains the diagnostic and client
reconciliation identity in `venueMessage`, and emits `order.outcome_unknown`.
Dispatch is unchanged: a definite refusal stops the serial batch, as in
`grvt.exchange.ts:1608-1612` and `exchanges/base.ts:1111-1114`. The TS formatter
accepts a reply without identity at `grvt.exchange.ts:1622-1643`; Rust's existing
stop on that Unknown follows `docs/plans/SPLIT_PLAN_INVARIANT.md` exception 1.
Amendment and protective put-back paths are unchanged (exception 2).

# Limit amends

GRVT has no order modify, so a limit amend keeps the guarded flow: read the
order, cancel it, prove the cancel (`CANCELLED`, fill unchanged), then place the
replacement. A replacement GRVT refuses after that cancel ends the order (TEAL-241).
Live mainnet captures (team row 57, DOGE_USDT_Perp, 2026-12-03) are in
`tests/fixtures/limit-amend-probes.json`:

- **No limit-price band.** Post-only limits at 0.1x, 1.1x, 1.5x and 10x mark all
  rested, and the instrument row publishes no band. No band check is added.
- **`lite/v2/bulk_orders` cancel-replace is not used.** Its pre-trade refusals
  (2064 tick, 2066 minimum notional, 2080 margin) leave the original open, but it
  acknowledges the cancel and places the new order even when the target is already
  cancelled or unknown. A fill just before the replace would leave a second order.
- **Refused `notSent` before the cancel** (a deviation from the TS reference, which
  cancels first): a replacement worth less than the instrument's `min_notional`
  (`mn`), and a post-only replacement at a new price that would meet the opposite
  best quote. GRVT rejects the latter after the cancel, asynchronously
  (`REJECTED`/`FAIL_POST_ONLY`), and the amend used to report success. The quote
  comes from a live public `POST /lite/v1/mini` (`bb`/`ba`) just before the cancel;
  a failed or incomplete read also refuses `notSent` ("Try again"). Size-only and
  GTC moves skip the read. The text starts "Your SYMBOL order was not changed:" and
  carries no `POST_ONLY_REFUSED` suffix.
- **Still lost after the cancel:** a margin refusal (GRVT adds a deviation penalty
  that cannot be predicted), or a book that moves between the read and the
  replacement. A synchronous refusal says the order "was cancelled and its
  replacement was declined"; nothing is resent.

# Unknown outcome telemetry

GRVT registers the engine Unknown hook and emits the same `order.outcome_unknown`
event at terminal native trading failures. Trade requests currently use the legacy
request API, which has no managed delivery and cannot invoke the engine hook.
Managed engine sealing and native decoding therefore each emit once, without
changing requests, retry decisions, reconciliation text or completion outcomes.
Venue and account attribution comes from the host context.

The NX #9262 projection contains only `command` (`command.<decimal ID>`), literal
`outcome: "unknown"`, optional `placedOrderIds` and `unknownIndices`, plus decimal
`request` and optional numeric `status` for engine-sealed failures. Request IDs
match `^[0-9]{1,20}$`; status is omitted unless it is in 100..=599. Lists retain at
most 16 entries; placed IDs also retain only a prefix of whole entries fitting
the engine’s 512-byte string-field limit. Order IDs must be 1..=32 decimal digits
and indices must fit u16.
Invalid lists are omitted as a whole. Native placement IDs are GRVT's existing
command-result client identities; native failures have no element journal and
emit an empty index list. The full caller-visible evidence is unchanged. URLs,
endpoints, queries, bodies, signed payloads and native error text are excluded.

# Acknowledged amend cancels (TEAL-278)

An amend cancels before it replaces. Once GRVT acknowledges that cancel, an amend
that then aborts (an execution raced the cancel) leaves the row Canceling, never
Open, and the order census that follows may remove it. Until a terminal frame of
that lifecycle (same native id or creation time) arrives, its order frames are
still accepted despite the census tombstone: the fill progress they carry is
recorded, and the terminal frame ends the store's lost-order copy. A terminal
frame without a native id keeps the one already known, so no later frame of the
lifecycle passes as a new one. Non-terminal frames never bring the row back.
Any other tombstoned lifecycle keeps dropping its late frames.
