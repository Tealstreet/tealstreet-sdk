# Box farthest-bracket fold (TEAL-837, TEAL-657 row 5)

Before a governed opening, the client host reads the trader's `enforced_risk_farthest_brackets`
record, folds the opening's stops into it and waits for the acknowledgement
(`apps/web/src/order/enforcedRiskGate.ts` `beforeSend`, TEAL-465). A resident running an
automated opening does the same through a web route for the boxes (REALTIME_EVENTS_v1 §14).
This page is the contract between the box (`sdk-rs/hosts/server/src/farthest_brackets.rs`,
`automation::fold_brackets`) and that route (NX).

## When the box asks

For every automated order opening (not reduce-only) that enforced risk governs, after the market,
allowlist, size, cap and risk checks, once the resident's algo port is known to be there, and
before the work is handed to it. Closes and reduce-only orders never ask. A governed chase start is
refused `bracketUnacknowledged` (`unsupported` in the journal): the web host's algo starts skip the
fold but still decide on the record the page holds, and this route cannot read one for a chase yet.

- The opening's non-reduce-only rows must share one market and one side (`buy` → `long`,
  `sell` → `short`). Every `stopLoss` they carry must be a finite positive number. The box folds
  the farthest of them: the record keeps only the farthest, so folding it equals folding each.
- An opening without a stop still makes the round trip, as a read (`price: null`), so the decision
  always sees the record (until TEAL-835 reads first; see "Nothing to fold").
- Anything the box cannot read this way refuses the opening rather than sending it unfolded.

The opening goes only once every label answered. Any other outcome refuses it `notSent` with
reason `bracketUnacknowledged`, as an unacknowledged fold refuses it on the client host; an
envelope or intent already dead before the request is refused `expired`. After the answer
(`automation::admit_governed`) the box checks again, since the round trip can use most of the
envelope's life: the envelope's expiry and the intent's age (`expired`), the drain (`draining`),
that the account is still DELEGATED, not returned to a Cosigned choice meanwhile (`noSession`),
and the router fence (`fenced`).

**Not reachable yet.** The enforced-risk interim (TEAL-656, `automation::risk_gate`) refuses every
governed opening (`enforcedRiskOn`) before this step. The step runs once TEAL-835 sizes governed
openings down instead of refusing them. TEAL-835 then owns:

- **Ordering: read, decide, fold, decide again, send.** The web host decides on the records it
  already holds (`readFarthestBrackets`), then `beforeSend` loads and folds, then decides again in
  `refuse` mode and refuses if the size or stop changed. The box holds no records, so TEAL-835
  first sends a read-only request (`price: null`) for the same intent, decides on its answer
  (which picks the stop, Auto SL's included), then sends the fold, which this step already does,
  and decides again on `Folded`. The route allows one read and one fold per intent (below).
- **The planned stop.** It folds the planned stop or Auto SL stop as the web host does: it puts that
  stop on the order before this step, or passes it in. The web host folds the planned stop whenever
  no part already carries it.
- **Governed, per market.** The step's condition today is the account-level `enforced` flag of the
  interim's report. TEAL-835 replaces it with the per-account, per-market decision
  (`isEnforcedRiskGoverned`: overrides and exemptions).
- **Chases.** The box refuses governed chase starts. To admit them, the route must also take a
  read for a chase envelope and the box must send it.
- **Nothing to fold.** When TEAL-835's decision leaves no stop to fold, it skips this step's
  request: its own read already answered, and a second read would be a different body.
- **Both sides.** Every answer carries both sides for every label: `Folded::farthest` for the
  opening's side and `Folded::opposite`, read and never folded, for the other, as the web host
  loads both before deciding.

## Request

`POST` to `TEALSTREET_FARTHEST_BRACKET_URL` (https; http only for loopback; no redirects) with
`Authorization: Bearer <TEALSTREET_FARTHEST_BRACKET_TOKEN>`, the per-box bearer.

```json
{
  "envelope": "<base64, exactly as the router sent it to /proof/automation/dispatch>",
  "signature": "<base64, exactly as the router sent it>",
  "symbol": "BTCUSDT",
  "side": "long",
  "price": 90000,
  "labels": ["Main", "Phone"]
}
```

- `envelope` and `signature` are the dispatch's own, forwarded unchanged.
- `symbol` is the resolved market. `price` is the stop to fold, or `null` to read only.
- `labels` is every label the box knows for the account (`Account::known_labels`: its name, its
  holders' labels, and those kept after they left and through retention). The route cannot match
  a label to the envelope's `accountDigest`; it takes the box's labels under the envelope's owner
  only, as it takes the box's bearer.
- Bounds: 1–32 labels of 1–256 UTF-16 units each, a symbol of 1–128, a finite positive price.
  These are the existing route's bounds as zod counts them (UTF-16 units). The box checks them in
  characters (Rust host code carries no UTF-16 emulation), so a label with astral characters can
  pass the box and be refused by the route; either way the opening is refused, never asked for a
  subset.

The box waits at most 5 s (the web host's fold timeout), never past the envelope's `expiresAtMs`
or the intent's 10 s life, whichever ends first.

## What the route must check

The signed pair is the same body that runs an order on `/proof/automation/dispatch`, so the route
holds it with the same care:

- **Bearer.** It is one of the boxes'.
- **Signature.** The envelope verifies exactly as on the box (`teal-656-automation-dispatch.md`:
  Ed25519 over `tealstreet/automation-dispatch/v1\0 || envelope bytes` with the router's key).
- **Expiry.** `expiresAtMs` is in the future by the route's clock. Its upper bound allows a few
  seconds of skew between Vercel and the router (the box enforces 10 s on its own clock).
- **Owner.** It reads and folds only under the envelope's `owner`, never one from the body.
- **The envelope is well formed.** `v` is 1 and the envelope's top level has no unknown field, as
  on the box. Inside `action` the route reads only `kind`, `side` and `reduceOnly`, so a new action
  field the box accepts never refuses a fold.
- **The action is an opening.** `action.kind` is `order` with `reduceOnly: false`, and `side`
  matches the action's (`buy` → `long`). When signed `limits.symbols` is present, `symbol` is in it.
- **The price is not bound to the action.** The box folds the stop after the resident resolved and
  tick-rounded it, a relative stop resolves only on the box, and TEAL-835 adds planned and Auto SL
  stops. The route checks only that it is finite and positive. A fold only widens the record, so
  a holder of a valid envelope and a box bearer can, once per intent, widen the envelope owner's
  record on one side for any market (only signed `limits.symbols` narrows it) under up to 32
  labels, to any price. That pins those budgets until the trader clears them; it never loosens one.
- **Single use.** A given `intentId` gets at most one read-only request (`price: null`) and one
  fold, recorded in a store shared across the route's instances (a table or KV, kept until
  `expiresAtMs` plus the skew allowance), not in memory. A repeat of a byte-identical body must be
  answered: the box never retries, but its pooled HTTP client may resend a request whose idle
  connection died. A repeated fold may fold again (the version rises, nothing else changes). Any
  other body under the same `intentId` is refused.
- **Nothing persists the body.** No log, trace or error report stores it: within its 10 s it
  would run the order again on a box.
- **Fold only.** It never clears.

## Answer

`200` with two records per label, in request order. First comes the request's side, as
`fn_fold_enforced_risk_farthest_bracket` (fold) or `fn_read_enforced_risk_farthest_bracket` (read)
returns it. Then comes the other side, always read. The RPCs return only price and counters, so the
route echoes the identity each record answers, and the box checks it:

```json
{ "records": [
  { "account": "Main", "symbol": "BTCUSDT", "side": "long", "price": 85000, "version": "7", "generation": "0" },
  { "account": "Main", "symbol": "BTCUSDT", "side": "short", "price": null, "version": "0", "generation": "0" }
] }
```

A read of an absent row answers `price: null, version: "0", generation: "0"`, as the existing
GET does. A row the trader cleared may hold `price: null` with positive counters; a fold over it
answers the folded price (`LEAST`/`GREATEST` ignore null). A fold RPC that returns no row (no
owner) is a non-200. Prices go out as JSON numbers at full float8 precision. The RPCs take one row
per call: the route makes the labels' calls in parallel, or the box's 5 s budget goes to 32 round
trips to the database.

The box accepts the answer only when every record meets all of these:

- it names its label, the symbol and the side;
- its `version` and `generation` are canonical decimal bigints (digits, no leading zero, within
  the signed 64-bit range), as Postgres prints them;
- its `price` is null or finite positive;
- after a fold, the request side's record has a non-null price and at least as far as the price folded (a fold only
  widens), and its `version` is positive.

Anything else leaves the opening refused:

- another status;
- a missing, extra, reordered, foreign or nearer record;
- a malformed body, or one over 128 KiB;
- a timeout or a transport error.

`Folded::farthest` and `Folded::opposite` are the farthest prices across the labels for each side,
or `None`.

A fold whose opening is then refused (a later check failed, or the answer did not verify) leaves
the record wider than the orders resting, as it does on the client host. The record only widens,
so that errs toward a tighter risk budget, never a looser one.

## Labels the box keeps

A device whose label never joined this box keeps its own record unfolded, and its gate does not see
the automation's stop, as two labels never share a record today (§14).

Labels are read once, before the request: a label a holder attaches during the round trip is not
folded for this opening, as one attached just after it is not.

`departed_labels` only grows while the resident lives, so a renamed account keeps folding under
its old name too. A stale label's record can then govern an account that later takes that name
until the trader clears it. Past 32 labels, every governed opening refuses `bracketUnacknowledged`
(`tooManyLabels` in the journal) until the resident is rebuilt. Both effects err toward a tighter
budget.

## Measurement

Each ask writes one `order audit` journal line (`origin: automation`) beside the dispatch's.
It carries the dispatch line's own `user`, `account` and `venue` plus:

- `op: automation.bracketFold`, `triggerId`, `intentId`;
- `fold` (true when it folded a stop, false for a read) and `labels`;
- a timeout clipped to the envelope's or intent's remaining life is `timeout` (refused
  `bracketUnacknowledged`); only an envelope or intent already dead before the request is
  `expired`;
- when answered, `round_trip_us` (request sent to answer read); otherwise `cause`
  (`unconfigured`, `noLabels`, `tooManyLabels`, `expired`, `timeout`, `transport`, `status` with
  `status`, `malformed`, `unsupported`);
- `elapsed_us` for the whole step.

The fold fields add no label, market or price.

## Obligations

- **NX (the route):**
  - mint, store and rotate the per-box bearers (none exist yet);
  - hold the router's public key (`TEALSTREET_AUTOMATION_DISPATCH_PUBLIC_KEY`) on Vercel;
  - create the single-use store, a production schema change if it is a table;
  - fold under the envelope's `owner` as the same auth0 `sub` that `generateSupabaseAccessToken`
    writes as `user_id`, so the client host reads what the box folded;
  - accept the receipt reasons `bracketUnacknowledged` and `expired` in the router's closed list;
  - verify, check and answer as above;
  - exempt the route from the zone's catch-all challenge like the other box-to-web routes.
- **Boxes:** provision `TEALSTREET_FARTHEST_BRACKET_URL` and `TEALSTREET_FARTHEST_BRACKET_TOKEN`
  before TEAL-835 lets a governed automated opening through. Without them every governed opening
  refuses `bracketUnacknowledged`.
- **TEAL-835:**
  - replace the interim refusal of governed openings with the crate's decision, run before this
    step and again on its answer;
  - fold the planned stop or Auto SL stop;
  - measure the round trip on a live account.
