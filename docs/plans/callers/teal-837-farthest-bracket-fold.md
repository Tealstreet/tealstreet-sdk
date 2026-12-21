# Box farthest-bracket fold (TEAL-837, TEAL-657 row 5)

Before a governed opening, the client host folds each stop into the trader's
`enforced_risk_farthest_brackets` record and waits for the acknowledgement
(`apps/web/src/order/enforcedRiskFarthestBrackets.ts`, TEAL-465). A resident running an
automated opening does the same through a web route for the boxes (REALTIME_EVENTS_v1 §14).
This page is the contract between the box (`sdk-rs/hosts/server/src/farthest_brackets.rs`)
and that route (NX).

## When the box folds

Only for an automated opening that enforced risk governs, after the market, allowlist, size, cap
and risk checks and before the order is handed to the resident's algo port. It folds the
`stopLoss` of each order that is not reduce-only, guarding the side the order opens (`buy` folds
`long`, `sell` folds `short`). An opening that carries no stop folds nothing and costs no round
trip.

The opening goes only once every fold is acknowledged. Any other answer refuses it `notSent` with
reason `bracketUnacknowledged`, as an unacknowledged fold refuses it on the client host.

**Not reachable yet.** The enforced-risk interim (TEAL-656, `automation::risk_gate`) refuses every
governed opening (`enforcedRiskOn`) before this step. The fold runs once TEAL-835 sizes governed
openings down instead of refusing them; its decision reads the records the fold returns
(`Folded::farthest`).

## Request

`POST` to `TEALSTREET_FARTHEST_BRACKET_URL` (https; http only for loopback; no redirects) with
`Authorization: Bearer <TEALSTREET_FARTHEST_BRACKET_TOKEN>`, the per-box bearer.

```json
{
  "envelope": "<base64, exactly as the router sent it to /proof/automation/dispatch>",
  "signature": "<base64, exactly as the router sent it>",
  "folds": [{ "account": "Main", "symbol": "BTCUSDT", "side": "long", "price": 90000 }]
}
```

- `envelope` and `signature` are the dispatch's own, forwarded unchanged. The route verifies them
  as the box does (`teal-656-automation-dispatch.md`: Ed25519 over
  `tealstreet/automation-dispatch/v1\0 || envelope bytes`, the router's public key), refuses an
  envelope at or past `expiresAtMs`, and folds only under the envelope's `owner`. It never takes an
  owner from the body.
- `folds` is every bracket under every label the box knows for the account
  (`Account::known_labels`: its name, its holders' labels, and those kept after they left and
  through retention), label-major. The route cannot match a label to the envelope's
  `accountDigest`; it takes the box's labels under the envelope's owner only, as it takes the box's
  bearer. At most 32 labels; the box refuses rather than fold a subset.
- `account` is 1–256 characters, `symbol` 1–128 (the resolved market), `price` finite and
  positive: the existing route's bounds.
- Fold only. The route has no clear, and must refuse any other operation.

The box waits at most 5 s (the web host's fold timeout), never past the envelope's expiry.

## Answer

`200` with one record per fold, in request order, as `fn_fold_enforced_risk_farthest_bracket`
returns it, plus the identity it folded:

```json
{ "records": [{ "account": "Main", "symbol": "BTCUSDT", "side": "long", "price": 85000, "version": "7", "generation": "0" }] }
```

The box accepts it only when every record names its fold's identity, carries a finite positive
price at least as far as the price folded (a fold only widens), a positive decimal `version` and a
decimal `generation`. Anything else (another status, a missing, reordered or nearer record, a
malformed body, more than 64 KiB, a timeout or a transport error) leaves the opening refused.

A fold whose opening is then refused (a later fold failed, or the answer did not verify) leaves
the record wider than the orders resting, as it does on the client host. The record only widens,
so that errs toward a tighter risk budget, never a looser one.

## Measurement

Every fold writes one journal line beside the dispatch's: `op: automation.bracketFold`, `folds`,
then either `labels` and `round_trip_us` (request to parsed answer) or `cause`
(`unconfigured`, `noLabels`, `tooManyLabels`, `expired`, `timeout`, `transport`, `status` with
`status`, `malformed`), and `elapsed_us` for the whole step. No label, symbol or price enters it.

## Obligations

- **NX (the route):** verify the per-box bearer and the envelope as above; call the fold RPC with a
  token for the envelope's owner only; answer as above; exempt the route from the zone's catch-all
  challenge like the other box-to-web routes.
- **Boxes:** provision `TEALSTREET_FARTHEST_BRACKET_URL` and `TEALSTREET_FARTHEST_BRACKET_TOKEN`
  before TEAL-835 lets a governed automated opening through. Without them every governed opening
  with a stop refuses `bracketUnacknowledged`.
- **TEAL-835:** replace the interim refusal of governed openings with the crate's decision, which
  reads `Folded::farthest`, and measure the round trip on a live account.
