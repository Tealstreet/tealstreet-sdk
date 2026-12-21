# Hyperliquid agent notes

Perp accounts use one `openOrders` subscription (`ALL_DEXS`) for native trailing
triggers. `orderUpdates` still owns terminal events and `frontendOpenOrders`
still owns the REST order census. See the README's order stream guidance.

Hyperliquid candle reads retain their original deadline while a requested public
catalogue row is pending and its discovery is reading or retrying; stalled
discovery refuses at once as unavailable. Known markets stay immediate; settled
missing or explicitly excluded rows refuse. See `sdk-rs/venues/hyperliquid/README.md`.

Hyperliquid amends a passive plain limit with one `batchModify` (TEAL-33). HL cancels
first, so "Error placing new order during modify" is the lost-order outcome; only its
captured validation refusals leave the order unchanged. HL rests every modified order as ALO
even when sent GTC, so a crossed book loses it as post-only; a documented place refusal
after the cancel is a known partial, unfenced (F23). A GTC price that may execute keeps
cancel-then-replace; a post-only one, or an ALO row of unknown intent after a reload, is
refused `notSent`, never switched to GTC. See `sdk-rs/venues/hyperliquid/README.md` "Native limit amends".

Hyperliquid pre-send `/info` admission diagnostics retain timeout/NotSent with the
closed `info_admission` cause. The relay/post-handoff boundary is documented in
`sdk-rs/README.md` under Browser request-failure diagnostics.

Hyperliquid plain placement commands already queued behind a placement's write join
that `na` action as row-attributed execution observers; each is sealed with only its
own declared rows, and nothing waits for later arrivals. See
`sdk-rs/venues/hyperliquid/README.md` "Separate commands in one action" (AGT-145).

Native modify also requires a fresh opposing BBO or depth quote (at most five seconds
old, with at most one second of future skew in calibrated venue time) for the rounded
wire price. Mid/mark eligibility alone does not establish passivity. Missing/stale
quotes get one bounded on-demand depth read after sizing; unavailable or crossing
evidence refuses NotSent before release, including HIP-3. A later venue refusal can
still report a cancelled original. Socket retirement clears retained BBO evidence.
A quote still fresh at sizing proceeds without an optional headroom wait (TEAL-498);
the extra read could exhaust the amend deadline. Preparation and release still check
freshness. A linked entry crossing the BBO gets the typed protective-amend warning.

A price-only native modify of an unfilled `normalTpsl` entry keeps its children
(live 2026-12-09), so the sizing read admits it (`Job::linked_entry`). Other linked
amends (DZG) refuse as `PROTECTIVE_AMEND_REFUSED` NotSent warnings. Frame-fed
unverified entry linkage (F1W) keeps its untyped prefixed text: NX groups it by that. HL does not resize children on modify,
so the final release claim withdraws an admission once a fill is seen.

Protective source capture distinguishes positions still loading (NotSent, try again)
from a loaded account with no matching position (the existing closed-position refusal).
The frame-fed unknown-entry-link guard runs before either position check. Frames carry
no linkage, so a frame-fed sized TP/SL amend first reads `frontendOpenOrders` per amend;
no entry listing it proves it standalone (F5Z).

An amend whose order the stream ended (filled or cancelled) before sizing or its reply
refuses NotSent, kind Rejected, "the order is no longer open (it may have filled or been
cancelled)" (`SOURCE_ENDED`), even when HL's slightly older read still said open (DZG).

Standalone spot uses the finest retained depth tier's own timestamp for amend quotes;
a fresh coarse tier cannot refresh stale finer evidence. Quote-age checks use calibrated
venue time at planning, preparation and final claim, preserving raw-time deadlines.

The request-context amend retry control supplies its own fresh quote and a sizing
reply proving `children: []` and `reduceOnly: false`. Keep those prerequisites out
of the shared order seed so missing-evidence controls retain their meaning.
Amend-read deadline controls likewise seed a fresh quote before submitting their
short-lived intent, so quote admission does not mask the deadline assertions.

A perp position TP/SL (`amount: 0`, `positionTpsl`) always sends `r: true`, even when
reduce-only is not requested (TEAL-486). See `sdk-rs/venues/hyperliquid/README.md`.

`onlyIsolated` or `marginMode: strictIsolated | noCross` meta (`Instrument::isolated_only`)
fills both the private `isolated_only` set behind the cross refusal and the public
`Market.isolated_only` (TEAL-505); other markets leave it unset. The refusal stays as the backstop.

Bracket child cloids inherit the caller's first eight hex digits after `0x`, retaining 92 fresh random bits.
The entry's caller cloid remains verbatim; each child still has its own receipted identity. The TS protocol
reference uses the same prefix rule. Standalone/positional stop cloids remain caller-owned.

A leg-specific final character differs from the caller and sibling even if minted randomness repeats;
native length and charset limits are unchanged. This guarantees bracket-local distinctness for ASCII caller IDs,
not global uniqueness against arbitrary unrelated user-selected venue IDs. Short minted output is padded
within those limits before the full namespace and leg marker are applied.

**Every non-exempt order carries the builder, perp and spot alike, whatever
`maxBuilderFee` says (TEAL-950).** Hyperliquid itself refuses an order whose builder the
user has not approved at that rate (`Builder fee has not been approved.`, mainnet
2026-12-21), so an account added before the add-account gate, a revoked approval or a CLI
account can no longer fill fee-free. Do not reintroduce "attach only when approved": that
read was the hole. Placements never read or wait on the approval. **A cancel-then-replace
amend is the exception that still needs it**: its replacement would be refused only after
the source is cancelled (a protective restore re-places the original as it was, with no
builder), so unless `builder_approved` is `Some(true)`
it asks for a fresh read beside its sizing read (a read issued from a reply callback is
revoked), waits for it within the amend's own bound, and is refused unsent if the approval
is still unconfirmed. The wait ends 250 ms before the amend's bound so the refusal names the
approval, not an expired amend. A page with no account address reads the approval after the
amend's role read resolves one (`builder_after_role`); with no way to read it the amend refuses
at once. A source VENUE_STATE confirming the approval releases the wait, and the venue's own
`Builder fee has not been approved.` refusal sets `builder_approved` to `Some(false)` (held
like an own read), so a revoked approval is re-read before the next cancel. The startup read
and VENUE_STATE `[1, builder]` stay for that, and for page engines pinned before this change,
which still decide placements from it.

`Options::skip_builder_fee` (the registry's resolved builder-fee decision)
settles `builder_approved` as refused at construction: no action carries `builder`, no
`maxBuilderFee` read is issued (startup, recheck or amend), nothing waits on the
approval, and a frame source's VENUE_STATE approval is ignored.
