# Widget device contract (realtime events v1, §19 D1)

What the iOS widget and its app do with the hub (news-gateway). The **shapes are
not restated here**: they are the Rust types in [`src/v1.rs`](src/v1.rs), and
TypeScript generated from them is in
`packages/safe-cex/src/generated/events/` (`WidgetClientFrame.ts`,
`WidgetServerFrame.ts`, `WidgetSummaryV1.ts` and their imports), with
`fixtures/WidgetSummaryV1.json` beside them: every widget state serialized from
Rust, for the Swift decoder's test. This file is
the behaviour around them. Design: `docs/plans/REALTIME_EVENTS_v1.md` in
tealstreet-next, §9.4 (widget adapter), §10.3 (budget), §18 (privacy), §19 D1.

## Registration (app, on the gateway socket)

- Send `widget.register` after `rpc.auth` succeeds on every authed gateway
  socket, and again whenever its push token, accounts or privacy report change.
  The server answers `widget.registered` or `widget.error`.
- `widgetId` names one app installation: 32 lowercase hex, random, generated
  once and kept by the app. It is the registration's identity; the push token is
  not (it is null before iOS 26 and rotates).
- `pushToken` is the WidgetKit push token (iOS 26+, delivered to the widget
  extension by `WidgetPushHandler`), lowercase hex, or null.
- `accounts` are `{digest, venue}` pairs, at most 64, in display order. `digest`
  is the Phase 0 account join's `accountDigest` from the box's
  `account-signing-mode` acknowledgement, 64 lowercase hex; `venue` is the
  account's exchange id. The summary names an account no box has reported yet
  with this venue; once a box reports it, the box's venue is shown. Labels never
  go to the server; the widget maps digests to labels itself.
- `privacy` is the device's report (below).
- The server checks every frame with `WidgetClientFrame::validate` and answers
  `widget.error` `invalid` when it fails.
- **Caps.** One socket registers at most 16 widgets; past that a new `widgetId`
  answers `widget.error` `rate_limited` (re-registering one already on the
  socket still works, and a new socket starts again). One login holds at most
  64 unexpired registrations across devices; at that cap a new `widgetId`
  registers and the least recently kept one is revoked, as a reinstall leaves
  its old `widgetId` behind until it expires. A revoked credential reads 401;
  an evicted app recovers by registering with `newCredential: true` on its next
  foreground. A socket may also send 60 widget frames a minute, past which
  they answer `rate_limited`; `widget.unregister` is exempt, so a sign-out is
  never refused by it.

## The widget credential

- **It is a widget-only read credential, never the session or proxy token.** Its
  only use is `GET /widget/v1/summary`. It holds no exchange key and cannot trade.
- `widget.registered.credential` is non-null only when one was minted: on the
  first registration of a `widgetId` for this login, after the `widgetId` moves
  to another login, or when the frame set `newCredential: true`. It is shown
  once; the server keeps only its SHA-256. Store it in the App Group for the
  extension. A null credential means keep the one you have; if you have none,
  register with `newCredential: true`.
- **Revocation.** `widget.unregister` (send it on sign-out, while the socket is
  still authed) deletes the registration, its push token and its credential. A
  registration of the same `widgetId` by another login revokes the previous
  login's credential (owner change). Minting a new one revokes the old one.
  `widget.unregister` reaches only registrations made on the same socket (a
  stale socket must not remove a newer registration). An unregister sent on a
  socket that never registered that `widgetId` answers `widget.unregistered`
  without deleting anything, and any other reply (`unavailable`, or
  `rate_limited` from a hub that predates the exemption above) means it was
  not completed. In both cases fall back to the bearer `DELETE` below.
  **Simplest rule: on sign-out, always send the bearer `DELETE` too.**
  A revoked credential reads 401.
- **Sign-out without a session** (the socket already dropped, or offline):
  `DELETE /widget/v1/credential` with `Authorization: Bearer <credential>`
  revokes that credential and its registration. Send it from the app's sign-out
  path whenever `widget.unregister` could not be sent; it answers 204, and 401
  for a credential already revoked. A **503** means the hub could not complete
  it (a store failure, or no capacity within 8 s; sign-outs have capacity of
  their own, so summary traffic cannot cause it): retry it, since the
  credential stays live until a revoke succeeds or it expires.
- **Every credential expires 30 days after the last authed `widget.register`
  that kept it.** That bounds every revocation the server never heard (an
  uninstall, an offline sign-out, an iOS before 26 with no dead-token signal):
  the app re-registers on every authed socket, so an app in use never sees it.

## The read (widget extension)

`GET https://news.tealstreet.io/widget/v1/summary` with
`Authorization: Bearer <credential>`, from the timeline provider and after a
push reload. The answer is `WidgetSummaryV1`.

- Accounts come back in registration order, each with its `freshness`:
  `fresh`, `delayed` (show its rows as of `observedAt`) or `unknown` (no data
  since the hub started). **Flat only when `fresh`, `positions.loaded` and
  `positions.rowCount == 0`**; anything else with no rows is Delayed or Unknown,
  never "no positions" (§8).
- `amounts` is null when privacy mode is on for this device (`privacyMode:
true`, server-side, below) or when the box sent no amounts. Show `****`, never
  zeros. `positions` (symbols and sides) is always T0 and always shown.
- Totals are the box's (`Totals`): one currency, or `USD` for a mix of USD
  stablecoins, else null.
- Errors: **401** revoked, expired or unknown credential (fall back to the
  app's snapshot until the app registers again), **429** over 30 reads a minute,
  or more than 2 reads in flight for one credential or 4 for one login,
  **503** the hub cannot answer yet. Every widget instance on a device shares
  one `widgetId` and credential, so the extension must share one in-flight
  read across its instances (a push reload that starts a read per instance
  would have its third refused). Treat any non-200 as unreachable and keep
  the app snapshot's rule: whichever value is newer by its own `observedAt`.

## Privacy mode (§18)

- **No fallback shows amounts while the device's privacy mode is on**: not the
  app snapshot after a non-200 (401 included), and not a cached summary. Mask
  cached amounts when rendering, or clear them when the privacy change is
  applied; either way the snapshot and `observedAt` rules above still hold.

- The device reports its active profile's `trade.privacyMode` and a SHA-256 of
  that profile's name: inside `widget.register`, and as `device.privacy` at
  connect and on every change, so a change applies before its debounced
  settings save lands.
- The server treats privacy mode as on for the device when its report says on,
  when that profile's saved value says on, or when it cannot read either. It
  then drops every amount from this device's reads (and from its other
  on-screen consumers).

## Push (iOS 26+)

- The hub sends WidgetKit reload pushes straight to APNs: `apns-push-type:
widgets`, topic `io.tealstreet.mobile.push-type.widgets`, body
  `{"aps":{"content-changed":true}}`. A push carries no data; the reload's read
  gets it.
- Budget: each registered `widgetId` has one bucket of reload tokens. It earns
  one every 36 minutes (40 a day), holds at most 3 and starts full. Every push
  spends one, and nothing bypasses the bucket. Re-registering or a new push token
  keeps the bucket; an unregister, an owner change or a hub restart starts a full
  one.
  - These spend a held token at once, or go when the next token is earned if none
    is held:
    - a position opening or closing;
    - privacy mode turning on while the widget may still show amounts;
    - a known account view losing its amounts for any other reason, such as the
      box sending none;
    - an account's view going from unknown to known with positions in it, such as
      the first one after registering.
  - Any other change, uPnL included while privacy mode is off, waits until the bucket is full, so it never
    spends the reserve kept for opens and closes. With changes always waiting,
    that is one push every 36 minutes; after opens and closes have spent the
    reserve, it is longer.
  - A push carries no data, so a waiting change is never stale: the reload reads
    the latest summary. A quiet book is refreshed by the widget's own timeline
    policy, not by pushes.
- A token APNs calls dead deletes its registration's push token; the app's next
  `widget.register` restores it.

## Rollout

Until the hub serves these, `widget.register` answers `widget.error` with code
`unavailable` and the read answers 503. A mobile build that registers ships
after the hub does (§16).
