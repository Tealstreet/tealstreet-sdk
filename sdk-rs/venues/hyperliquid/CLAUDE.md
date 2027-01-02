# Hyperliquid agent notes

Perp accounts use one `openOrders` subscription (`ALL_DEXS`) for native trailing
triggers. `orderUpdates` still owns terminal events and `frontendOpenOrders`
still owns the REST order census. See the README's order stream guidance.

Whether an engine has an account is decided by its signer, never by `key`: a hosted engine is built
without `key` (TEAL-1553). With neither `key` nor main wallet named, the signer's owner is looked up
first. Until it is known the lists stay not loaded, and a failed lookup is an error, never an empty account.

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

An amend whose issued read misses its budget emits `request.failed` (`readKind`, `kind:
timeout`, `httpTimeoutRequest`) before cancelling that read, so the host records whether it
was still in admission or sent and unanswered (TEAL-804). No event: never issued, or answered late.

Hyperliquid pre-send `/info` admission diagnostics retain timeout/NotSent with the
closed `info_admission` cause. The relay/post-handoff boundary is documented in
`sdk-rs/README.md` under Browser request-failure diagnostics.

Hyperliquid plain placement commands already queued behind a placement's write join
that `na` action as row-attributed execution observers; each is sealed with only its
own declared rows, and nothing waits for later arrivals. See
`sdk-rs/venues/hyperliquid/README.md` "Separate commands in one action" (AGT-145).

**More than one trade can be under way (TEAL-1370, `trading/beside.rs`).** Protection passes a write
without an answer, so `trading.active` is not the only sent job. A callback brings its own job to the
active place first; ask `jobs()`, `under_way()` or `sent_job` about the others, never `active` alone.
What may pass, and the limit of four, is in the README under "A write without an answer".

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

**Never size a limit amend from `orderStatus` while the order is open (TEAL-1185).** HL keeps
the placement-time `sz` there, so the filled part was bought again. `trading/partial_fill.rs`
sizes from `frontendOpenOrders`, then reads the ended order's final `orderStatus` after the
modify or cancel and cuts the new order for any fill in between. README "Native limit amends".
In tests `support::reply` answers both reads; opt out with `answer_listing_by_hand` and
`answer_final_by_hand`.

**A partly filled entry's attached stop does not work, and dies with the entry (TEAL-1267).** A cancel
first places a separate reduce-only stop for the filled part and is sent only once a list shows it
(`trading/cover.rs`); anything else holds the cancel with `CANCEL_HELD`. Never cancel an entry on a
stop's accepted answer alone, and never resend an unconfirmed one. `CoverFilledPart` places it while the
entry rests and never puts one back. README "Cancelling a partly filled entry".

A plain cancel answered "never placed, already canceled, or filled" reads the order's final
`orderStatus` before it ends (TEAL-1262): cancelled resolves, `filled` rejects `ORDER_GONE`
with a `notSent` row, `triggered` or unread is Unknown. Never turn that answer back into success.
README "A plain cancel never reports". In tests answer it with `support::answer_final`.
A cancel goes by client ID wherever the order has one of its own (TEAL-1596): an edit changes the order ID, and the
old one then reads `canceled` though the order rests. README "A cancel names the client ID". Tests name
the cancelled orders with `support::cancelled_oids`.

**Hold an account's writes only on proof that its signer is not the main wallet's (TEAL-1487).** Before the first clear
answer, an unclear one blocks nothing; after a confirmed mismatch, an unclear one unblocks nothing. README "Every engine
checks that". A test's stand-in exchange must answer `userRole` (`{"role":"missing"}` is neutral): one that panics on it
in a spawned task leaves the test waiting forever.

**Never fill in the other half of a leverage or margin change from the store (TEAL-1470).** HL's action carries
both, and only the account's own answer is current. `trading/setting_read.rs` reads it first and refuses when it cannot. In tests answer
that read with `support::unchanged_setting`. README "A leverage or margin change first reads".

**Reads an order waits on are critical (TEAL-797).** The client-ID lookup that settles a
lost placement, and an opening amend's approval read, are critical and slot-free. Under many
accounts' reconciliation debt a normal or bulk read is never admitted. Do not move them back to
normal or bulk. See the README beside background issuance.
A whole-stop move's cancel carries no amend sizing deadline and its listing read is a fence read;
an unsent cancel says the old stop was not cancelled (keeping "may still be open" for NX). README "A whole-position stop moves by placing
the new one first".

**A chase's fills read is `Settlement` (TEAL-1311):** ahead of routine re-reads, never ahead of the
critical ones above, and it fails rather than answer from a cut-off list. A fill re-reads only its
own exchange's orders and owes a full re-read within 60 s; do not drop that one, nothing else
re-reads the other builder exchanges' orders on a healthy socket. See the README, same place.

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

**Every non-exempt perp order that opens or increases carries the builder, whatever
`maxBuilderFee` says (TEAL-950).** Hyperliquid itself refuses an order whose builder
the user has not approved at that rate (`Builder fee has not been approved.`, mainnet
2026-12-21), so an account added before the add-account gate, a revoked approval or a CLI
account can no longer open fee-free. Do not reintroduce "attach only when approved" for an
opening order: that read was the hole. **A trader is never blocked from reducing risk** (lead
decision, TEAL-950 item 5): an action whose every row only reduces (perp `r`;
`placement_builder`) carries the builder only when `builder_approved` is `Some(true)`, so
reduce-only, close, TP/SL, Auto SL, enforced-risk stops and protective restores go out
fee-free rather than refused. The builder is per ACTION, so `batch_class` splits reducing rows
from opening ones only when the two decisions differ; an approved account batches as before.
**Spot never needs the approval** (lead decision, TEAL-950): Hyperliquid takes the builder fee
only on spot sells, and selling a holding is the spot form of closing, so every spot action,
buy or sell, merged into the perp account or on the standalone spot venue, carries the builder
only on a confirmed approval and is never refused or gated for a missing one. The standalone
spot venue does not read the approval at all, so its orders carry no builder (as the TS
reference); a merged spot pair follows the perp account's approval read.
Placements never read or wait on the approval. **A cancel-then-replace amend whose
perp replacement opens still needs it**: that replacement would be refused only after the source
is cancelled, so unless `builder_approved` is `Some(true)` it asks for a fresh read beside its
sizing read (a read issued from a reply callback is revoked), waits for it within the amend's
own bound, and is refused unsent if the approval is still unconfirmed. A reducing replacement (a
reduce-only or positional stop or TP move) is never gated; a closing-side TP/SL that is not
reduce-only and carries a size classifies as opening, by its wire `r`. The wait ends 250 ms before the amend's bound so the
refusal names the approval, not an expired amend. A page with no account address reads the
approval after the amend's role read resolves one (`builder_after_role`). **With no way to
read it at all** (a vault saved with no applicationId) the amend is `ApprovalRead::Unreadable`
and goes through ungated: the venue decides, and its refusal reopens the banner. No path may
depend on an approval read it cannot issue. A source VENUE_STATE confirming the approval
releases the wait, and the venue's own `Builder fee has not been approved.` refusal sets
`builder_approved` to `Some(false)` (held like an own read), so a revoked approval is re-read
before the next opening amend. The startup read and VENUE_STATE `[1, builder]` stay for that,
for the reducing decision, and for page engines pinned before this change,
which still decide placements from it.

`Options::skip_builder_fee` (the registry's resolved builder-fee decision)
settles `builder_approved` as refused at construction: no action carries `builder`, no
`maxBuilderFee` read is issued (startup, recheck or amend), nothing waits on the
approval, and a frame source's VENUE_STATE approval is ignored.
`tests/trading.rs` checks builder omission on exempt taker orders and restoration on the
same order when exemption is off (TEAL-571).

A market order is an `Ioc` limit at the 5% price cap, never `Gtc` (TEAL-1057): it fills what the cap
allows, the venue cancels the rest and nothing rests. A no-match row fails the command with
`MARKET_UNFILLED`. The venue answers a partial fill as plainly `filled`, so `notice_partial_fill`
compares `totalSz` with the size sent and raises `order.partially_filled`, which every host shows as a
warning. Its fields (`orderId`, `symbol`, `side`, `amount`, `filled`) reach apps as the second argument of
`warning`; other notices with that code have no fields and stay text alone.
An attached bracket keeps its legs at the full size after a partial entry (live 2026-12-22).
The cap is measured from mid (spot) or mark (perps), so a book whose best price is further away
refuses a market order. `isMarket` triggers carry no `tif` to set.

**A partial stop must still be worth $10 when it fires (TEAL-1424).** Hyperliquid tests it at the market price of that
moment, so one that fires as price falls needs $11.12 at its trigger and any other $10.10; one that closes the whole position has no
minimum. `trading/small_stop.rs` is the one check and `trading/small_stop_watch.rs` tells the trader when a position
outgrows a resting stop; neither changes the trader's order. Table and rules: README "Small stops and take profits".

**A setting nothing can be signed with is named, never corrected (TEAL-1452).** `setup_problem.rs` judges the vault
and the private key exactly as signing does, so an account that signs is never named. Change both together, and
`invalidAccountField` in safe-cex with them. No message may carry any part of the key. README "A saved setting
nothing can be signed with".

**Referral code (`ensureReferrer`, capability `referrer`, perps only, Rust engine only: the
legacy TS venue never set it).** It is a signed write no user asked for, so `trading/referrer.rs`
holds four rules; do not relax one without the lead.
- **Positive proof only.** It sends only when the bootstrap `referral` read (chained after
  `userFees`, so startup never holds a third ancillary read) returned an object whose
  `referredBy` key is present and `null`. A missing key, a non-object, a failed, refused or
  unanswered read is `Referral::Unknown`/`Unread`: never a send. Standalone spot reads no
  fees, so it reads no referral and does not advertise the capability. The proof covers the
  configured address (`referrer_master`), while `setReferrer` acts on the signer's master
  account; where those differ and that master already has a referrer, the venue refuses it
  ("Referrer already set") and nothing is overwritten.
- **Never ahead of a user write.** The venue answers `"pending"` until the read has settled and
  the trade queue has been idle for `QUIET_MS`; hosts ask again (safe-cex `ensureReferrer`,
  the server's `algos::ensure_referrer`, both bounded). It is enqueued only into an empty queue,
  with its own 2 s bound (`referrer::TIMEOUT_MS`): a user write arriving while it is out waits
  at most that plus the domain's 334 ms write gap, once per engine. A write the engine retires
  itself (a 5xx it seals) restarts the quiet window too (`retired_unstamped`, stamped in
  `finish_deferred_commands`), so a caller's retry never waits behind the referral. The server's
  ask goes through `algos::venue_answer`: a pre-dispatch refusal settles it NotSent at once (asked
  again within the tries, never resent once sent) and a lost answer ends at the backstop limit.
- **Silent.** Every outcome is quiet: no rejection report (`report_trade_failure`), no
  `order.outcome_unknown` (the engine's `background_write` mark, and the venue's own report is
  skipped for a job with `result`), no order reconcile, no credential evidence and no Warn.
  Each outcome logs once per engine at Info, never Warn: `referrer.set`, `referrer.unset` with
  HL's own words for any proven refusal (listed or not), `referrer.unconfirmed`, and a failed
  `referral` read as `request.failed`. None reaches the user.
- **Only where it is ours to set, signed by our own key.** `referrer_eligible` is the one gate
  every host reaches: skipped for vaults, sub-accounts (`userRole` subAccount), testnet,
  public, frame-fed engines, any second call in one engine, and any engine whose signer is not
  local (`Cx::signs_locally`: false for a COSIGNED link, a browser `remoteSigner` or
  `payloadSigner`), which also never reads the record. No device is ever asked to sign it.
  Bootstrap marks such an engine `Referral::Deferred`; once it signs for itself (a COSIGNED
  account upgraded in place to DELEGATED) the first ask issues the read and answers
  `pending`, so the code is still set once. The server counts only its real asks toward its
  30 tries; either host logs one Info line, naming no account, when its tries run out.
  The device statement still admits only `{type, code: "TEALSTREET"}` with no vault
  (`statement::derive`), and the server holds the resident signer while it asks and sends the ask
  under the resident's command authority (TEAL-872), so a mode switch waits until it settles.
- **Per engine, not per wallet.** Two engines on one wallet (two tabs, LOCAL plus the box) may
  each send once; HL's atomic "Referrer already set" makes the extra one a silent no-op.

HL's three proven refusals are `REFUSALS`, all Rejected: a wallet HL does not know yet is not
an auth failure and is retried by the next account start (one signed write per start until it
deposits, accepted). On mainnet 2026-12-22 HL evaluated an agent-signed setReferrer against the
master (refused: already set); the success path is covered offline only.
