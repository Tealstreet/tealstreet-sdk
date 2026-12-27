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
   there, as does a fill already seen once the entry's native ID is known
   (GRVT reuses client IDs once an order is no longer active, so until then
   the read-back's native ID tells this lifecycle's fill from an earlier
   one's, and an earlier one's only raises doubt). The row must carry the entry's exact linked client ID and a native
   ID (the one already known, if any), this subaccount when it names one
   (GRVT scopes client IDs to a subaccount), symbol and side, and say
   `CANCELLED`. A malformed traded size is no proof of zero;
2. reads `lite/v1/open_orders`. GRVT lists pending trigger orders there, and
   `lite/v1/order` answers 404 for them (live check), so the legs come from
   this snapshot, not the store;
3. cancels a leg by its native ID only if exactly one row carries the exact
   linked leg ID, on this sub-account and symbol, with the leg's trigger
   kind, reduce-only, on the entry's opposite side, and this command doesn't
   already cancel it.

**A known fill always wins.** Any fill this session has proven for the entry
(its store row or lost copy, or an execution report below) keeps its legs,
even when a later read-back reports none. It is rechecked at the read-back, at
the open-orders read, before each leg cancel is sent, and once more as the
command ends. A fill seen after a leg was already cancelled keeps any leg not
yet sent and names each cancelled leg as possibly leaving the position
unprotected, to be placed again. That command fails with outcome None, even
when every cancel was acknowledged.

**Execution reports are read before any gate.** Private order and fill frames
(before the authentication, sequence, dedup and lifecycle gates), account
census rows, and the cascade's own read-back and open-orders replies are each
read leniently for an execution: its client ID, native ID, `sa`, and traded or
fill size. Each row kind is read only for its own lite fields, since GRVT's
names collide across kinds: an order row (`v1.order`, REST) carries its
signature as `s` and its state, with traded size `ts`, as `s1`; a fill carries
its size as `s` and its signer as `s1`; a `v1.state` row carries its state as
`os`. A field the reader doesn't need never makes a row unreadable, and a
`v1.cancel` row reports no execution. A report with no execution, or an `sa`
or selector (`<account>` or `<account>-<feed>`) naming only another
subaccount, is ignored, as is one whose client ID rules a bracket out unless
its native ID may be an entry's. Any other is retained, both between commands
and by the running cascade. It proves a fill only when it decodes in full, reports a
positive execution, and is this account's: named so, or unnamed on a live
stream or this account's REST reply. A proven report counts for an entry when
its IDs name the entry and none contradicts one the entry is known by. A
report that names the entry but is unproven, or contradicted (GRVT client IDs
recur across lifecycles, so a different native ID under its link, or another
order's client ID under its native ID, proves nothing), only raises doubt. A report too malformed to name any order is a
miss.

**The command owns its evidence.** A cancel with a cascade starts from the
retained reports, then records each later one that could be one of its
entries' (while any entry's native ID is unknown, any native ID). So a census
or tombstone that drops the entry's frame, before or during the command, can't
hide its fill, and an earlier entry's fill in a later entry's leg read is still
named. Nothing prunes this record while the command runs, and it ends with the
command. No fill can be ruled out when the cascade starts without a live
private stream, or after a miss no census has read since: the stream gapped,
closed, lost authentication, or sent an unreadable message or execution, since
GRVT never replays those frames. Only an order census issued on a live stream
after the last miss clears it. Likewise after a miss during the command: the
cascade then cancels no further leg. The record holds at most 1,000 reports
beyond those it started with; a report it drops past that doubts only the
command's entries it names (by client or native ID), or, when its native ID
names none, those whose native ID is still unknown, so an entry it can't be
leaves the record eligible. The entry and each leg it kept are named as
possibly still open, and any leg already cancelled is named as possibly
leaving the position unprotected.

Between commands, reports are retained apart from the 1,000-fill dedup queue,
one record per client and native ID pair. An ID stays held while a cascade may
still act on it: a stored order or its lost copy (at most 64), a row the
census in flight has listed (GRVT holds it before the census commits it, so a
census large enough to forget its own early rows' mappings never prunes them),
an identity whose association is being recorded (its frame or placement
installs the order only afterwards),
either side of an identity the native-ID map keeps (at most 1,000), or an
entry whose stored or lost leg is held. A report is pruned once neither of its IDs is held, past
1,024 records and twice their size after the last prune; held records are
never dropped for being many. An ID's own report and one blank on the other
side agree, so a third naming the same ID has a different counterpart and
contradicts them: the oldest naming it goes, so at most two name any ID and
the records stay proportional to held orders. Any held ID the dropped report
alone named becomes doubted: a cascade on that order can't rule its fill out,
whatever a census or read-back reports, since neither proves an execution GRVT
already sent did not happen. Every native ID GRVT reports for a possible entry (a
linked or unreadable client ID; a plain order or leg can't be one) is
associated with its client ID, from every source: a placement's answer, an
order frame, and each census row as it arrives, whether that census commits,
is stale or fails, since GRVT reported the pair either way. An association is
never trimmed by count; it stays while the entry's client ID is held, so a
report naming only its native ID, received before or after, keeps naming the
entry, and a cancel of an entry no longer stored reads it back by that native
ID. It goes only once nothing holds the entry, or when a new lifecycle reuses
the client ID, so its read-back never uses the previous native ID.
Associations, reports and doubt are pruned together of what nothing holds,
past 1,024 and twice their size after the last prune, so they stay
proportional to the orders the session holds and never doubt one by count: a
busy account still cancels an unfilled entry's legs. A doubted ID clears only
when a retained report names it again, or once nothing holds it. A running
cascade keeps its own copy of the reports and doubt, and every ID of its own
entries doubted while it runs joins that copy at once, so its decisions never
rest on doubt as it stood when the command began. Doubt over other orders
stays with the account, so the copy stays bounded by the command's entries.

**Lost, never forgotten.** A report or doubt pruned because nothing held its
order then is evidence lost, not proof of none: the session keeps the latest
GRVT time of what it lost (a report carrying no time may be as late as any, so
losing one dates the loss as late as possible). Any association that nothing
holds goes with it, so an entry associated afterwards, by a census, frame,
placement answer or the cascade's own read-back, checks whether it existed by
then: created no later than that time (or at an unknown time), or placed
before the loss. If so, that entry's cancel can't rule its fill out and keeps
its legs, naming them, including when the association first arrives while
that cancel runs, from the cancel's own frame or a census row. An entry
created after the loss, or associated before it (its reports were held all
along), is unaffected, so this doubt is per order and never follows from a
structure's size. A read-back that reports no native ID can't rule out a fill
reported only by that ID, so it keeps the legs too.

**After the command.** A fill GRVT reports only after the command ended
cannot change its result. Each leg cancel is checked as it is sent, including
after a login wait or a re-authenticated resend, and the last check runs as
the command completes, which in a batch can be after other cancels the final
leg cancel waited on; so this window is GRVT's own delivery delay. Such a fill
shows in the fill feed and position, and its cancelled legs stay cancelled. A
leg whose cancel's outcome is unknown may be gone too: if the entry filled, or
may have, the command says that position may be unprotected.

**A leg the user also cancels** stays the cascade's to report until its own
cancel is acknowledged. If that cancel is refused or lost, the command names
the leg as `may still be open` and keeps a lost cancel's Unknown outcome.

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
- a leg cancel that is lost or answered without an acknowledgement, which
  also makes the outcome Unknown.

A cascade call's failure never stops the command; its remaining cancels go
on. In a command that covers a linked entry, a failed user cancel also lists
the cancels it left unattempted; other cancels keep today's text. Past about
3.5 KB of detail, each hazard keeps its own warning and lists its entries,
ending in "and N more" (ruling 3): legs cancelled for an entry that filled or
may have, or whose cancel's outcome is unknown ("check which remain, and
place again only those that are gone"), and legs that may still be open
("check those entries' fills and your open orders before cancelling any"). A
leg kept because its entry may have filled is never called safe to cancel:
once a fill was seen or can't be ruled out, every warning about the entry or
its legs says to check its fills and position before changing them. The opening clause says not every leg was cancelled only when one may
still be open; otherwise it says a fill may have left the position unprotected.
NX keeps a warning on screen only by an exact phrase (`unmanagedOrderRisk.ts`):
every possibly-open note says `may still be open`, and every unprotected note
opens with NX's unknown-outcome text, `We couldn’t confirm this order. Check
Open Orders and Positions before trying again.`

**No link, no change.** Entries placed before this change, and an entry
moved by amendment (whose replacement gets a plain ID), keep today's
behaviour: their legs stay open.

**Amends never cascade.** A limit amend's cancel of a linked entry
(see "Limit amends") is the amend's own step, never `CancelOrders`, so it
reads back and cancels no legs. Only the amend sets aside an acknowledged
cancel's lifecycle (TEAL-278 above). An entry whose cascade cancel GRVT
acknowledged stays Canceling, like any acknowledged cancel, even when the
command fails on a leg; its terminal frame or the census removes the row.

**Residual (ruling 1).** A plain order with a pre-existing 19-digit caller
ID crafted as `71…1<1|2|3>` reads as linked. Its cancel reads it back and
then names its phantom legs as possibly open. Software outside this SDK
would also have to place reduce-only opposite-side trigger orders with the
exact derived leg IDs for anything to be cancelled.

# Fresh positions read (TEAL-1214)

`readPositions` asks `/lite/v1/positions` for the sub-account, one unpaged list. Instruments
missing from the catalogue are named under `skipped`. HTTP 429 and code `1006` on account
reads count as a rate limit.

A read already out when the question arrives never answers it; everyone who asks
meanwhile shares the one read that follows. An unreadable row or a failed read fails the
question, a newer live update sends it to another read 500 ms later, and a rate limit
ends it at once with no new request.
