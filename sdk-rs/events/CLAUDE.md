# tealstreet-events

The ONE definition of realtime events v1 (`docs/plans/REALTIME_EVENTS_v1.md` in
tealstreet-next): the account envelope (§6.1), both planes' catalogs (§5.2,
§6.3) and the widget's device contract (§19 D1). Sam, 2026-12-15: no dual
implementations, so nothing restates these types by hand.

- **Consumers get generated copies.** `tests/generated.rs` writes the
  TypeScript into `packages/safe-cex/src/generated/events/` (web, and mobile
  through its NX sync) and fails when the committed files drift:
  `UPDATE_EVENTS_TS=1 cargo test -p tealstreet-events --test generated`.
  It also writes `fixtures/WidgetSummaryV1.json` there, one serialized case per
  widget state, for decoders that cannot import TypeScript (the widget's Swift
  `Decodable` decodes every case in its host test). Add a case there, never by
  hand. And it writes `accountDigest.ts` (`isAccountDigest`) from
  `ACCOUNT_DIGEST_HEX_LEN`, the constant `valid_digest` reads, so the web's
  digest check is not a hand-kept regex. `AccountJoinV1` is the box's
  `account-signing-mode` join field; the box serializes it into that ack.
  news-gateway compiles a copy of `src/v1.rs` with every
  `#[cfg_attr(feature = "ts", ...)]` line removed; NX's drift test owns that
  copy (§20 item 5: a copy, not a path dependency, because a path dependency
  must be copied into all five llt Dockerfiles).
- **Keep `src/v1.rs` self-contained**: `serde`, `serde_json` and `sha2` only
  (news-gateway already depends on all three), and every
  TypeScript attribute on a single `#[cfg_attr(feature = "ts", ...)]` line of
  its own. A multi-line one would survive the gateway's strip. TypeScript that
  needs more than a derive goes in `src/ts.rs`, which the gateway never copies.
- **Additive within v1** (§6.6): add kinds and optional fields; consumers ignore
  unknown kinds (`AccountBody::Unknown`, hidden from TypeScript), and a new
  required field or a renamed spelling is a v2.
- **The catalog is one list**, `account_catalog!`: each kind's tag, T0, T1 and
  push-only section expand into `AccountBody` (the wire body), `StoredBody`
  (T0 only), `AccountKind` and the maps between them. Add a kind there, and
  give it a row in `AccountBody::is_stored` (§6.3's Stored column).
- **Each lane has its own type, so a leak cannot compile** (§6.5, §18).
  `AccountEventV1` (owner and T1) is the link and ingest type only;
  `StoredEventV1` (`stored()`) has no T1 and no push section, so amounts and
  fill tokens cannot reach `account_events`; `ConsumerEventV1`
  (`for_consumer(show_amounts)`) has no `owner` and no `push`. The push
  section (a fill's tokens) is a field of `AccountEventV1` alone, which the
  push adapter reads; it is not in the catalog body, so no projection of the
  body can carry it. Both envelopes' `Debug` print
  only id and kind, no T1 type derives `Debug`, and `T1`'s own prints only its
  state, so `{:?}` cannot log an amount. `StoredEventV1` prints id and kind
  (never `owner`), and the widget frames print `<redacted>` for the bearer
  credential and the push token. Do not add a derived `Debug` to a type that
  holds an owner, an amount or a credential.
- **Kind groups come from the catalog.** `AccountKind::is_risk` is the
  `risk.` namespace of the catalog spelling, so a new `risk.*` kind is covered
  by every rule that reads it (`clientPresent`) without a second list. The shared fields are `EventMeta`,
  declared once.
- **`stop.refused` (TEAL-1318) is a resting stop or take profit the venue refused as it
  triggered**, never one it refused when placed and never one that opens a position. Its reason is
  ours (`STOP_REFUSED_REASONS`), never the venue's text, which reaches phones. A kind or reason a
  hub does not know is refused there and nobody is told: **the gateway ships first**, always. Its `stop` is
  `pair` when the venue refused a stop and target in one order without saying which triggered: never send the
  stop for it, or the trader believes the price reached their stop. A `stop` newer than the reader is `unknown`
  and keeps its alert, but only for a reader that has `StopKind::Unknown`.
- **`event_id` is the one id construction** (§6.4): the box's
  `host_notify::notification_id` calls it, the hub mints `hostLost` with it,
  and the router reproduces its pinned test vector in TypeScript.
- **`validate` is the one check**: producers run it before sending, the hub at
  ingest. It admits the router's owner of 512 UTF-16 units and every venue spelling the
  gateway accepts today (`lighter-robinhood`). A reason code is camelCase
  with at most three digits and a letter outside a-f, so an id cannot pass as one. `WidgetClientFrame::validate` is
  the same for the device frames: the gateway runs it, not a check of its own.
- **`sum_upnl` is the one summing rule** for rows and accounts: one currency,
  or the USD stablecoin class reported as `USD`; anything else is null.
- **The event link's frames are here too** (§7, §8): `BoxFrame` (`hello`,
  `events`, `state`, `gap`, `epoch`, `writers`) and `HubFrame` (`ack`, `interest`, `slow`, `replay`,
  `pages`; any other type parses as `Unknown`, which the box ignores). Box and hub only, so no
  TypeScript; `tests/link.rs` pins every spelling. `interest` names its owner,
  an account digest or `*`, one state kind, `cadenceMs`, `t1` and `leaseMs` (0
  withdraws); naming both selectors, neither, or a selector as null does not
  parse. A link
  `state {envelope}` must carry `stream`, and a per-account one its `epoch`
  (`box:boot:n`, `valid_epoch`) and a non-null `ownerEpoch` (missing reads
  null). The structured epoch binds only box-made link frames
  (`state`, `gap`, an `events` batch); a v1 envelope elsewhere keeps any id
  as its epoch, as NX's fixtures send. An `events` batch skips kinds this build does not
  know rather than refusing their siblings (§6.6). A gap's
  `id` hashes owner, account, epoch, `fromSeq` and its revision
  (`LinkGap::new`). An `epoch` frame's `id` hashes owner, account, epoch and its
  per-epoch `revision` (`LinkEpoch::frame_id`); `endedAt`, `end` and `clean` are
  present exactly when it is `ended`, and `clean` is false only for a `fence` or
  `signerFailure` end listing jobs. `jobs` is capped at `MAX_EPOCH_JOBS` with the
  true `jobCount`. `writers` (TEAL-1248) names the accounts whose stops the
  box places, by owner and the opaque `lease` key their pages use, with the `covers` it
  places: repeated every `WRITERS_REPEAT_MS`, never acked, at most `MAX_WRITERS` a frame, and
  an empty `covers` ends it at once. An entry with `asks` is a box that cannot place its stops
  now; the hub answers it in `pages` with what the page holding that lease places and
  `expiresInMs`, at most `MAX_PAGE_HOLD_MS`. Frame `Debug` prints no owner and no amount.
- **Restated enums, each pinned.** The gateway's copy needs nothing from this
  workspace, so four enums restate another crate's and a test pins each in both
  directions (a variant added or removed on either side fails to compile, a
  respelling fails the comparison): `OrderType`, `OrderSide` and
  `PositionSide` against `safe-cex-types` (`tests/generated.rs`), and
  `KeyReasonClass` against the box's `InitRefusalReasonClass`
  (`hosts/server/src/envelope.rs`). `FillVerb`, `AlgoType` and `ShutdownCause`
  were the box's v0 `host_notify` vocabulary; since Phase 3 the box emits these
  directly (TEAL-655).
