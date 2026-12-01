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

# Entry-cancel TP/SL cascade (TEAL-183)

GRVT places a bracket's TP/SL as standalone reduce-only trigger orders and
does not cancel them with the entry. A live check on the team key
(2026-12-01, ETH_USDT_Perp, evidence on TEAL-183) left both legs `PENDING`
82 s after only the entry was cancelled. TEAL-19 option c: cancelling an
entry with zero fill now cancels its legs too; a partly filled entry keeps them.

**The link.** A bracket shares one client ID stem: `71` and 15 random
digits. The entry adds `1` and a mark naming the legs it was placed with
(`1` stop-loss, `2` take-profit, `3` both); each leg adds `20` (stop-loss)
or `30` (take-profit). All 19 digits fit GRVT's canonical-integer client ID.
Generated plain IDs are at most 10 digits. A caller ID of 19 digits starting
`71` is refused before any write, and brackets never take caller IDs. GRVT
never splits an order, so every bracket links.

**The cascade.** `CancelOrders` was already one serial Plan. After a linked
entry's cancel is acknowledged, the same command:

1. reads the entry back (`lite/v1/order`). A fill above 0 ends the cascade
   there. The row must carry the entry's exact linked client ID (and its
   native ID, when known), symbol and side, and say `CANCELLED`;
2. reads `lite/v1/open_orders`. GRVT lists pending trigger orders there, and
   `lite/v1/order` answers 404 for them (live check), so the legs come from
   this snapshot, not the store;
3. cancels a leg by its native ID only if exactly one row carries the exact
   linked leg ID, on this sub-account and symbol, with the leg's trigger
   kind, reduce-only, on the entry's opposite side, and this command doesn't
   already cancel it.

A store fill above 0 skips the cascade entirely. An entry known only by
native ID (no client ID in the store) is read back once: a link cascades as
above, and only a canonical client ID outside the link namespace, or a leg's
own ID, rules a bracket out. A stored client ID that is blank or malformed
counts as none, so it is read back too. A read-back without a readable client
ID names its possible legs (ruling 6: only an explicit client ID or fill is
trusted).

**Nothing is left open silently.** Each of these ends the command naming
what may still be open:
- an entry not confirmed cancelled unfilled, or a failed read-back;
- a failed or unreadable open-orders read;
- a named leg missing from open orders, at any entry age, since its placement
  may still be in flight from another client;
- a leg row that fails a check;
- a refused leg cancel, as `The stop-loss <id> of cancelled entry <id> may
  still be open: <reason>`;
- a lost leg cancel, which also keeps its Unknown outcome.

A cascade call's failure never stops the command; its remaining cancels go
on. In a command that covers a linked entry, a failed user cancel also lists
the cancels it left unattempted; other cancels keep today's text. Past about 3.5 KB of detail it lists the entries instead,
ending in "and N more" (ruling 3).

**No link, no change.** Entries placed before this change, and an entry
moved by amendment (whose replacement gets a plain ID), keep today's
behaviour: their legs stay open.

**Residual (ruling 1).** A plain order with a pre-existing 19-digit caller
ID crafted as `71…1<1|2|3>` reads as linked. Its cancel reads it back and
then names its phantom legs as possibly open. Software outside this SDK
would also have to place reduce-only opposite-side trigger orders with the
exact derived leg IDs for anything to be cancelled.
