# Native exchange server

The Rust replacement for NX `services/exchange-server`. It goes live on Vultr
before the hard cutoff at 2026-11-02 00:00 UTC.

The design is a hybrid. It keeps today's `wss /account` JSON envelope, so the
web hosted client changes only how it decodes store data. Each account runs on
the native `FrameServer` engine actor (`hosts/native/src/server.rs`). Store data
travels as SCXF frames inside `msg`. Trading uses the existing `callMethod` op
names.

Owners. Comment in your own section, and don't edit anyone else's.

| Area                                              | Owner               | Where                                              |
| ------------------------------------------------- | ------------------- | -------------------------------------------------- |
| Server binary, envelope, sessions, accounts, HTTP | claude-fe7lgm       | `hosts/server` (crate `safe-cex-exchange-server`)  |
| FrameServer runtime account API                   | claude-fe7lgm       | `hosts/native/src/server.rs`                       |
| Remote signer (sign-req / sign-res provider)      | claude-4yjlw0       | `hosts/server/src/signer.rs`                       |
| Routing plan resolution                           | claude-m26ps4       | `safe_cex_native::routing::resolve`                |
| Web hosted client (frame decode)                  | claude-19pt8s       | NX `hostedFrameClient` / `ExchangeServerWorker.ts` |
| Docker images and GHCR workflows                  | codex-mxb4mq        | SDK Dockerfiles, NX workflows                      |
| Candle server                                     | see its own section | `hosts/candle-server`                              |

## Packaging (pinned for codex-mxb4mq)

- **Crate:** `safe-cex-exchange-server`, at `sdk-rs/hosts/server`. It is a workspace member, but not a default member.
- **Binary:** `exchange-server`. Build it with `cargo build --release --locked -p safe-cex-exchange-server --bin exchange-server`.
- **Listen:** `0.0.0.0:${TEALSTREET_PORT:-23456}`. HTTP and WebSocket share this one port.
- **Readiness and liveness:** `GET /health`.
  - Returns 200 with `{"ok":true,...}` when ready, and 503 with `{"ok":false,...}` otherwise.
  - Healthcheck: `curl -fsS http://127.0.0.1:${TEALSTREET_PORT:-23456}/health`.
  - It goes 200 once the listener is bound and the account threads are running. No venue I/O is needed for it.
- **Runtime files:** none.
  - TLS uses rustls with the bundled webpki roots, and the edge terminates client TLS.
  - CA certs in the image are harmless but not required.
- **Signals:** SIGTERM starts a graceful drain. Clients get a `1001` close, and accounts are disposed. The process exits within 10s.
- **Logs:** JSON lines on stdout. Warn and above go to stderr as well.
  - `attached <name> (<exchange>) <mode> client <id> socket <id> session <prefix>`: an account joined a session.
  - `first full data sent <name> client <id>`: that client's first snapshot went out. Every
    re-snapshot is a new client, so a held account's line names a later client than its `attached` line.

### Image contract (codex-mxb4mq)

The SDK Dockerfiles build from the repository root and install native binaries
only into a Debian slim runtime running as UID/GID 65532. Exchange publishes as
`ghcr.io/tealstreet/exchange-server-native`, port 23456; candle publishes as
`ghcr.io/tealstreet/candle-server-native`, port 23457. Both use `GET /health`.
Candle's `candle-cache-owner` is installed beside `candle-server` after a separate
Cargo invocation, preserving engine/cache JSON feature isolation.

This mirror's `docker-exchange-server-native.yml` and
`docker-candle-server-native.yml` build on push to `master` only, publish
`sdk-<mirror sha>` to GHCR, and keylessly sign the exact pushed digest. Nothing
publishes `latest`; the Vultr boxes run digest pins. They require GitHub OIDC
issuer `https://token.actions.githubusercontent.com` and the exact certificate
identity of this mirror's workflow (the monorepo's `*-server-rust.yml` signers
were deleted 2026-11-07):

- Exchange: `https://github.com/Tealstreet/tealstreet-sdk/.github/workflows/docker-exchange-server-native.yml@refs/heads/master`
- Candle: `https://github.com/Tealstreet/tealstreet-sdk/.github/workflows/docker-candle-server-native.yml@refs/heads/master`

Images do not contain credentials and the workflows do not deploy hosts.

## Environment

| Variable                                                                        | Default        | Meaning                                                                                                                                                                                                                                                                 |
| ------------------------------------------------------------------------------- | -------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `TEALSTREET_PORT`                                                               | `23456`        | Listen port                                                                                                                                                                                                                                                             |
| `TEALSTREET_BOX`                                                                | unset          | Stable display / Sentry box label, e.g. `exchange-01`; never router ownership identity                                                                                                                                                                                  |
| `TEALSTREET_ROUTER_BOX_ID`                                                      | unset          | Opaque canonical ID from router `BOXES`, e.g. `01`; required to enable enforcement, exact heartbeat `box` match                                                                                                                                                         |
| `TEALSTREET_ROUTER_LEASE_MS`                                                    | `90000`        | Full lease in milliseconds (20000–3600000); asserted ownership may extend at most half this duration                                                                                                                                                                    |
| `TEALSTREET_ROUTER_LEASE_ENFORCE`                                               | `0`            | `0` records shadow ownership only; `1` enforces expiry and parks algos, with missing users fenced immediately unless an explicit enable grace is active                                                                                                                 |
| `TEALSTREET_ROUTER_LEASE_ENABLE_GRACE_UNTIL`                                    | unset          | Optional absolute Unix-millisecond deadline for the first enforcement flip only, typically now + 90000; unset or past grants no grace, and restart never extends the deadline                                                                                           |
| `TEALSTREET_ACCESS_TEAM_DOMAIN`                                                 | unset          | Bare `<team>.cloudflareaccess.com` host for release-proof JWT verification; no scheme, port or path                                                                                                                                                                     |
| `TEALSTREET_ACCESS_AUD`                                                         | unset          | Hexadecimal Access application AUD for `/proof/*`; either missing/invalid value disables Access-authenticated proof, heartbeat and interruption-header handling and logs once at startup                                                                                |
| `TEALSTREET_AUTOMATION_DISPATCH_PUBLIC_KEY`                                     | unset          | Base64 of the router Worker's 32-byte Ed25519 automation dispatch key; unset or malformed refuses every `/proof/automation/dispatch` with 503 `unavailable`                                                                                                             |
| `TEALSTREET_DELEGATED_SLEEP`                                                    | `0`            | `1` ends an unattended DELEGATED account the box has no job for after ten minutes and erases its key; `0` only counts them in `/health`. `DELEGATED_RETENTION.md` (TEAL-1581)                                                                                           |
| `TEALSTREET_FARTHEST_BRACKET_URL`, `TEALSTREET_FARTHEST_BRACKET_TOKEN`          | unset          | The web app's box fold route and this box's bearer (TEAL-837). Unset or invalid refuses every governed automated order opening with `bracketUnacknowledged`; checked at the first one, not at startup. Contract: `docs/plans/callers/teal-837-farthest-bracket-fold.md` |
| `TEALSTREET_IDLE_RELEASE_TTL_MS`                                                | `20000`        | Idle-release lease in milliseconds; operator drains never expire                                                                                                                                                                                                        |
| `TEALSTREET_BOX_LEASE`                                                          | `off`          | `shadow` records what one lease for the whole box would have done, and decides nothing                                                                                                                                                                                  |
| `CONNECT_REGION`                                                                | unset          | Region label. Routing uses it for `proxyRegion` defaults; it also appears in `/health` and logs                                                                                                                                                                         |
| `TEALSTREET_RELEASE`                                                            | unset          | Image revision shown in `/health` and as the Sentry `release`; whitespace and placeholder values (`undefined`, `null`, `unknown`) are omitted                                                                                                                           |
| `TEALSTREET_BOX`                                                                | unset          | Stable Sentry `server_name` and `box` tag (for example `exchange-01`); no hostname fallback                                                                                                                                                                             |
| `EXCHANGE_SERVER_SENTRY_DSN`                                                    | unset          | Native error capture (`src/telemetry.rs`); Sentry is off when unset                                                                                                                                                                                                     |
| `REDIS_URL`                                                                     | unset          | Optional. Not used in v1; it is accepted so that today's compose files keep working                                                                                                                                                                                     |
| `TEALSTREET_ENGINE_THREADS`                                                     | number of CPUs | Account actor threads (see Runtime)                                                                                                                                                                                                                                     |
| `TEALSTREET_DELEGATED_RESIDENTS_PER_USER`                                       | `64`           | Positive integer cap on each user's live, retained and pending DELEGATED residents                                                                                                                                                                                      |
| `TEALSTREET_DELEGATED_RESIDENTS_PER_BOX`                                        | `4096`         | Positive integer cap on the box's live, retained and pending DELEGATED residents                                                                                                                                                                                        |
| `FLOWSTACK_JWKS`                                                                | unset          | The second token issuer's keys (see Authentication), `{"keys":[{"kty":"RSA","kid","n","e"}]}` on one line; unset refuses its tokens, an invalid list or Tealstreet's own key in it refuses startup                                                                      |
| `TEALSTREET_FLOWSTACK_ACCOUNTS_PER_BOX`                                         | `20`           | Positive integer cap on the accounts all `fs:` users hold on the box together                                                                                                                                                                                           |
| `TEALSTREET_FLOWSTACK_ACCOUNTS_PER_APP`                                         | `5`            | Positive integer cap on the accounts one Flowstack app's users hold on the box                                                                                                                                                                                          |
| `TEALSTREET_FLOWSTACK_ACCOUNTS_PER_USER`                                        | `2`            | Positive integer cap on the accounts one `fs:` user holds on the box, kept below the app cap unless that is 1                                                                                                                                                           |
| `TEALSTREET_FLOWSTACK_EXCHANGES`                                                | `hyperliquid`  | Comma-separated venue ids `fs:` users may open accounts on; an id this server does not host refuses startup                                                                                                                                                             |
| `TEALSTREET_DIAGNOSTIC_BUILD`                                                   | `0`            | `1` enables `diagnostic:server-health` frames for verbose clients                                                                                                                                                                                                       |
| `TEALSTREET_HOST_NOTIFY_URL`, `TEALSTREET_HOST_NOTIFY_TOKEN`                    | unset          | AGT-37 host notification lane to the gateway; unset URL is off. The token is required with the URL, and `TEALSTREET_BOX` (else `TEALSTREET_ROUTER_BOX_ID`) names the box. See `DELEGATED_RETENTION.md`                                                                  |
| `TEALSTREET_DELEGATED_ORDER_FRAMES`                                             | `0`            | Startup opt-in for hosted venues' `order.*` frames: `0` disables, `1` enables only with compiled protocol support and hosted signing/origin support; other nonempty values refuse startup                                                                               |
| `TEALSTREET_RESIDENT_AUTO_STOP`                                                 | `1`            | Startup switch for the DELEGATED resident's Auto SL maintainer (TEAL-835, "Resident Auto SL" below): on by default, `0` off; other nonempty values refuse startup. Writes only once a client reports its whole risk policy                                              |
| `TEALSTREET_SHARED_FEED`                                                        | unset          | `bybit=shadow` or `bybit=on`, comma separated per exchange: its accounts share one public connection ("Shared public feeds"). Unset or `off`, each has its own. A value that cannot be read counts as unset, with one error line in the log and `sharedFeed: "misconfigured"` in `/health` |
| `TEALSTREET_RISK_POLICY_URL`                                                    | unset          | The web app's risk policy route, https. It needs `TEALSTREET_RISK_POLICY_TOKEN`, a key for this alone, since it can read any user's settings. Unset, the server learns a policy from clients alone; set without the key, or to an address that is not https (or loopback http), the same, with one error line in the log and `riskPolicyRead: "misconfigured"` in `/health` ("The server reads the policy itself")                                                      |
| `TEALSTREET_GRID_STARTS`                                                        | unset          | Startup switch for starting, resuming and restoring grids: only `1` allows them, until traders can start grids, when the default goes back to on; other nonempty values refuse startup. A running grid is left alone: a drain pauses those                              |
| `EXCHANGE_ALERT_SLACK_WEBHOOK_URL`, `EXCHANGE_ALERT_CRITICAL_SLACK_WEBHOOK_URL` | unset          | Deferred past cutover. Accepted and ignored                                                                                                                                                                                                                             |

The production image compiles the `delegated-order-frames` feature but keeps its
runtime switch off. Change the container environment and drain/restart the same
image to change activation; this is not a hot-reload control. A restart drops
sockets and memory-only delegated copies, so accounts require fresh admission
and handover. Existing LOCAL/COSIGNED calls and the delegated legacy method path
are independent of this order-frame switch.

`GET /capabilities` and `/account/capabilities` expose
`transports.accountWorkerWebSocket.delegatedOrderFramesV1` from that same runtime
control. The box never advertises `delegatedOrderLedgerV1`; only the router owns
that capability. Hosts must discover both per connection before passing a ticket
to the outbox. See [order-frame activation](../../../docs/plans/callers/delegated-order-frames.md#rolling-activation)
for deployment ordering and rollback.

`delegatedActivationScopeV1` retains Sam's 2026-11-11 activation minimum: place
and reduce-only close. Amend, venue cancel, cancel-all and nuke report the same
runtime availability as `delegatedOrderActionsV1`/`delegatedFullWriteActionsV1`,
gated by the selected venue's generic hosted eligibility. They remain optional
for activation; this metadata changes neither admission nor legacy method rules.
Hosts query `?exchangeName=<joined venue>` on either capabilities route.
The action scope is computed for that venue, not a representative venue.
`delegatedVenueV1` echoes the selection; missing, unsupported or unhosted
selections advertise no actions. SDK activation checks that the echoed venue
matches its admitted connection. The per-user `DELEGATED` flag
belongs to the admitting host; there is no same-named server environment flag.
The existing runtime frame switch and router-ledger proof remain necessary.
Legacy unsupported DELEGATED method calls return `DelegatedActionUnavailable`
before native handoff. LOCAL/COSIGNED retain their existing action translation.

`TEALSTREET_WORKERS`, `TEALSTREET_GATEWAY_PORT` and `TEALSTREET_HEALTH_PORT`
belong to the Bun gateway and have no meaning here. One process serves all
connections.

The native binary writes JSON logs and, when `EXCHANGE_SERVER_SENTRY_DSN` is
set, sends Sentry events (`src/telemetry.rs`). Its identity rules match
`packages/service-telemetry`, which the Bun gateway and exchange workers use.
The release is the runtime `TEALSTREET_RELEASE` image revision, omitted when
unset, and never the literal `undefined`. Image OCI revision labels are
external metadata, not process environment variables. Box identity comes only
from `TEALSTREET_BOX`; missing or invalid labels are omitted. Events omit
`region` because `CONNECT_REGION` can be a legacy routing default rather than
the box location. The SDK infers no host, release or environment.

What it captures:

- panics, through a panic hook that captures without flushing (a caught panic
  on an engine thread never waits on Sentry), sending the code location and
  never the payload;
- `Log::error` conditions: drain and break-glass deadlines, router-lease
  fencing with running algos, a failing signer, and algo shutdown deadlines;
  zero-running fences are journal-only info, including paused/pending-only work;
- the native host's account start failures and venue, relay and HTTP-tunnel
  transport failures, through `safe_cex_native::report`. Each account's
  transport is built `with_venue`, so its failures carry `venue` beside `kind`
  and `target` (host and route, never a URL). The shared HTTP-tunnel socket
  pool serves many venues and reports none. A transport failure also carries
  closed `cause` (from the transport's own wording, e.g. `tunnel_closed`,
  `timeout`, `http_5xx`) and, for a request, `route` (`direct`, `proxy`,
  `tunnel`) and `endpoint_class` (the engine request class). It groups by
  kind + route + cause for a request and kind + host + cause for a socket open:
  venue and request class are tags, so one tunnel condition is one issue whose
  venue split shows in its tags. The throttle key still includes `target`, so
  each venue host and route sends its own sample. Transport failures are sent
  at warning level (the engine retries them) except `proxy_auth`, our own proxy
  refusing our authorization, which stays an error. Until this grouping, the
  fingerprint was kind + target, so one tunnel condition became one issue per
  venue host (EXCHANGE-SERVER-A7, AA, AD, AC, B2, AX and AP).

Other warnings are not sent.

Every event is rebuilt from an allowlist:

- a fixed summary per condition, never error text or a venue payload; a
  transport failure's summary appends its closed cause and route or host;
- a scrubbed fingerprint and exception type;
- stack frames' function, module, file, line and column only;
- tags `service`, `box`, `kind`, `error_kind`, `venue_code`, `venue`,
  `target`, `route`, `endpoint_class` and `cause`;
- `user.id` and tag `user_id` from the account's captured, verified proxy-token
  `userId`, identical to the web Sentry authentication subject. This explicit
  identity is never an account label, key digest, credential or token. Only the
  ID is retained: no email, username, IP address or arbitrary SDK user scope;
- extras `user_tag` (a hash, never the user ID) and
  `suppressed_since_last_event`; `router_lease.fenced` additionally allows unsigned
  numeric `running_jobs`, `paused_jobs` and `pending_work` from the pre-disposal
  work snapshot, never job IDs or payloads.

Private startup, admission and transport diagnostics carry that immutable owner
separately from log labels, through deferred HTTP preparation and socket opens.
Only the trusted report capture supplies identity, through a private, thread-local
context matched to that event ID and consumed synchronously by `before_send`.
The scope copy and final event discard the reserved `_verified_user_id` extra;
serialized extras and SDK user fields never supply ownership. Nested captures
restore their caller's context, and returning or unwinding clears it. Shared
public transports, process-wide errors and panics stay unattributed; they never
borrow an SDK user scope. Journal labels retain their existing hashed user IDs.

Account names, URLs with their query, auth headers, key-shaped strings and
payloads do not leave. Events are throttled to one per fingerprint per 60 s
and 30 per minute overall, tracking at most 500 fingerprints. They are sent
from Sentry's transport thread through a bounded queue that drops when full.
The only flush is the guard's at shutdown, bounded to 2 s, so telemetry never
blocks or fails a trading path.

## HTTP routes

- **`GET /health`:** `{ok, uptime, release, region, connections, accounts, engineThreads, remoteSigner, riskPolicyRead, typedOutcomes}`. `riskPolicyRead` is `on`, `off` or `misconfigured` and never changes `ok`. `remoteSigner` and `typedOutcomes` carry aggregates only: no account, symbol or key ever appears here. `typedOutcomes` is described under "Order audit stage timings". `delegatedSleep: {on, slept, unattended, idle, jobs}` counts the DELEGATED accounts nobody is connected to: those without a job, those with each job (one can have several), and how many were put to sleep since the process began (`DELEGATED_RETENTION.md`).
- **`GET /metrics`:** Prometheus text, on-box only like `/admin/*`, counts only. So far the reads of the risk policy: `exchange_server_risk_policy_read_state{state}`, `exchange_server_risk_policy_reads_total{result="ok"|"failed"}` and `exchange_server_risk_policy_unread_accounts`, the accounts whose settings could not be read for a minute ("The server reads the policy itself"). And the shared feeds: `exchange_server_shared_feed_sources_lost_total`, and per exchange `exchange_server_shared_feed_{accounts,compared_total,different_total,not_current_total}` ("Shared public feeds").
- **`GET /capabilities` and `GET /account/capabilities`:** the same JSON as `getExchangeServerRuntimeCapabilities()`, with `"runtime":"rust"` added.
- **`OPTIONS`** on the three routes above returns 204 with the existing public CORS headers.
- **WebSocket upgrade:** accepted on `/` and on `/account`.
  - Query parameters: `proxyToken` (alias `token`), `resume`, `resumable=1`.
  - Without a token, the socket is an unauthenticated public-data socket.
  - An invalid or expired token gets a 401 before the upgrade. If it names Flowstack as its issuer, the socket opens and closes at once with 1008 `Access token refused` instead, because a browser cannot read a 401. Nothing else is sent or read, no session or account exists, and it counts against the box's connections and Flowstack's share until it is gone. Other tokens keep the 401: Tealstreet's own page takes an open socket as signed in and sends what it held back.
- **`POST /proof/automation/dispatch`:** the router DO's automation dispatch (TEAL-656, REALTIME_EVENTS_v1 §13.2b). Access-checked like every `/proof/*` route, and the body must also carry the router's Ed25519-signed envelope. It acts only on an existing DELEGATED resident found by owner and account digest and only on the exchange the envelope names, never constructing, reviving or renewing one. Contract: `docs/plans/callers/teal-656-automation-dispatch.md`.
- **Any other request:** 426 if it is not a WebSocket, otherwise 404.

## Drain and roll

A box is drained before a restart, so no Hosted session is dropped and no
chase or TWAP is cut short. `scripts/roll.sh` runs the whole roll on the box.

- **Admin routes:** `POST /admin/drain`, `POST /admin/drain?now=1` (break-glass) and `POST /admin/undrain`.
  - They answer only a loopback peer whose request carries no proxy header (`cf-connecting-ip`, `cf-ray`, `cdn-loop`, `x-forwarded-for`, `x-real-ip`, `forwarded`); anything else gets 403. cloudflared dials the port from loopback, so the peer alone proves nothing.
  - Each answers `{drain: "off"|"waiting"|"now", algos: {chases, twaps}}`; break-glass adds `settled`.
- **`/health` while draining:** 503 with `ok:false` and `draining:true`, so the load balancer pool fails over. `algos: {chases, twaps}` counts the chases and TWAPs on this box, parked accounts included. A stopped chase counts until its cleanup ends, since that may still need a signature; a paused TWAP counts too.
- **The moved close:** `4100` with reason `draining: reconnect`. It means this box is going away and the page should reconnect.
  - A join/re-snapshot racing an account deliberately stopped for an active drain may send the original `op:error` frame with optional `data[1].reason: "moving"`. This marker requires the native account handle's first disposal cause plus an active drain for its user or this box. Native disposal/termination and host cleanup share a one-time cause record; a later holder release cannot relabel an earlier stop or crash. Old clients still receive the same first error argument.
  - Break-glass disposal never marks a planned move; its `forceToast` algo notices are unchanged and still flush before 4100.
- **While waiting:** a socket whose accounts run no chase or TWAP gets the moved close when the drain starts, and again as each algo ends. A socket with a running algo stays until those algos end, and one whose account has a server-run order, edit or cancel out stays until it is answered. The drain never stops a chase or TWAP. It pauses every grid at once, since one never ends by itself: the levels are cancelled, the position and its stops stay, and a socket waits only until those cancels are answered.
  - A shutdown waits for those answers too, within the algo host's 10 s limit; one still unanswered is reported unknown and never sent again.
  - An `init` from a user with no account on this box gets the moved close. A user already here (a second tab, a resume) is still accepted.
  - A moved socket releases its accounts instead of parking them: its page is reconnecting elsewhere.
- **Unheard algo outcomes:** chase/TWAP ends and algo notices a device missed are replayed only from this box's memory (30 min, `hosts/server/CLAUDE.md` "Algo outcome notices"). A restart, drain or router-lease move to another box loses them; a device away then reads its chase as lost.
- **Break-glass:** sticky force intent is published before any cleanup await and excludes planned-move classification until explicit undrain. It stops every account through the SIGTERM path. Each live page gets the algo host's own stop notice ("Chase on X stopped: the server is restarting."), and the cancels settle while browsers can still sign. Only then does every socket get the moved close, with the stop notice flushed first.
- **`roll.sh [--now] [--ceiling SECONDS] [--unit NAME] [ADMIN_URL]`:** drains, then polls `/health` until no chase or TWAP runs. The ceiling defaults to 1800s; past it the script fails and leaves the box drained. It then runs `systemctl restart exchange-server`, waits up to 120s for `/health` ok, and undrains. `--now` uses break-glass instead of waiting.

### Rolling a TWAP owner change (AGT-192)

The canonical-identity release changes the native TWAP owner on every hosted
venue except Bybit: from the bare user ID to the actor digest
(`docs/plans/callers/hosted-account-identity.md`, "Rolling this change"). A TWAP
row saved by one build is not restored by the other, so that release rolls, and
rolls back, only with zero TWAPs on the box being restarted. There is no
dual-owner path.

**Pre-roll check.** On the jump box (`ssh jumpbox`; the fleet trusts only its key,
and `ssh -J` or host aliases do not reach the boxes), for the box about to roll
(forward or back), immediately before rolling it:

```bash
twap_preroll() { ssh -n -o BatchMode=yes -o ConnectTimeout=8 "root@$1" 'curl -sS --max-time 10 http://localhost:23456/health' | jq -e '.algos.twaps == 0'; }
twap_preroll <private address of the box>   # exchange-01, then exchange-02 before its own roll
```

The boxes' private `10.20.0.x` addresses are `exchange-roll`'s `BOX_IP` map in
the monorepo's `infra/tofu/jumpbox/exchange-roll.sh` (see `infra/tofu/CLAUDE.md`,
"SSH: the fleet trusts only the jump box"); they are not repeated in this mirror.

Roll a box only when its check prints `true` (exit 0). `false`, or an unreadable
body, means do not roll it. The deployed build cannot tell owners apart, and on the
old build every non-Bybit TWAP is owned by a bare uid, so this count (Bybit and
paused TWAPs included) is an upper bound. If users keep starting TWAPs, drain the
box first (new starts are refused, nothing running stops) and re-check. Never end
TWAPs to reach 0 during this release: no `roll.sh --now`, no `force` or `cancel` at
the roller's cap, and no `/admin/user-drain/force`. Those stop TWAPs that a page
would later restore on a box running the other build.

What it cannot see: a TWAP interrupted earlier (break-glass, crash, user-drain
force) whose row survives only in a browser. After the roll the owner fence skips
that row, places nothing, and the page gets the forced error toast "TWAP <symbol>
not restored: persisted TWAP owner or generation does not match"
(`session/tests/delegated_restart.rs`, `tests/algo_ops.rs`). So 0 means no live
TWAP on the box is orphaned, not that every saved row restores. Web restore must
also carry the box's owner unchanged (NX #10363, AGT-215) before this release.

### Per-user drain (psmp2r-1)

These routes move one user while `/health` and everyone else keep serving. All
admin requests below use POST and the existing on-box `admin_peer` check, with
no forwarded headers. JSON bodies are bounded to 2 KiB. Never send them through
the public router. Only the on-box inventory response contains raw user IDs;
new drain logs contain `user_tag` only.

| Path                       | JSON body                                                | Result                                                                                                                                                                                                                                                                                                                                                                                                                                |
| -------------------------- | -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/admin/user-drain/start`  | `{userId, capMs?, protectResidents?, rebalanceAttempt?}` | Install an admission latch and return the summary below. Default cap 1,800,000 ms; accepted range 1–86,400,000 ms. Repeating start returns the same drainId and original cap. `protectResidents` is described under Resident movement guards; `rebalanceAttempt` selects the create-only start below.                                                                                                                                 |
| `/admin/user-drain/status` | `{userId}`                                               | Current summary, including users with no socket and parked algos. Does not start a drain.                                                                                                                                                                                                                                                                                                                                             |
| `/admin/user-drain/cancel` | `{userId, drainId}`                                      | Remove that exact latch and return status. Stale/missing ID, an in-progress force, or sockets already committed to close returns 409.                                                                                                                                                                                                                                                                                                 |
| `/admin/user-drain/force`  | `{userId, drainId}`                                      | Explicit break-glass for that user only; return summary plus `settled`. Stale/missing ID or another force in progress returns 409.                                                                                                                                                                                                                                                                                                    |
| `/admin/users`             | none                                                     | `{users:[{userId,userTag,liveSockets,hasRunningAlgo,runningJobs,rebalanceStartToken,drain}],rebalanceStartV1,bootId}` sorted by userTag. `rebalanceStartToken` is null while a latch exists (create-only starts below). `drain` is the same summary as status, or null. Includes idle parked accounts, parked jobs, live sockets and installed latches. More than 4096 inventory entries returns 503, never a partial roll inventory. |

The summary is `{userTag,drainId,state,capMs,elapsedMs,hasRunningAlgo,algosDone,
pendingStarts,runningJobs,liveSockets,released,closeCode:4100}`. `drainId` and
`capMs` are null when off. States are `off`, `waiting`, `capped`, `forcing`,
`closing`, `drained`. Each running job is `{accountName,kind:'chase'|'twap',id}`;
stopped chases still cleaning up and paused TWAPs count. `pendingStarts` also
conservatively counts outstanding EXEC continuations that may hand off an algo and TWAP slice placements whose row has already stopped.
It also counts server-run orders, edits and cancels sent and not yet answered.
`hasRunningAlgo` includes that pending work, even before it has a book row.

Starting the latch stops `chaser:start`, `twap:start`, `twap:resume`, `twap:state`
and `exec` immediately before actor dispatch. Queued but undispatched starts get
`ServerDraining`, `kind:venueUnavailable`, `outcome:notSent`; nothing is replayed.
Box drain uses the same admission refusal. Stop, pause, terminate, cleanup and
signing remain available. Nuke remains available while waiting/capped and is counted through settlement; once closing or force starts, a queued nuke is refused before dispatch. The dispatch fence includes synchronous job creation
and publication of its running-work snapshot, so admission cannot race an idle
proof. Already-running jobs continue, including through the resume grace.

Before the cap, observed completion of all the user's jobs and pending work
closes every one of that user's sockets with 4100, `draining: reconnect`.
An idle tab stays while another account or parked session of that user runs a
job. Closed sockets release rather than park their accounts. A latched user's
new sockets receive 4100 once jobs are done; they cannot restore schedules here.
The latch remains until explicitly canceled. Once closing is committed, cancel waits until all closing sockets have left (409 meanwhile); it cannot reopen admission under a pending 4100 handoff.

At the cap, `capped` keeps jobs, signing sockets and the admission latch intact.
It does not kill or move anything, even if completion is first observed later.
The caller must choose force or cancel. Force uses the existing algo stop,
notice and cancellation-settlement path, bounded to 25 seconds; disconnecting
its HTTP client does not abandon cleanup. Live pages receive stop notices
before 4100; parked pages retain them for the next init here. If work still
runs at the bound, `settled:false` reports it and leaves the latch in place;
there is no release proof. As with box break-glass, canceled/stopped algos can
leave uncertain resting venue orders: their notices tell the user to check.
`released` proves that no hosted algo remains, not that every venue order was
canceled or filled.

### Live release proof and placement handshake

`POST /proof/user-drain {userId,drainId}` is read-only and returns exactly
`{userTag,drainId,released:boolean,checkedAt}` (`checkedAt` is Unix milliseconds).
It never returns job lists, account names or the raw user ID. Unknown or stale
IDs return 200 with `released:false`. True requires the same installed latch,
`algosDone`, zero `pendingStarts`, and zero live sockets. An unlatched idle
observation or a 4100 close alone is not placement authority.

The edge must require the Cloudflare Access service-token policy. Independently,
the box verifies `Cf-Access-Jwt-Assertion`: RS256 signature against
`https://<TEALSTREET_ACCESS_TEAM_DOMAIN>/cdn-cgi/access/certs`, exact issuer
`https://<host>`, the configured AUD in `aud`, and unexpired `exp` (no leeway).
It checks `nbf` when present. Team config accepts only a bare single-label team
host under `cloudflareaccess.com`; URLs, paths, userinfo and ports are refused.
JWKS is refreshed after five minutes, beside the requests, with a 256 KiB/64-key bound,
a two-second HTTPS deadline, no redirects and one fetch at a time. Only a request that can't be
checked without new keys waits for it. **A failed refresh refuses
nobody:** the keys at hand stay in use for up to an hour, and it is tried again every
5 seconds. Every lease renewal passes here. Until January 2027 the keys ended after five
minutes, and one failed fetch refused every renewal for 30 seconds, where two in a row are
longer than a user's lease. An unknown kid asks at most once per 30 seconds. Keys older than an
hour, or none, fail closed. Invalid
JWTs get 403 without logging tokens. Proof requests allow a burst of 40 then
10/second per direct peer IP, with at most 1024 active source entries; all calls
through one cloudflared peer share that limit. Responses have `Cache-Control:
no-store` and no CORS. The public router must 404 both `/proof/*` and `/admin/*`.

Roll/rebalance sequence: start locally, retain drainId, poll until released,
then let the router obtain a fresh Access-authenticated proof from the source
box immediately before pin/apply. If capped, explicitly force or cancel. A
normal 1006 close cannot authorize moving parked jobs. Keep the source latch
installed throughout the placement decision; do not race cancel against apply.
After destination ownership is confirmed, the router's same-owner reconnect
path needs no transfer proof. The NX consumer is PR #8936. No endpoint transfers
algo state or replays writes, and no server deployment is performed by this PR.

### Stopping everything of one user

`POST /proof/user-stop {userId}` ends every chase, TWAP, grid and DELEGATED resident of that user on this box,
closes their sockets and answers `{stopped:boolean}`. It is the forced user drain under a latch of its own, which
is removed once their sockets have left, so the user can connect again. The answer does not wait for that. A drain
started meanwhile takes the latch over and keeps it. Resting orders and positions follow the
forced drain's rules. `stopped:false` means something still ran at the deadline: new starts stay refused while their
sockets are open, and a repeat goes on with the same stop. 409 means that the stop is still running or that another
latch is installed. Ask again in both cases; a repeat with nothing left answers true. A caller that disconnects does not abort it.
It uses the same Access verifier, request limits and no-store/no-CORS policy as `/proof/user-drain`, and the public
router must return 404 for it.

### Lazy owner moves and idle-release lease

Rebalancing is lazy: move on reconnect, unless capacity or urgency requires an
operator move. Every move uses the same admission gate and job-release decision;
urgency does not itself stop, park or cancel work. Only the existing explicit
force/settlement path may stop algos. Idle release only observes and fences.

`POST /proof/user-idle-release {userId,requestId}` uses the same fail-closed
Access verifier, request limits and no-store/no-CORS policy as `/proof/user-drain`.
The public router must return 404 for this path too. `requestId` is a
router-generated UUID per attempt. Under `User::state`, the same lock held by
`User::admit` through dispatch and `Running::refresh`, idle release checks jobs,
pending starts and live/pending sockets and installs the latch atomically.
An authenticated upgrade reserves a socket under this lock before returning 101;
it cannot slip between the idle check and latch installation.

A `return-home` ask has its own request budget (128 at once, 50 a second per peer). The
router sends one for each idle user, and every proof reaches the box from one peer, so on
the shared budget (40 at once, 10 a second) they would block the proofs a connect waits for.

After a `return-home` proof nothing ran here, so when the lease then ends it starts no
restore fence: a saved TWAP restores as it was saved. The mark for this is set under
`User::state` together with the latch, so it cannot land on a user who is already back. Two
things clear it: a private account that starts here (it takes a new permit), and a send by
an account still here that the lease allows. A refused ask and a `recovery` proof never set
it, and a fence from an earlier interruption stays.

`expectedBootId` is optional. If it names another process than this one, the answer is 409
`boot-changed` before anything is latched or spent. The router's exact bodies are in
`tests/data/idle-release-requests.json`; its code and that file change together.

Success is 200 `{userTag,drainId,released:true,checkedAt,expiresAt,bootId}`; `bootId` is
the process that gave the proof, as in `/health`. Refusal is 409
`{released:false,reason,checkedAt}` and changes no admission or job state. The
closed reasons are `live-socket`, `running-jobs`, `parked-jobs`, `pending-starts`,
`already-draining`, `request-spent`, `boot-changed` and, for `return-home`,
`delegated-resident`. Paused TWAPs and jobs held by a parked
session still prevent release. Positive work on a revoked lease or already lease-parked account
returns `parked-jobs`, including pending work before its actor publishes paused
rows. The idle-release route never invokes the park or cancel path. Its on-box
admission reservation is acquired before interruption-header authentication and
before HTTP 101, then held until `Session` owns the socket count, without a gap.
No job is stopped, parked, canceled or replayed by this route.

### User automations (TEAL-1581)

`POST /proof/user-automations {userId,present,revision}` uses the same Access verifier, request limits and
no-store/no-CORS policy as every `/proof/*` route. The router says with it that a user got or lost a
webhook or price-alert command. Contract: `DELEGATED_RETENTION.md`.

### Live Activity position read (TEAL-268)

`POST /proof/live-activity/position {userId,exchange,accountName,symbol}` serves
the router's Live Activity read (NX TEAL-267) behind the same fail-closed Access
verifier and request limits as every `/proof/*` route. It answers
`{status:"open",position:{side,size,entryPrice?,unrealizedPnl?}}`
or `{status:"unavailable"}`, never `flat`, with `Cache-Control: no-store`, and
logs nothing about the user or position.

**It is a pure read.** It never admits a client, holds or parks an account,
touches the DELEGATED 48 h retention clock, or starts, revives or restores
anything: it finds an existing account with `Registry::delegated_by_label` and
reads its store through the engine handle, with a one-second deadline.

**`open` is answered only for a DELEGATED account this box holds**, under that
exact user, venue and label, whose markets and positions have loaded, when a
non-zero net leg exists for the symbol. The label is resolved again in the
account's engine turn, at the same moment as the store read, so a label that
moved to another account while the read queued, and back, never answers for it.
A label naming two accounts of any signing mode is ambiguous, so a COSIGNED twin
never yields its DELEGATED namesake's position. Each label scan snapshots the
membership, holder-label and signing-mode generations before reading labels,
then verifies all of them after reading. Mutations advance their generation
under the corresponding lock. Resolution tries at most three scans;
continued mutation or any poisoned scan lock answers `unavailable` without
panicking on the engine task. Owner and venue filtering is unchanged. Everything
else is `unavailable`, including no open leg: `loaded.positions` does not prove every
venue row was kept (a rejected or dropped row leaves it set, TEAL-294), so the
route never infers `flat`, and a card with no position shows price only. A row
that cannot prove its size (non-finite contracts, or zero contracts with
notional left) is `unavailable` too. Account names are counted
in characters (at most 128), as the router and news-gateway count them.

Both timestamps are Unix wall-clock milliseconds, captured once with
`expiresAt = checkedAt + TEALSTREET_IDLE_RELEASE_TTL_MS`. A repeat of the same
`(userId,requestId)` while the idle latch lives returns the exact original proof,
including both timestamps; another requestId gets `already-draining`. It never
renews the lease. Expiry, cancel and operator takeover retain a requestId
tombstone for at least twice that attempt's original TTL after retirement.
A spent request returns 409 `request-spent`, with no new latch. History survives
idle-user pruning. Each user has 64 history slots, reserved at issuance; protected
IDs are never evicted to admit another attempt. A new attempt at capacity returns
429 without latching; live retries and spent-ID refusals still work. Expired
history is reclaimed, without refreshing its retention on a lookup.

The router accepts only a checkedAt within 5 seconds of its clock and an
expiresAt at least 5 seconds ahead. It must durably commit the new
owner before expiresAt minus 5 seconds; otherwise abandon the move and stay on
the owner. On an uncertain timeout, retry once with the same requestId to recover
the proof, then give up. Expiry bounds an orphaned latch to 20 seconds by default.

An expiry timer clears only its exact idle-release drainId, only with no live or
pending sockets. Admission also checks expiry, using the monotonic deadline as
well as wall time, so a clock rollback cannot extend a lease. A newer latch or
an operator drain is never cleared by that timer. Explicit admin cancel with the
same drainId still works after destination ownership commits; the router does
not require admin access. An operator start/force takes over an idle latch as a
permanent operator drain; ordinary operator drain behavior is unchanged.

## Router ownership lease and self-fencing

The frozen router/box interface is:

> Ownership is asserted per user by each owning user DO's alarm (every <=10 s, including parked users); there's no directory. POST /lease/router-heartbeat {box, issuedAt, users:[{userId, ownerEpoch, sequence, notAfter}]}, bounded batches, with the same Access service token + on-box JWT verification as /proof (public 404). Box rules: verify the authenticated box identity matches; reject stale or future issuedAt beyond the skew bound; per-user monotonic (ownerEpoch, sequence), so an older epoch/sequence never supersedes a newer accepted one; NEVER extend a user's lease past their notAfter; fence the user when now > notAfter (the box-side lease is notAfter itself, not a box-computed N/2); missing or uncertain state fails closed (fenced). Router side (ih35js, later): persist ownerEpoch/sequence and the max notAfter ever issued BEFORE sending; takeover first retires the sender epoch and stops old alarms, then waits past the max issued notAfter plus the skew margin, never trusting the last ACK. Constants I'm setting: clock-skew bound 5 s; notAfter = issuedAt + 45 s (TEALSTREET_ROUTER_LEASE_MS default 90000 means takeover is no earlier than ~50 s after the last issued heartbeat); heartbeat cadence 10 s. Unfencing needs a fresh valid assertion naming that user with a newer (epoch, sequence).

Contact means a valid authenticated assertion for that user, including users whose
sessions are parked. Socket absence, `/health`, and another user's heartbeat do
not renew ownership. The box verifies the Access JWT using the configured team
issuer/JWKS and AUD, then matches the body `box` exactly to `TEALSTREET_ROUTER_BOX_ID`. Missing or invalid
router identity causes a clear startup error with enforcement enabled; shadow
mode continues and reports `routerBoxId: null`. `TEALSTREET_BOX` is only a
display/Sentry label and is not an ownership identifier. The router
must return public 404 for `/lease/*`, as for `/proof/*` and `/admin/*`.

`POST /lease/router-heartbeat` returns
`{accepted, untracked, checkedAt, enforcing, graceUntil, bootId}` with Unix milliseconds,
plus `openAddresses` for some partner sessions (below).
`enforcing` is true only with enforcement on and no active explicit enable grace.
The ACK stays conservative for the whole submitted batch, including users whose
first heartbeat has already ended the missing-heartbeat exception. Users share
one optional absolute grace deadline. `graceUntil` is that active deadline, or
null when enforcement is off or grace is absent/over. There is no implicit
startup grace. The configured deadline is not extended on restart; grace expires
when either its wall-clock or monotonic deadline passes, and never reopens in
that process after a clock rollback.

`bootId` is a random UUIDv4 generated once per process at startup, shared by
`/health` and every heartbeat ACK. Both responses are `Cache-Control: no-store`.
The router binds enforcing evidence to the exact grant and current boot ID;
observing a different boot invalidates older evidence. Reconnecting to an owner
must force a new heartbeat rather than coalesce with an old ACK. No-proof
takeover remains disabled by default and must not be enabled until both the box
and router changes are deployed and re-reviewed. An ACK is not a release proof
and never replaces the persisted maximum-issued `notAfter` and skew wait.

### Hyperliquid stream addresses

Hyperliquid streams a limited number of accounts to one IP address (14 accepted, measured 2027-01-01) and refuses the
next. Requests do not count. So a box can send its accounts' streams out through the proxies, each with an address of
its own (TEAL-1517, `safe_cex_native::stream_addresses`).

- **`TEALSTREET_HYPERLIQUID_STREAM_PROXIES`:** comma-separated `ip:port` of the proxies this box may use. Empty: every
  stream leaves from the box itself, as before, and is only counted. Boxes do not coordinate, so no proxy may be in two
  boxes' lists.
- **`TEALSTREET_HYPERLIQUID_ACCOUNTS_PER_PROXY`:** 1 to 14, `10` by default, below Hyperliquid's limit because streams
  that just ended may still count there.
- **One account, one address:** all sockets of one Hyperliquid account leave from the same proxy while one is open.
  A new account gets the emptiest proxy. A full one takes nobody new.
- **The proxy cannot read the stream:** it passes the connection through, and the box checks Hyperliquid's certificate.
- **Refused by Hyperliquid:** that proxy takes nobody new for 5 minutes, and the account's socket opens again on
  another one. If none is left, the account stays out of date and its trader is told.
- **Proxy gone:** its sockets close, the next dial fails, it is passed over for 30 seconds, and the accounts come back
  on the others. An HTTP answer comes from Hyperliquid itself and closes no proxy.
- **An account with another socket open there** stays at that proxy and stays counted, whatever its failed socket met.
- **Every proxy with room passed over:** the one whose pause ends first is tried. Only full ones refuse a new account.
- **Spot** streams from `api.hyperliquid.xyz`, perps from `api-ui.hyperliquid.xyz`. The proxies' port leads to the
  latter for both: checked 2027-01-01, it serves the spot streams with the same data and a valid certificate.
- **`GET /health`, `hyperliquidStreams`:** `accounts` streaming now, `perProxy` in the order of the setting, `free`
  (null without proxies) and `refusals` since the start. Ten accounts on one address log a warning.

To switch it on, one box at a time:

1. Roll the proxies' port and allow only the boxes to reach it.
2. Check both hosts through the port, perps and spot, on every proxy in the box's list. Run this on that box:
   `python3 check-hyperliquid-stream-proxies.py <the setting's value>` (`scripts/`). It needs no account, changes
   nothing, and ends with an error if any proxy fails.
3. Set `TEALSTREET_HYPERLIQUID_STREAM_PROXIES` on that box and restart it. `/health` must show one entry per proxy.

### Open addresses of partner sessions

A reply to a heartbeat naming one user may also carry `openAddresses`: 1 to 8 lowercase
Hyperliquid account addresses that partner session has open on this box (`src/accounts/partner_accounts.rs`,
TEAL-1244). It is absent when there are none, for every user outside partner sessions, and for a
heartbeat naming several users, since the reply names no user. It says nothing about the lease:
a router that does not know the field ignores it, and one that does must accept a reply without it.
The router takes the app name from its own user id.

- **Which accounts:** private mainnet `hyperliquid` and `hyperliquidspot` accounts; one address open
  on both is listed once. Vaults are not listed.
- **When:** after the account has loaded its orders and positions, and Hyperliquid's
  `userRole` ties the proven signing key to the address: the wallet itself, the account its API
  wallet belongs to, or a sub-account of that account. It stays listed for 60 seconds after the
  account closes, so a visit shorter than a heartbeat is still seen.
- **Never on a session or trading path:** each account is checked in its own task, which holds it
  only weakly. Reads use their own HTTP client, one at a time and at least 10 seconds apart across
  the box, because they share the box's Hyperliquid request weight with trading reads. No answer,
  or a key Hyperliquid does not know yet, is asked again after 15 seconds, backing off to 5 minutes,
  while the account is open. A confirmed result is reused for an hour.
- **Memory only:** a restart starts empty and refills as accounts load again; the router keeps the history.

A batch contains 1–256 distinct users, user IDs at most 512 bytes,
and a body at most 256 KiB. Epoch and sequence are positive JS-safe integers.
Old or duplicate tuples never extend a grant; invalid assertions return 400.
A valid batch skips only assertions that cannot fit the inventory, returning
`untracked` beside `accepted` in the ACK; later existing users still renew.
An all-overflow batch returns 200 with `accepted:0` and a nonzero `untracked`.
The router's singleton renewal requires `accepted:1`, so overflow proves no grant.
Authenticated heartbeats use a per-user lease heartbeat budget. Each active lease
reserves one fresh renewal every ten monotonic seconds, independently of other
users and the shared reconnect allowance. Reservations live in the existing lease
records; replays, expired leases and rejected assertions cannot spend them.
Extra heartbeats allow a 40-assertion burst and ten assertions/s per user, under
a shared 1024-assertion burst and 102.4 assertions/s. The 4096 reserved renewals
and shared allowance total at most 512 assertions/s (`HEARTBEAT_RATE`). The named
`HEARTBEAT_BURST` is the 4096-lease cap plus the original 1024 reconnect allowance:
5120 assertions absorb one synchronized renewal for every slot while preserving
that reconnect burst. Extra traffic never postpones a reserved renewal. New users use
the shared allowance; a full inventory still reports `untracked` as above.
A valid mixed batch independently admits each user; rate-limited assertions do
not renew or increase `accepted`, and an entirely rate-limited batch returns 429.
Invalid batches still fail validation atomically before admission. Authentication
precedes user budgeting; refused requests use a separate bounded peer limiter
(1024-request burst, 512 requests/s) and never spend a user's allowance or the
proof endpoint's smaller allowance. There are at most 4096 tracked users;
capacity exhaustion refuses new private starts when enforced.
Expired entries with no socket, account or outstanding permit are reclaimed. Read-only socket
fence checks never register users: an unknown user follows explicit missing-user
grace below capacity, and is fenced whenever enforced at full capacity.
No raw user IDs are logged.

`POST /admin/router-lease/status {userId}` uses the existing on-box admin guard
and returns `userTag`, `enforced`, `wouldFence`, `fenced`, `ownerEpoch`,
`sequence`, `notAfter`, `generation`, `routerBoxId`, and `missingHeartbeatGraceMs`. It grants
no placement, renewal or write authority. Lookup does not register a user;
untracked users return 503 without changing inventory. Expiry uses both wall-clock
`notAfter` and a monotonic deadline so a clock rollback cannot extend ownership.

`POST /admin/router-lease/summary` accepts an empty body or `{}` under the
same on-box admin guard. It returns only
`{routerBoxId, enforced, enableGraceUntil, capacity, remaining, trackedUsers,
fencedUsers, wouldFenceUsers, liveWouldFenceUsers, liveUsersWithoutLease, checkedAt}`;
no user or account IDs.
`capacity` stays 4096; `remaining` is capacity minus the same snapshot's
`trackedUsers`. The existing lease tick and summary reclaim expired idle entries.
Sockets, private residents (including disconnected ones), and outstanding permit
references keep their records. High-water marks remain until both clocks pass
the last accepted assertion's full validity horizon: half the configured lease
plus the clock-skew allowance after receipt. This prevents an older captured
heartbeat from becoming valid again after pruning, including on wall rollback.
A record that issued account authority also preserves its existing 24-hour
restore fence after retirement; pruning cannot turn a forced-paused restore into
a normal restore. Unused and heartbeat-only records need no restore fence.
Count-only warnings report each 80% and 95% capacity crossing (3277 and 3892 users).
`wouldFenceUsers` counts the exact per-user `wouldFence` predicate, including
wall-clock and monotonic expiry, independently of shadow/enforcement mode.
`fencedUsers` counts the per-user actual `fenced` flag. Hosted users with private
accounts (including parked accounts) or authenticated sockets are deduplicated;
those with no lease record count as `liveUsersWithoutLease`, and those whose record
has `wouldFence` count as `liveWouldFenceUsers`. `wouldFenceUsers` still counts every
tracked record, so `wouldFenceUsers - liveWouldFenceUsers` is departed users: a user
who moved home to the other box keeps an expired record here. Pending authenticated
upgrade reservations count as sockets. Anonymous public data and drain latches
alone do not count as hosted activity. Reading the summary never creates lease
records for absent users. `enableGraceUntil` is the active explicit enable-grace
deadline only while enforcement is on, otherwise null. It uses the same
absolute/monotonic expiry predicate as the heartbeat ACK and never grants grace
on restart. Without an explicit active deadline, ungranted tracked users count
as fenced immediately in enforcement mode. Operators gate enabling on both boxes reporting
`liveUsersWithoutLease == 0 && liveWouldFenceUsers == 0`; departed records alone do not
block it. This is a current-state
snapshot, not an admission latch or takeover proof.

### Box lease (shadow)

`TEALSTREET_BOX_LEASE` is `off` (default) or `shadow`, which needs `TEALSTREET_ROUTER_BOX_ID`;
any other value stops the start.
Off, the routes below do not exist. **In shadow it decides nothing**: `src/box_lease.rs`
keeps its own state, nothing else reads it, and the per-user leases above stay the only
authority. It records what one lease for the whole box would have done, so that per-user
heartbeats can be replaced later on measured gaps.

- **Term.** The box names its lease term as `{bootId, term}`. `term` starts at 1 in each
  process and rises when the lease runs out. A lapse drops every placement, and nothing can
  renew or join an ended term.
- **`POST /lease/box-renewal`** `{box,lane,bootId,term,sequence,issuedAt,notAfter}`. `lane`
  is `alarm` or `cron`, two senders that know nothing of each other: each has its own rising
  `sequence`, which goes on across terms, and the later `notAfter` counts, so either one
  alone keeps the term. One renewal covers at most 120 seconds from `issuedAt`, which may be
  5 seconds off this box's clock. A message for another process or term changes nothing and
  is answered with the current ones, which is how a sender learns them.
- **`POST /lease/user-placement`** `{box,userId,bootId,term,ownerEpoch,sequence,issuedAt}`
  puts a user under the current term, if its lease is running and `(ownerEpoch, sequence)`
  is newer than the one held. Once a minute the box forgets placements older than a minute
  whose user is no longer hosted here.
- **The answer** to both is `{mode:"shadow",enforcing:false,accepted,bootId,term,leaseUntil,checkedAt}`.
  A caller must never read it as custody, end a per-user heartbeat on it or move a user on it.
- Both take the Access identity of `/lease/router-heartbeat`, each with its own request budget.
  The router must answer 404 for them in public.
- **`POST /admin/box-lease/summary`** (on-box only) returns, for each lane and for both
  together, the renewals accepted and the longest gap, an open one included; the number of
  lapses and the last 32, each with the private accounts and running algos it would have
  stopped; and the hosted users without a placement. Counts and times only. Each lapse also
  logs one warning. All of it is in memory and starts again with the process.

### Rollout and recovery

Enforcement defaults OFF. In shadow mode heartbeats and would-fence state are
recorded, but IO and algos continue. Roll out the box image with enforcement off,
then router heartbeats and verify shadow state. For the first flip roll only,
the operator may set `TEALSTREET_ROUTER_LEASE_ENABLE_GRACE_UNTIL` to a fixed
absolute deadline (normally 90 s ahead), then enable enforcement. Remove the
grace env after this rollout; any retained past deadline grants no grace.
Environment changes take effect on restart. With enforcement on and no active
explicit deadline, missing/unknown users are fenced immediately, including after
a restart; only a valid authenticated heartbeat naming them can authorize IO.
An existing assertion always expires at its own `notAfter`, even during an
explicit enable grace. Ordinary rolls drain users first. The router sends fresh
per-user ownership within 10 s; socket reconnects do not reopen missing authority.

After enforcement, each account holds generation-bound authority. A fresh newer
assertion can authorize a rebuilt account, but cannot revive an old account's
queued work. Init captures this authority before reconnect pacing and carries it
through the engine lane and final IO guard. A newer same-name init with different
settings supersedes an unfinished build; publication checks both the captured
authority and init incarnation, so late results cannot replace the current account.
Missing/expired ownership rejects new account, order and algo starts
with the typed `ServerDraining` refusal (`venueUnavailable`, `notSent`). The final
native HTTP handoff and every WebSocket send also check authority, including
prepared HTTP, messages queued behind a socket handshake, and algo continuations.
All private-account outbound IO is stopped while that account retires; unrelated
users and public sources continue. No request is replayed on recovery.

`Registry::park_expired_router_leases` sends `AlgoInput::RouterFence`: it pauses
TWAP scheduling, stops chase repricing, aborts algo continuations and retires the
account host. It does **not** cancel resting/manual/chase orders. A request already
handed to the network may still complete or fill, and has no fabricated canceled
outcome. The same generation check on session cleanup prevents ordinary disposal
from racing expiry into cancel-on-dispose. Reconnect builds a fresh account;
restored running TWAP state is forced paused after a lease generation change, unless the
lease ended after a granted `return-home` proof with nothing started or sent since
("Lazy owner moves and idle-release lease").
The user checks Open Orders, explicitly resumes TWAPs, or starts a new chase.

### Interruption warnings

Box break-glass drain and forced user drain retain their existing #8699 forced
algo notice before closing sockets. Self-fencing also broadcasts a forced notice
and retains it for same-box reconnect: chases stopped, TWAPs paused, resting
orders kept, an in-flight order may still fill, and explicit checking/resume is
required. A disconnected user receives the retained notice on account init.

For cross-box recovery the router persists a one-shot interruption marker in the
user DO, strips client-supplied copies, and adds
`X-Tealstreet-Interrupted: {"reason":"owner-released"|"lease-expired","fromBox":"01","at":<ms>}`
on the next successful upgrade to a box. The box accepts it only alongside a
valid Access JWT and the normal authenticated user's proxy token. On successful
private account init it sends one #8699 forced notice for that user, saying the
previous server's algos stopped and must be checked. Missing, malformed or
unauthenticated markers do nothing. Repeated upgrades with the same marker do
not duplicate the notice; failed enqueue preserves it for the next account init.
That is once per user for an init without `serverNoticesPerDevice` (older web,
mobile). An init that sets it (TEAL-206) hears the notice on every private join
for as long as the marker lives, whether or not another join already did, and
the frame carries `noticeId` (the marker's `at`) so each device shows it once.
Otherwise a fresh browser with no algos took the notice, and the device that ran
them never heard. Any delivery still ends the once-per-user notice for inits
that do not opt in, so an older client never sees more than before. A resumed
socket's snapshot-only re-init delivers too, so a notice lost with the old socket
still reaches the device. The field is connection-local: never a setting or
fingerprint field, and each delivery reads it from the init it answers (a proof
completion from its own verified init), never from per-socket state.
`fromBox` is a bounded opaque router ID, with no validation against the display
name. When it matches this box's router ID, the notice uses the configured
`TEALSTREET_BOX` display name; otherwise it displays the router ID as-is.
A fresh destination at generation zero has no server-side jobs from the dead box
to restore. However, NX can send persisted client TWAP state at account start.
For either interruption reason, unacknowledged restored jobs are forced paused
even after the one-shot notice has been delivered. Progress and stable IDs are
preserved. A successful explicit `twap:resume` that actually makes the paused job
running acknowledges only that user/account/job and the observed marker plus
lease generation. Later account rebuilds preserve that job's client state;
another job or account stays protected. Invalid, refused or ineffective resume
attempts do not acknowledge. A newer marker or lease generation re-arms the job.
No-marker/no-fence restores keep their normal behavior. Because there is no
complete restored-job census, the marker is retained for at most 24 hours,
measured monotonically and bounded by its original timestamp; it is not cleared
when the first job resumes. Lease-generation restore guards also expire after
24 hours without relaxing IO ownership. Acknowledgements are bounded to 4096 per
user and 4096 users; a full ledger refuses resume before changing job state. There is no chase/EXEC restore operation in the current hosted API;
new restore operations must join this gate. The forced notice tells the user to
check their algos and orders before resuming. This does not invent a job handoff
or durable restore from a dead box; that remains psmp2r-39. Same-box lease-fenced
restore uses the same pause policy through its retired generation.
The bounded process-local marker ledger is not an external durable job store.

### Future: long-lived job handoff

Sam's intended future semantics are: "an external store holds the job queue, job
state transitions happen in memory, draining only has to wait for all jobs to
move to their next state transition, and new transitions are paused." Drain will
pause new transitions, wait only for in-flight transitions to commit (seconds,
not the job lifetime), then hand off; the next box picks jobs up from the store.
No external store or transition-engine refactor is introduced here.

Today's logical admission hook is `user_drain::User::admit`; the final physical
transition-start gate is `NetworkTransport::with_io_guard`, `http::Bound::dispatch`
and the final socket send (including the queued HOW job's final send). A future shared transition token would start there
and commit on `HostEvent::HttpEnd`/`HttpFailed` plus owned command completion in
`Port::settle`; ambiguous network outcomes must be reconciled before handoff.
A chase would split placement, fill reconciliation and cancel/reprice into
transitions. A TWAP would split due-slice admission, placement reconciliation and
schedule advance. The existing algo lifecycle is unchanged today.

`user_drain::User::snapshot` (`algosDone`, `pendingStarts`, readiness),
`Users::idle_release`, and `Registry::live_here`/parked ownership are the hook points for a future
jobs-movable / committed-handoff alternative to jobs-finished. The drain latch
must stay installed while that decision commits. Capture a user-owned,
serializable stable-job-ID record before `AlgoInput::RouterFence` disposes the
scope: `TwapBook::serialize_state` carries options, progress and in-flight state;
`ActiveChaser.id`, `ChaserBook::progress` and `currentOrderIds` identify chase
resume/reconciliation state. Ownership and these records must be independent of
the socket and box. Today's paused TWAP restore and interruption warning require
explicit user action; no speculative restore or automatic cross-box replay runs.

## Authentication

- **Token check:** `proxyToken` is an RS256 JWT, verified with today's `PROXY_PUBLIC_KEY`. That key is copied verbatim into `src/auth.rs`.
- **Second issuer, Flowstack:** `FLOWSTACK_JWKS` adds that issuer's RS256 keys; unset, only Tealstreet's key is accepted.
  - The token's `kid` picks one of the listed keys, and an unknown or missing `kid` is refused. To rotate, list the old and new keys together until the old key's last token expires, then drop it.
  - The key that verified the token decides the namespace, never a claim: Flowstack's users are always `fs:<app-slug>:<32 hex>`, and a Tealstreet token naming an `fs:` id is refused.
  - A Flowstack token needs `iss` `https://api.flowstack.build`, an unexpired `exp` and a `userId` of exactly `<app-slug>:<32 hex>`; no other claim is read. `chatHandle`, `builderFeeExempt` and `blofinBrokerId` are ignored, and so are an init's `hyperliquidBuilder` and `okxBrokerId`, so its orders carry the server's own broker codes.
  - `fs:` users are COSIGNED only. A `delegated-key-req`, a DELEGATED init and a DELEGATED resume are each refused with `reason:"delegated_not_offered"` and `transient:false`, before a handover key is offered, and `obtain_with_setup` refuses to install such a key for any caller. The router refuses the init on its own as well.
  - `okxspot` and `okxdemospot` get that same refusal for every user, with their own message, until their live check on our servers passes (`delegated::held`, TEAL-1256), and `delegated::enabled` is false for both. Their COSIGNED account identity reads `delegated::hosted` and doesn't change.
  - `fs:` users open accounts only on `TEALSTREET_FLOWSTACK_EXCHANGES`, private and public-only alike. Any other exchange is refused with `reason:"exchange_not_offered"`, `transient:false` and a message naming the supported ones, before a possession proof starts or a slot is taken; `apply-settings` answers with the same message, and `obtain_with_setup` refuses it for any caller. A testnet is the same venue id with `testnet`, so it follows its id. Flowstack accounts use one Hyperliquid account for perps and spot: `hyperliquid` with `enableSpotMarkets`, not `hyperliquidspot`.
  - Neither issuer's token may carry `aud`: the verifier expects none and refuses one.
  - Renewal is the ordinary one: the client reconnects with the renewed token and its resume id, and a resume binds to the user, so a token for another user takes nothing over.
  - `fs:` users together hold at most `TEALSTREET_FLOWSTACK_ACCOUNTS_PER_BOX` accounts on a box, one app's users at most `TEALSTREET_FLOWSTACK_ACCOUNTS_PER_APP`, and one user at most `TEALSTREET_FLOWSTACK_ACCOUNTS_PER_USER` or one fewer than the app cap, whichever is less but at least 1, so one visitor cannot fill an app's share unless that share is 1 (`src/accounts/flowstack_cap.rs`): live, parked, retained, public-only and in construction. A new one past that gets the resident-limit refusal with `reason:"flowstack-box-limit"`, `"flowstack-app-limit"` or `"flowstack-user-limit"`; the first two are `transient:true`, the user limit `transient:false` because that user must close an account first. Existing accounts rejoin and rebuild. Public-only accounts count because an authenticated one is never shared: it is an engine of its own that loads the venue's markets and opens its public sockets, saving only the private stream and signer. Tealstreet's users are never counted or refused by any of these. A join holds its slot from the start of its possession proof.
  - **These caps count one box, not the fleet, by decision.** Each box allows 20 accounts, and 5 per app, by default. The router spreads users over the boxes, so with two boxes an app whose users land on both can hold up to 10, and all apps together up to 40. A user stays on one box, so the user cap holds fleet-wide, except that accounts parked on a box the user just left can overlap its new ones for up to the resume window.
  - `fs:` users' sockets take at most an eighth of `TEALSTREET_MAX_CONNECTIONS` (512 by default); past that an upgrade answers 503.
- **Claims:** it needs a nonempty string `userId` claim and an unexpired `exp`.
  - Once verified, the `userId` binds both the socket and any resume.
  - Optional `chatHandle` is the authenticated user's `chat_users.username`,
    supplied by NX when minting the signed proxy JWT. Only 1–32 ASCII letters,
    digits, `_` and `-` are retained; absent, non-string or invalid values fall
    back to the tag alone without refusing the token. No email/name fallback.
  - Session-start and existing engine account labels append `chat=<handle>` to
    the existing 12-hex user tag. The handle grants no access and never replaces
    `userId`, `user_tag`, account keys, routing or resume ownership. Browser init
    fields and query parameters cannot set it. Existing account labels retain
    their build-time value; the session-start line maps each fresh token's handle.
  - Optional `builderFeeExempt` (TEAL-571), present only as `true` for users on
    NX's allowlist. Only JSON `true` exempts; any other value keeps the fee
    without refusing the token. A session whose token carries it marks its socket
    (`BuilderFeeExemptSocket`), and every private account that socket builds, COSIGNED
    or DELEGATED, gets the engine's one `builderFeeExempt` switch. Init fields can
    never set it: `InitPayload` has no such field, `engine_options` copies an
    allowlist, and the build fingerprint does not include it.
  - Optional `blofinBrokerId` (TEAL-634): the BloFin BrokerID NX resolves from the
    user's referring affiliate. Only a 1-32 ASCII-alphanumeric string is kept; any
    other value is none, without refusing the token. A session whose token carries it
    marks its socket (`BlofinBrokerSocket`), and every private `blofin` account that
    socket builds, COSIGNED or DELEGATED, gets it as `extra.blofinBrokerId`, which the
    venue sends as the payload `brokerId` only. Like the exemption, init fields can
    never set it and the build fingerprint does not include it, and the next bullet's
    build-time rule applies to it too.
  - The exemption is taken from the token of the session that builds the account.
    A shared or resumed account keeps the value it was built with; a token refresh
    is a reconnect that rejoins the existing account (same fingerprint), so a changed
    claim applies only after the account is rebuilt (`apply-settings`, or disposal
    after the resume window and a fresh init).
  - At `exp + 30s` the socket closes with 1008. That 30s is the same reconnect grace as `PROXY_TOKEN_RECONNECT_GRACE_MS`. A resumable socket whose token ended while it was opening closes with 1008 at once, with no `session` frame, so the page keeps the resume id it dialed with.
- **Use of the token:** it is also the per-socket proxy token behind the account's `ProxyTokenProvider` (see Routing). It is never logged.
- **Private COSIGNED join proof:** fresh connections use the same isolated native
  probe and admission path as DELEGATED, using shared hosted eligibility.
  The exact proof-ready names and variant controls are listed in the host contract below.
  Other private COSIGNED venues return an init refusal with
  `kind: "proof-unavailable"`, `initRefused: true`, `transient: false` and
  `outcome: "notSent"`; they do not fall back to registry attachment.
  The pending connection signs only its own server-built requests, receives no
  resident account state, and cannot issue methods or start jobs. Only a proved
  connection becomes a holder/signer. Existing same-connection snapshots and
  same-user COSIGNED resume retain their behavior. See
  [the host contract](../../../docs/plans/callers/cosigned-join-proof.md).
- **Unauthenticated sockets:** they may only `init` the public pseudo-account `__pub_bybit`.
  - The validation is the same as `validateUnauthenticatedPublicInit`.
  - Only `sendSnapshot`, the subscribe/unsubscribe book and OHLCV `msg` ops, and connection-local `set-publish-interval` for its admitted public holder are allowed.
  - They can never send `sign-res` or `verbose`, and either one closes the socket with 1008.

## Envelope

All application messages are JSON text frames of the form `{"t": <type>, "d": <data>}`.

### Client to server

| `t`              | `d`                                                               | Behaviour                                                                                                                                                                                                                                                                                                                  |
| ---------------- | ----------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `resume`         | `{resumeProof}`                                                   | First frame of a socket that presented `resume=<id>`: only the parking session's in-band proof resumes or takes it over                                                                                                                                                                                                    |
| `init`           | `InitPayload` (same fields as `server.ts`)                        | Builds a new account or re-snapshots matching settings; changing an existing private account requires `apply-settings`                                                                                                                                                                                                     |
| `apply-settings` | `{accountName, instanceId}`                                       | An admitted private client explicitly stops its current account before reinitializing with new settings                                                                                                                                                                                                                    |
| `msg`            | `{op, data?, accountName, instanceId?}`                           | Account op, see below                                                                                                                                                                                                                                                                                                      |
| `sign-res`       | `{id, config?, wsAuthSignature?, error?}`, with `ts` as a sidecar | Goes to the signer (4yjlw0)                                                                                                                                                                                                                                                                                                |
| `echo-res`       | `{id}`                                                            | Echo RTT sample                                                                                                                                                                                                                                                                                                            |
| `ping`           | `{accounts?: string[], link?}`                                    | Replies with `pong`. Then reconciles: when `accounts` is nonempty, any server account not in that list is released like a `dispose`                                                                                                                                                                                        |
| `dispose`        | `{accountName, signStop?}`                                        | Requires this socket's admitted label and releases its hold. A DELEGATED account keeps running only for a live DELEGATED holder of another client registration (AGT-79, `DELEGATED_RETENTION.md`). An unadmitted label receives a typed refusal; pending verification and early topics for that label are canceled locally |
| `perf`           | `{level}`                                                         | Legacy compatibility message; use `publishIntervalMs` for connection-local output pacing                                                                                                                                                                                                                                   |
| `verbose`        | `{enabled}`                                                       | Authenticated sockets only. Diagnostics                                                                                                                                                                                                                                                                                    |

`msg` ops:

| `op`                                         | Behaviour                                                                                                                            |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `callMethod`                                 | `data: {requestId, method, args}`. Becomes an engine `Command` (see Trading); reply `callMethod:done`                                |
| `subscribeOrderBook`, `unsubscribeOrderBook` | `data: {symbol}`. Becomes the engine book subscription                                                                               |
| `subscribeOHLCV`, `unsubscribeOHLCV`         | `data: {symbol, interval}`. Becomes the engine candle subscription                                                                   |
| `sendSnapshot`                               | Sends a full `snapshot: true` frame to this socket                                                                                   |
| `set-publish-interval`                       | `data: {publishIntervalMs}`. Changes public output cadence for this connection’s admitted `accountName` only                         |
| `set-active-ticker-symbols`                  | `data: {activeTickerSymbols}`. Changes which ticker rows this connection’s admitted `accountName` receives; `null` is the full table |
| `set-builder-fee`                            | `data: {builderFeeBps}`. The trader’s own rate for the account’s later orders; `null` while unknown                                  |
| `updatePositions`                            | Answered `updatePositions:done`. Positions are already engine-owned                                                                  |
| `exec`, `chaser:*`, `twap:*`                 | v1 replies `error` "not supported on the Rust exchange server". These are TS worker features; the post-cutover work is listed below  |

### Bound pre-admission session state

Book/candle topics wait only for an init pending on the receiving socket, or
apply to its admitted label. A label without either receives a typed refusal.
The session constants name these limits and their sizing rationale:

| Constant               | Limit                      | Rationale                                                                                                                                               |
| ---------------------- | -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `EARLY_TOPICS`         | 64 per label               | Keeps the existing compatibility allowance, well above the ordinary book/candle pair                                                                    |
| `EARLY_NAMES`          | 64 per socket              | Matches the pending verification/offer allowance                                                                                                        |
| `EARLY_BYTES`          | 256 KiB per socket         | Retained name/op/symbol/interval UTF-8 bytes; enough for thousands of ordinary short topics, with independent entry limits bounding allocation overhead |
| `SESSION_LABELS`       | 128 fallback registrations | Twice the pending-init allowance; existing labels can re-init at capacity and dispose frees their slot                                                  |
| `SESSION_NAME_BYTES`   | 512                        | Fits 128 four-byte Unicode characters, matching the account-name observation contract                                                                   |
| `TOPIC_SYMBOL_BYTES`   | 256                        | Twice the ticker-selection symbol allowance                                                                                                             |
| `TOPIC_INTERVAL_BYTES` | 32                         | More than ten times the published SDK interval tokens' maximum of three bytes                                                                           |
| `EARLY_LOG_EVERY`      | 30 seconds                 | First activity immediately, then coalesced counts at most twice per minute and a final close summary                                                    |

On 2026-12-07, the web worker's private-topic admission tests measured **zero**
topic frames before admission for fresh joins and reconnects. The ordinary
book/candle case replayed **two** after the admitted snapshot; a pending
subscribe/unsubscribe pair replayed only the surviving desired topic. The
scoped `ExchangeServerWorker.test.ts` private-topic group passed 76 tests.
The server allowance preserves pending-init compatibility with older callers.
Successful same-resident re-inits replay queued changes after resnapshot too;
a failed resnapshot drops that queue and returns its budget.

Refusals use `msg/op:error`, `data:[message,{sessionRefused:true,kind:"session",
reason,outcome:"notSent"}]`. `reason` is a closed enum: `not-admitted`,
`name-too-long`, `symbol-too-long`, `interval-too-long`, `early-names-limit`,
`early-topics-limit`, `early-bytes-limit` or `registration-limit`. Init refusals
also set `initRefused:true`. Oversized names are not echoed. Limits refuse the
individual operation without a policy close, evicting accepted topics or
changing another account. Unsupported venues are validated before retaining a
fallback output; their refusal echoes the attempt's own registration only.
Early activity journal lines contain socket and queued/refused/applied/dropped
counts on subsequent activity, with no topic fields. Applying, dropping or
disposing an early queue returns its entire byte/name budget.

Dispose uses the same socket-local admitted-label holder release as normal
account teardown. A retained resident must first be rejoined through normal
proof or valid resume before that socket can dispose it. NX's owning-facade
dispose sends on its current account socket. The packaged browser client
(`safe-cex-web`) sends `dispose` for an account it removed while disconnected on the
resumed socket, after `resume` and before any re-added `init`; releasing only that
session's hold, it never stops an account another device holds, live or parked
(TEAL-1098). When the resume took nothing back, because its session is still open or
was already resumed by a socket that dropped, that `dispose` releases the COSIGNED
label from the session the resume named, or the one it was resumed as, at once. That
needs the named session's proof in the `resume` frame, as resuming it does. It
never reaches another user's session or a DELEGATED label. Late replaced-facade disposal is
already withheld by the worker. The other-registration DELEGATED holder rules
remain in force.

A COSIGNED page that removes an account may keep its signer for the stop: `dispose`
with `signStop: true` (TEAL-1102). It gets exactly one answer,
`msg {op: 'account:stopped', accountName, instanceId, data: {outcome, open}}`:

- `held`: another holder keeps the account, and its algos keep running.
- `stopped`: the last holder left and the algos have stopped. `open` lists their orders
  with no confirmed cancel as `{symbol, side, orderId?}`; without `orderId` the
  placement itself was never confirmed (its answer was lost, and neither its own row nor a complete order read 60 s later has shown what became of it). A
  cancel is confirmed when the venue accepts it; the server does not wait for the
  order's own end, so a fill that beats an accepted cancel is not listed.
- `unknown`: the stop ended without a result, or the algo host was already gone.

Between the two, for at most the algo shutdown deadline (10 s), `SignerLink::begin_stop`
signs only over that socket and only a cancel a chase or TWAP sends for its own order;
EXEC, whose cancels can name the user's orders, gets none. `OwnOrdersPort` marks such a command with a `StopCancel` authority, which `sign_under` reads from
the engine's signing lease; its `sign-req` carries `stopCancel: true`. Everything else
the account asks for fails as suspended and is never sent. A venue that does not fence
command writes, or a write signed outside the lease, therefore gets no signature and is
reported in `open`. Orders the user placed are never cancelled. Without `signStop`
nothing is answered or signed, as before.

### Connection-local publication interval

`init.d.publishIntervalMs` is optional. Absent means the existing full-rate
stream; an integer is clamped to 50–5000 ms. Null, fractional, string, boolean,
array and object values refuse the init before changing the live holder or proof.
The live form is `{t:"msg",d:{op:"set-publish-interval",accountName,
data:{publishIntervalMs}}}`. Missing or invalid live values refuse without
changing the current rate. Refusals retain `op:"error"` and the usual
`data:[message,options]`: `publishIntervalRefused:true` plus closed `kind`
`invalid_publish_interval`, `not_admitted` or `auth_expired`. Invalid init also
sets `initRefused:true` and `forceToast:true`. No submitted values are echoed.
A valid update has no acknowledgement and cannot attach an account or change
its engine settings, identity, transport, signer, proof or publication of other holders.

Each connection/account pump coalesces ticker values, observation timestamps and
books, retaining the latest value per field/level and encoding book deletions
against its own last published baseline. It does not drop raw deltas or queue a
history of frames. The first snapshot is immediate; a catalogue/readiness barrier
publishes dependent public rows before announcing readiness. Its `POSITIONS` (with
dependent greeks/holdings) waits to travel in the same frame as that `STATUS`, so
no client shows a replacement table under the previous table's completeness proof
(TEAL-294). Output sequences
stay contiguous and filtered frames keep their original string references.
Cadence/deadline maintenance runs after each received item, before another
receive, so a ready inbox cannot starve publication or live interval updates.
Orders, positions, fills, balance, command outcomes, signer/control messages,
settings and all other sections remain immediate for COSIGNED and DELEGATED.
Re-snapshots and settings rebuilds retain this connection's interval; retired
pumps only finish pending replies and cannot publish cached public state.
A resumed socket starts at the absent/default rate until its own init or live
update reapplies a preference. No preference is inherited from a shared account.

### The trader's own builder rate

`init.d.builderFeeBps` is optional (TEAL-758), on Lighter and AsterDEX accounts. Absent keeps
the venue's standard fee; `null` means the client does not know the rate yet, and orders carry
no fee; a number is the rate in basis points. The live form is `set-builder-fee`. Unlike the
interval and the ticker selection it belongs to the whole account: every device of one trader
has the same rate, so the newest number wins and a `null` never clears one. It is not in the
fingerprint and never rebuilds an account. A Flowstack account's rate is dropped, and an
unauthenticated public init that names one is refused.

### Connection-local ticker selection

`init.d.activeTickerSymbols` is optional (AGT-107). Absent or `null` keeps the
venue's full ticker table; a list of 0–1024 strings of 1–128 bytes sends only the
rows whose `symbol` is listed (unknown symbols match nothing). Anything else
refuses the init before attaching, with closed `kind`
`invalid_active_ticker_symbols` and `activeTickerSymbolsRefused:true` (plus
`initRefused`/`forceToast`). The live form is `{t:"msg",d:{op:
"set-active-ticker-symbols",accountName,data:{activeTickerSymbols}}}`; it refuses
with that kind, `not_admitted` or `auth_expired` and keeps the current selection.
It is unrelated to the engine's `tuning.activeTickerSymbols` venue-subscription
hint: like the interval it is never an engine setting, fingerprint field or
another holder's preference, and the public pseudo-account may set it too.

The pump's `Publisher` keeps the selected source rows, in source order, as their
own small ticker table. Its `TICKERS` replaces the client's whole table whenever
the source table is replaced or the selection changes; per-row diffs become
`TICKER_DELTAS` on output rows and observations are remapped to them. Books,
private sections and every unpaced frame without ticker sections keep their
original bytes. An unpaced frame with ticker sections is split into its other
sections, then the selected tickers, then any `POSITIONS` unit together with its
`STATUS`, so readiness still follows public rows and completeness stays with its table. A changed selection publishes at once rather than at the pacing
deadline; clearing it sends the full table once, after which source frames pass
through again. Before the snapshot nothing publishes. Resumed sockets and
re-snapshots follow the interval's rules. An older server ignores the init field
and logs the live op as an ignored account op, so clients need no capability gate.

### Connection-local native section patches

`init.d.scxfSectionDeltas` is optional (TEAL-406). A number of 2 or more asks
for the native UI sections (26 to 33: socket health, chasers, TWAPs, orders risk,
displayed positions and margin, balance info, managed orders) as revision-2
patches; absent, or any other value, keeps whole revision-1 sections, so old
clients are unchanged. It is never an engine option or account identity and is
fixed for the connection (a re-init that carries it applies to its own pump).

Each connection's pump keeps the revision-1 bytes it last sent per section and
writes the next one as a keyed patch against them (`store_frame_wire::delta`):
rows added, changed or removed by `id` (or record key, or index), down to the
changed fields, at the existing flush cadence with nothing dropped or delayed. A
patch carries `base`, the version it applies to. A whole section (`base` 0) goes
first, at least every 10 s of frame time, when the clock steps back and whenever a
patch would not be smaller. Every re-snapshot is a new pump, so it starts whole.

A client must read every frame of the stream in order through one state
(`NativeSectionState` in `wire.mjs`, or one `hosts/scxf-native` session). A patch
whose base it does not hold throws; the client asks for a snapshot through the
existing `fetchAndSetPrivateSnapshot` recovery, as for a sequence gap. The other
sections (ORDERS, POSITIONS, tickers, books) are unchanged by this option.

### Server to client

| `t`        | `d`                                                   | When                                                                                                                                                                                                     |
| ---------- | ----------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `session`  | `{resumeId, resumed, resumeProof?, delegatedResume?}` | On open for `resumable=1` sockets; when an admitted socket presented `resume=<id>`, after its first frame; `resumeProof` authorizes a later resume, `delegatedResume` lists labels this socket may claim |
| `msg`      | `{op, accountName, data, ...}`                        | Account output (see Frames and Replies)                                                                                                                                                                  |
| `sign-req` | the signer request (4yjlw0)                           | Remote signing                                                                                                                                                                                           |
| `echo`     | `{id, pad}`                                           | Echo probe every `SIGNER_ECHO_PROBE_MS`, default unchanged                                                                                                                                               |
| `pong`     | `{accounts: string[], ...linkReport}`                 | Reply to `ping`                                                                                                                                                                                          |

`apply-settings` reuses the settings-disposal path: algos stop with the recorded
reason "its key or connection settings changed" (`settings_changed`). It accepts
only the current live account/registration with unexpired socket authority.
The nonempty `instanceId` must match the admitted init. A legacy client can first
repeat its unchanged init with an ID to bind the same account without restarting it.
Pending verification replies `verifying`; unadmitted, stale or fenced clients
cannot reset an account. Live and parked holders, and a DELEGATED resident copy
without a socket, prevent an ordinary init from changing private settings.
The comparison uses normalized engine and routing settings; fields ignored by
the venue do not create a settings change.
Fingerprint tuning follows the native projection's effective venue-default OR
user-tuning behavior; omitted and redundant tuning compare equal. Actual engine
options and routing remain unchanged. A verified incompatible join replies with
`kind: "settings-conflict"` and closed `differing_fields` names, also journaled in
`hosted.admission_refused`; no setting values or raw keys are copied. This refusal
never stops or replaces the resident actor and never claims invalid credentials.

The action replies `msg` with `op:"applySettings:done"` and
`data:{success:true,requiresInit:true}` on the admitted registration. This means
the reset was initiated, not that a replacement was admitted or all venue work
settled. The caller then sends a normal init (including fresh DELEGATED handover
and verification when applicable). The action carries no credentials or new
settings, and older pending joins cannot restore the reset account. Existing
init generations, account outputs and settings stop notices retain ownership.

Socket keepalive: the server sends a protocol-level WebSocket ping every 10s.
With no inbound data for 30s, either a message or a pong, the socket is
dropped. This matches Bun's `idleTimeout: 30` with `sendPingsAutomatically`.

### DELEGATED handover

A private socket always proves its own candidate credentials before crossing a
resident mode. A COSIGNED join attaches to an existing DELEGATED actor and cannot
downgrade it. A verified DELEGATED join can upgrade a supported COSIGNED actor,
including its own parked copy, without restarting the actor or its jobs. Ethereum,
Stark and Ed25519 candidates match the original provider's completed/canonical
public binding locally. Initial COSIGNED Schnorr construction pins a routed,
validated registration before publishing its provider; later joins require the
current registration and candidate to match that immutable key. After promotion,
the actual installed resident supplies the binding. Legacy actors without the
initial binding refuse explicitly, rather than adopting a rotated slot's key.
Public proof retains only a weak reference to the
exact resident actor, and captured init, token and lease guards survive the lookup.
A retired attempt or different actor cannot inherit it, including after settings
return to their previous values. Existing DELEGATED residents use the same local
public-key comparison before attachment; unsigned balance reads are not proof.
An owned signing-work barrier refuses `mode_transition_busy` while any original
sign future or setup execution remains unsettled. No work is canceled, retried
or sent to both signers. The original engine dispatch handle, opaque refs,
address/public-key seals and nonce ownership stay in place. Missing trusted
bindings refuse `mode_transition_unavailable`. Coinbase COSIGNED uses native
JWT/private startup; DELEGATED CDP handover still refuses as `proof-unavailable`.
These refusals leave the candidate unattached.

The future provider, actual mode and protected resident are installed together.
Only opaque key refs are translated, by primary/secondary identity role; receipt,
context and literal payload bytes are unchanged. The old browser signer link is
irreversibly retired for signing while its account-notification identity remains
usable. The existing protected allocation/erasure rules remain in force.

An attached session receives `msg/op=account-signing-mode` with data
`{version:1, requestedMode, actualMode, attached:true, reason, accountDigest}`. Modes are
`cosigned`/`delegated`; reason is `requested` when they match, otherwise
`delegated-enabled-elsewhere` (another session, not proof of another device).
When actualMode is `delegated` the data also carries boolean `returnsInPlace`: true
when the account kept its browser signer link (built COSIGNED, upgraded), so a
`releaseDelegated` join returns it in place and its algos keep running; false when
it was built DELEGATED and a release stops and rebuilds it. It is read-only metadata
for the client's confirm; it grants nothing and changes no dispatch.
`accountDigest` is the account's host-notify digest (`Scope::account_digest`, a
domain-separated hash of owner, venue and registry name): the id every realtime
event and widget registration names the account by, which clients map back to their
own label (REALTIME_EVENTS_v1 §6.1, Phase 0 account join). It grants nothing either.
A client that relied on it sends `releaseInPlaceOnly: true` with the release; the
join then refuses a resident with no link (transient `mode_transition_changed`,
residentMode `delegated`) instead of stopping its algos, and nothing changes.
An upgrade broadcasts to all confirmed live registrations with their own labels
and instance IDs. Pending proofs and retired registrations get no confirmation.
A refused handover uses the existing error envelope with initRefused=true,
kind=`admission`, reason=`mode_transition_busy` (transient) or
`mode_transition_unavailable` (permanent), requestedMode, residentMode and
attached=false; it deliberately omits actualMode.

DELEGATED uses the same hosted eligibility as COSIGNED: a supported parsed
`remoteSigning` policy and a configured server origin, including the existing
unhosted refusal. There is no per-venue DELEGATED list or feature flag. One
runtime `DELEGATED` flag supplies the kill switch/per-user pin; the old
`DELEGATED_BYBIT` name is only its compatibility alias. Bybit was the first test
account. DELEGATED-only mobile and all DELEGATED clients have no WASM engine or
local signer; every write is a typed v1 action on the existing hosted WebSocket.
Authenticated connections request a handover with `msg` data
`{op:"delegated-key-req", accountName, data:{exchangeName}}`.
An unjoined caller must supply `data.exchangeName`; a joined account may omit it
and use its existing venue. Missing or unsupported targets refuse without an
offer. The `msg` response has
`{op:"delegated-key", accountName, attemptId, publicKey, bootId, expiresAtMs}`.
The public key uses padded standard base64. An offer lasts 30 seconds, belongs
to that connection and saved account name, and is replaced by another request
for the same name. Each connection retains at most 64 unexpired offers.

The matching init adds `signingMode:"delegated"` and
`sealed:{attemptId, enc, ciphertext}`. There is no Bybit-named init field.
DELEGATED uses the shared hosted eligibility for the requested venue.
Fresh private COSIGNED inits require possession proof independently of
DELEGATED hosted eligibility, including clients omitting the mode field. Only
the exact COSIGNED proof-ready venue names can complete COSIGNED admission;
other private COSIGNED names refuse without attaching an account. Matching inits on
an already-admitted connection, including a resumed account, retain their
snapshot-only behavior. Account settings and engine options remain unchanged.
Plaintext credentials are never init settings or account fingerprints.

The handover uses RFC 9180 base mode with X25519/HKDF-SHA256,
HKDF-SHA256 and ChaCha20-Poly1305. The application info is
`tealstreet/delegated-handover/v1`; associated data joins the attempt ID, process
boot ID, exchange name and init key with `|`. `enc` and `ciphertext` are padded
standard base64. Decrypted JSON contains `key`, `secret` and optional
`passphrase`, optional `signingKey` and optional ApeX-only `omniKeySeed`; the
last is a packed 65-byte hex Ethereum signature, never an L2 private scalar.
The zeroizing credential/pair path transfers that seed directly to canonical
protected setup as the primary's `zklinkSeed` extra role, never into public JSON.
Omission preserves monitoring without granting placement-signing capability.
Other venues and mixed wallet/Omni layouts refuse it. Its public key must match the nonsecret
init key. The registry's key-only setup takes its private scalar exclusively
from sealed `signingKey`, with the public init identity equal to `subkeyAddress`.
Other credential mappings refuse that field and still require their signing
secret. The previous scalar-in-init layout refuses without a fallback. The
canonical trusted setup validates credential material before the same probe.
The opener and parsed credential
fields erase their owned buffers on drop. Handover parsing retains the JSON
string contract, including escaped strings and optional or null `passphrase`.
JSON input is limited to 12,272 bytes, consistent with the envelope limit.
Opening fills the shared `delegated_memory::CandidateCopy` directly after the
requested venue's preparation succeeds. The offer retains its target venue,
which must still be enabled and match the init when opened. Handover replies use the current init registration,
including its optional `instanceId`; clients without an ID retain the same bytes.

Opening and subsequent join verification run in a spawned task. The existing
socket select loop handles its completion, while continuing ping, close and
drain handling. Until verification completes, commands for that account receive
`verifying`, and the account is not joined or subscribed. Completion belongs to
the captured user, socket and init generation; dispose, another init, another
key request or socket close retires pending work. Verification failure leaves
any running account unchanged.

Both modes use a temporary native account for the requested venue's normal private
startup reads, disposed before admission. COSIGNED uses a pending signing link
owned only by the joining connection; DELEGATED uses the supplied pair through
the existing trusted `prepare_local_signer_for` mapping. Wallet public addresses
remain public engine metadata; key-only private material is consumed by its
existing setup rather than treated as an HMAC pair. Setup's opaque
`TrustedSignerState` accompanies the provider through native `ServerConfig` for
both probe and resident construction. It preserves non-deserializable facts
such as Paradex Ethereum-derived-key validation without exposing material or
letting JSON assert those facts. Reconfiguration retains the resident's public
signer metadata and opaque facts. The shared completion rechecks the token and captured
router lease before attaching the account. Pending signing links are retired on
completion or cancellation.

The shared admission timeout is the existing remote signer's `SIGN_TIMEOUT`
plus the native private-read `RequestClass::Read` budget (currently 15 s + 20 s).
The same timeout covers pacing and the complete probe for both modes, without
adding a timer or resetting the budget between stages. Expiry retains the
transient refusal and temporary-account/pending-signer cleanup.

An accepted pair starts a DELEGATED account when none exists, or joins the
matching running DELEGATED account while retaining its existing signer. This
does not compare secret material or replace an existing account's settings.
The probe's router-lease generation remains attached through native construction
and outbound IO. Its account is also disposed when the pending init is canceled.

Verified admission binds the account's output to its socket-local generation
before construction can defer replies. Joining a different native account retires
the previous generation and refreshes the holder's outbox; joining the same
account keeps its generation. Pending handover replies retain their separate
registration lifecycle.

Probe refusals use `initRefused`, `kind:"unverified"` and the existing fixed
message. Optional `error_kind`, `venue_code` and `stage` preserve the probe's
classified error, exact JS-safe integer venue code and closed actual failure
stage; unknown kinds/codes stay absent. The same fields survive transient
refusals and early handover failures without copying venue text or credentials.
Auth kinds are permanent refusals; rate, network, timeout and venue availability
failures are transient. Replies retain the initiating init's registration ID;
clients without one receive the same metadata without an instance ID. Verified admission does
not replace a running account with different settings. A supported private
COSIGNED venue without proof readiness returns the permanent `proof-unavailable` init
refusal before probe I/O or attachment; unsupported names retain `unsupported`.
DELEGATED retains its shared hosted eligibility and private-startup proof.
Public-only accounts, unsupported/unhosted venues and existing early-subscription
handling retain their previous paths. Fixed synthetic interoperability and RFC
test data live in `tests/data/`.

The shared startup admission runner uses exact COSIGNED names generated from
`src/delegated/cosigned-proof-catalog/<venue>.json`, documented in the host contract
above. The server build validates the complete roster and derives the runtime
set and shared test cohorts; a venue promotion changes only its own record. It runs the selected
venue's existing native private startup with either the remote provider or the
local provider; it does not build a second set of REST requests. Its result
classifier uses engine `ErrorKind` values: authentication failures are invalid,
rate limits and transport failures are transient, and complete private startup
is accepted.
Exact `kucoinspot` admission uses the native Spot account and active-order reads
at `https://api.kucoin.com`, with the existing batch request/passphrase HMAC
signer and signed private read-feed token. Its production origin is separate
from Futures; testnet is still refused. Offline proof controls cover other valid
credentials, wrong signing material, replayed signatures and foreign sockets.
Unclassified startup failures remain transient refusals. Public-only and
frame-fed accounts cannot satisfy this check. MEXC mainnet proves its normal
private position-mode, balance, positions and three order-surface reads using
API-key/timestamp/query HMAC headers; private-stream login is also validated by
the offline fixture. Wrong-key and replayed signatures fail before attachment,
foreign sockets cannot settle signing work, and the resident stays unchanged.
MEXC has no hosted testnet alias; public discovery never proves possession.

Kraken Futures joins combine native private REST startup with its existing
[signed WebSocket challenge](https://support.kraken.com/articles/360022635652-sign-challenge-websocket-api-derivatives).
The temporary probe waits for matching primary-key subscriptions and all three
private-feed acknowledgments on its captured connection. REST remains nonce-free;
an old challenge signature, partial handshake or retired owner cannot supply proof.
This observation stays in the server and changes no native venue signing recipe.

Exact `binanceoptions` mainnet uses native signed EAPI margin-account, position
and open-order reads. Complete private startup is required; public discovery
cannot prove the key. Its offline suite checks independent HMAC bytes, a valid
second credential, wrong keys and signatures from earlier attempts, other sockets,
consumed responses and owner retirement without replacing a resident or signer.
Hosted Options testnet remains refused and no socket protocol is added.

OKX EEA mainnet and demo authenticate native signed config before keyed catalogue
discovery, retaining the config authority until market-dependent settings apply.
Config alone cannot complete the probe. Consecutive signature refusals allow
one re-signed read then fail permanently; no admission budget is extended.
Exact EEA demo also proves its simulated-trading header on native startup reads;
missing, mainnet-valued or duplicate headers cannot satisfy that proof.

Crypto.com uses its native signed JSON startup reads for positions, balance and
regular/advanced open orders. Hosted routing preserves the native mainnet/UAT
origins; readiness does not replace per-connection proof or scope checks.

Exact `bitunix` readiness uses that venue round trip, with the existing native
double-SHA256 secret-suffix request signer. Its synthetic venue independently
checks nonce/timestamp/key/query signing bytes on the actual private startup
reads; a public response or a signer result alone never completes admission.

COSIGNED proof readiness is independent of DELEGATED hosted eligibility.
The COSIGNED catalog does not gate DELEGATED admission. COSIGNED coverage
includes valid startup, a different signing key, a prior signature and a
consumed response. The DELEGATED offline admission
suite additionally covers a different handed-over pair and a reused sealed
handover. The suite verifies the actual native HTTP signatures against synthetic
venue responses. Existing Bybit session tests additionally cover resident-account
and registration preservation. These offline checks do not replace live venue
validation or the existing server-origin and signing requirements for rollout.

Exact WOO uses the existing native startup's v1/v3 account reads and private
socket authentication. Its offline fixture independently checks HMAC bytes,
rejects unsigned reads, and accepts only startup reads and read-feed traffic.

Exact ApeX uses native `/api/v3/account`, `account-balance` and `open-orders`
reads through the existing `apexomni-batch` device signer. API credential proof
does not prove OmniKey/L2-seed possession or change order-signing coverage.

## Frames (claude-19pt8s, web hosted client)

The browser host (`ExchangeServerWorker.ts`) forwards only TEXT frames to the
client, as `{frame: '<raw string>'}`, and a React Native WebView bridge carries
strings only. So SCXF rides inside the existing JSON envelope, base64-encoded.
Binary WebSocket frames are out of scope for the cutover.

Server to client, one message per engine flush per account:

    {"t":"msg","d":{"op":"frame","accountName":"<name>","seq":<u64>,"snapshot":<bool>,"data":"<base64 SCXF>"}}

- **`seq`:** monotonic per account per server session. It starts at 1 on init and on resume, and again on every full snapshot.
- **`snapshot: true`:** marks a full native snapshot. It replaces the client's catalog, book and order baselines.
  - The server sends one immediately after a successful init, and after every `sendSnapshot`.
  - A socket that joins an account later gets its own snapshot before any delta, which is FrameServer's join contract.
- **Client side:** the client keeps one native `FrameStore` per account and applies frames in `seq` order. Its public rows use the generated types and retain unchanged section identities.
  - A `seq` gap, an `Invalid engine frame` or a `FrameApplyError` makes the client send the existing `{t:'msg', d:{op:'sendSnapshot', accountName}}`.
  - It then ignores deltas until a `snapshot: true` frame arrives. This reuses today's `hostedFrameClient.requestSnapshot` rate limit.
- **Size:** FrameServer splits delta frames that exceed `max_frame_bytes`. Each segment is its own `seq`. If omitting section 36 reduces segment count or makes a delta deliverable, the native host omits causal proof and its reserved strings while preserving ORDERS and the section 23 cover. It also omits causal proof from oversized snapshots before applying the existing snapshot limit. Missing proof leaves causal order absence unknown.

All account state is carried by SCXF. The shared Rust `hosts/store-frames` producer
adds socket health, active chasers/TWAPs, order risk, displayed positions/margin
and retained balance info to the account actor's ordered frame stream. Native
subscription diagnostics use section 25; shared public diagnostics use section 34, request outcomes section 35 and managed-order ownership section 33. Display policy is shared with SDK metadata and optional init tuning; holder relabeling preserves tuning. There is no `op:'store'` side channel.
The LOCAL wasm host uses the same producer; mobile imports only the pure-JS
frame reader. See `hosts/store-frames/README.md` for replacement/clear semantics.

Non-state replies keep their existing envelopes: `error`, `warning`, `log`,
`engine-event`, `command-progress`, `callMethod:done`, `exec-result`,
`updatePositions:done`, `chaser:*` and `twap:*`.

Account output captures a socket-local account generation before a callback,
detached read, signer or frame pump can defer it. An accepted rebuilding init
retires that generation before obtaining the replacement; dispose and orphan
release retire it too. Both enqueue and socket dequeue check the captured
generation and discard stale output, including delayed algo stop notices and
already-queued frames and account-scoped init refusals, including signing-mode
mismatches. Repeated init and re-snapshot of the same account keep their
generation. Other accounts and session envelopes are unaffected.

An optional string `init.instanceId` identifies the browser registration, not
the account or its authority. It never enters engine options, fingerprints or
rebuild comparisons. Account `msg` replies and remote `sign-req` frames echo it
as `d.instanceId`, matching NX #9342's TypeScript reply envelope. Absent or empty
IDs leave the original serialized bytes untouched.

Rebuild refusals notify once per account, reason and registration ID, including
when retries for registrations interleave. Without an ID, the legacy cache still
notifies only when the last reason changes. Cache lifetime and clearing remain
unchanged; this cache never changes fingerprints or rebuild admission.

Each joined connection owns its reply output, so devices sharing one account
receive their own IDs. Same-engine re-init and resume replace that connection's
output before the new snapshot; queued frames and detached replies retain their
captured output. Account-holder broadcasts stamp separately for each recipient.
Each supported, bounded init refreshes fallback reply provenance after the
connection's policy checks, even when rebuilding is refused. Unsupported init
refusals use the attempt's output without retaining fallback provenance. Native
disposal or join cleanup cannot restore an older registration. Explicit client
disposal removes it. Typed order receipts select the admitted joined registration's
output, rather than a later refused init's fallback. Pending verification attempts
retain their own refusal output; stopped and unjoined accounts retain the latest
fallback provenance. This metadata grants no engine or signing authority; outputs
already captured by old clients, commands or callbacks keep their original ID
while their account generation is current; retired generations are dropped.
Retained records capture their source account fingerprint before deferral and
are stored separately by user, name and fingerprint. Replay selects the actually
joined fingerprint before stamping the new holder's ID, so retired credentials
cannot donate a notice or overwrite another account's owed record through an
empty registry slot. Same-fingerprint rebuilds preserve resume-owner, once-only
and 24-hour retention rules. Session envelopes and all existing account/lease
authority checks remain unchanged.

A resumed signer can reattach before the browser re-inits. Its unsent signing
requests wait in a queue bounded by the socket's outbound capacity until the
same account's registration is known. An accepted replacement discards those
old signing requests instead of attributing them to the replacement. Ordinary
legacy account messages before re-init retain their existing delivery.

How FrameServer notices map onto `msg`:

| FrameServer notice                     | `msg` op                                                                                                                                                          |
| -------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `done` (result or error)               | `callMethod:done` `{requestId, result}` or `{requestId, error}`. `error` is `SerializedCommandError`, with `outcome:'unknown'` for writes whose result is unknown |
| `event` (level, code, message, fields) | `engine-event`                                                                                                                                                    |
| `deactivate`                           | `deactivate-status`                                                                                                                                               |
| `startupFailed`                        | `start-status` `{ok:false, detail}`, plus `error`                                                                                                                 |
| `accountAuth`                          | `engine-event` with code `accountAuth`. The server always opts in                                                                                                 |

A command-owned `history.incomplete` event also records that pending read's
positive assertion. A successful `callMethod:done` carries
`data.completeness: {incomplete:true, reason?, failure?}` beside its retained
rows. Native NoticeFields encodes command IDs as floating-point JSON numbers;
only exact integral u32 values can identify a pending owner. String, fractional,
negative, out-of-range or unrelated IDs cannot mark another reply.

Reasons are the closed engine incompleteness codes. Only `laterPageFailed` can
carry `failure: {operation, kind, venueCode?}`, with the same five Bybit operations,
typed error kinds and allowlisted codes as the SDK history-failure validator.
Unknown metadata retains the incomplete marker without inventing a failure;
replacement assertions clear previous detail. No native message, URL, cursor,
credential or response value enters the metadata. Existing rejected replies,
read completion, request policy and account output ownership remain unchanged.

### Recovering a refused native startup

FrameServer retains `StartupFailed` for late joins. Only a failure originating
in `Cx::startup_read_refused` while required private startup was incomplete
can retire: that same source engine must load markets, balance, positions and
orders with no signing refusal. Public-only engines, frame-fed mirrors, partial
state, terminal engines and non-read failures (including a missing signing key)
cannot clear it. A new failure on an already-loaded account is retained.
This proves bootstrap completion, not that an agent key can place an order.

Connected peers receive the recovery store frame. NX re-derives essential
readiness and clears health/terminal failure in
`exchangeAccountController.ts:2574-2624`; no new wire notice is needed. That NX
branch currently checks loaded flags alone, so unsigned frames can also clear
its UI latch for a non-read signing failure. This pre-existing NX limitation is
separate; native late-join replay retains that failure.

An auth-kind startup refusal may receive at most three native read-only
rechecks, after 5, 10 and 20 minutes respectively, each with 0–30 seconds of
host entropy jitter. A longer venue `retryAfterMs` floor is preserved; a new
refusal does not reset the attempt budget. Clock rollback cannot accelerate
the monotonic schedule. Successful completion retires the remaining rechecks.

The venue must opt in via `Venue::rechecks_startup_reads` and implement
`Venue::recheck_startup_reads`; non-adopters return before any engine turn.
Hyperliquid is the first adopter:
it retries only identity/mode and account State/Spot/Orders reads through the
existing single-flight and admission paths. These hooks are absent from wasm.
The host never restarts the venue, recreates the actor, replays a command or
fires arbitrary venue timers. Existing algo/job state stays on that actor.
After exhaustion, the failure remains visible and an explicit account retry
can start over; the page's public-only refusal latch is a separate policy.

The client's output to its own consumer stays as today: `op:'store'`
snapshots, `listenOrderBook` (from `FrameApplier.books`), `listenOHLCV` (from
`.candles`) and `fill` (from `.fills`). Nothing downstream of
`hostedFrameClient` changes.

Decode uses `@tealstreet/safe-cex-wasm/wire` `Frame`, which is pure JS and
needs no wasm on the client, plus safe-cex `FrameApplier`.

No version gate (hard cut): the client handles `op:'frame'` unconditionally and still accepts `store` and `store:delta`.

## Trading (callMethod to engine Command)

`callMethod` keeps its op names, `requestId` and `callMethod:done` lifecycle.
The server translates `method` plus `args` into the same engine command JSON
that `RustEngineExchange` sends to `WasmEngine.command`, and decodes it with the
shared typed decoder (`HostInput`). Module: `hosts/server/src/methods.rs`
(fe7lgm).

- **Mirror of the TS translation:** it mirrors `rust.exchange.ts` method by method. Golden tests record TS `method(args)` to engine-command pairs from the TS translation, and the Rust module must reproduce each pair.
- **Cutover set:** `placeOrder(s)`, `placeOrderWithClientOrderId`, `updateOrder`, `cancelOrders`, `cancelSymbolOrders`, `cancelAllOrders`, `findOrderByClientOrderId`, `setLeverage`, `fetchLeverage`, `setMarginType`, `setPositionMode`, `fetchPositionMode`, `nuke*`, `fetchOHLCV`, `fetchPublicTrades`, the `fetchHistorical*` reads and `fetchIncomeHistory*`.
- **Unknown methods:** they fail with `callMethod:done` `{error: {name:'UnsupportedMethod'}}`. They never get a guessed command.
- **No retries:** the server never retries a trading command. A disconnect never cancels or replays a write, which is FrameServer's orphan rule.

### Order audit stage timings

Every `order audit` line for a Session command (`callMethod` writes and each
`order.submit`/`order.action` leg) carries `stages_us`: integer microseconds
from the first stamp, keyed by stage name. Stamps are monotonic `Instant`s taken
on this box; a stage that was never observed is omitted, never estimated.

| Stage       | Stamped when                                                                                                                                   |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `received`  | `Session::handle` starts on the socket frame                                                                                                   |
| `admitted`  | the command passed Session checks and holds its command ID                                                                                     |
| `queued`    | the account engine's command queue accepted it, after any load wait; a busy or refused handoff has no `queued`                                 |
| `sent`      | its native write identity arrives (`commandProgress`); the engine releases it immediately before that write's I/O, so only placements carry it |
| `responded` | the native `done` completion arrives                                                                                                           |
| `decided`   | a venue that decides after its answer (Paradex) had taken or refused every order, or the 5 s wait was over; absent elsewhere                   |
| `replied`   | the outcome frame is accepted by the socket's output queue                                                                                     |

The origin is `received`, or `admitted` when no frame preceded the command.
Non-final cancel-all legs have no `replied`: the group answers once. Algo
(`origin: "algo"`), nuke and preflight refusal lines carry no stages. Stamps
add only numbers to the existing allowlisted line; no new identifier is logged.

`scripts/audit-latency.sh` (read-only, needs `jq`) reports per-venue
p50/p95/p99 in milliseconds for `admit` (received to admitted), `queue`
(admitted to queued), `release` (queued to sent), `venue` (sent to responded),
`dispatch` (queued to responded, for every write), `decide` (responded to
decided), `reply` (from the last of those two) and `total`, plus
each venue's count of all audit lines, stamped or not, and of those whose
result outcome is `unknown`:

```bash
journalctl CONTAINER_NAME=exchange-server -o cat --since '1 hour ago' \
  | sdk-rs/hosts/server/scripts/audit-latency.sh
```

Router time is not on this line: the box sees a frame only once the router has
forwarded it. `/health` `typedOutcomes` counts every typed `order.outcome` and
`order.actionOutcome` this process handed to a live output (`settled`) and
those that were `unknown`; the box-wide unknown rate is their ratio since
`bootId` changed. A chase or TWAP start or edit handed to its job still reads
`unknown` on the wire (its job reports the outcome), but counts as `dispatched`,
never `unknown`; an algo receipt that was interrupted, expired or found no host
stays `unknown` (TEAL-1265). Box Slack alerting stays deferred, so nothing alerts on it yet.

## Accounts and runtime (fe7lgm)

Engines are `!Send`, so accounts live on account threads: `TEALSTREET_ENGINE_THREADS`
OS threads, each running a current-thread tokio runtime plus a `LocalSet`. A new
account goes to the thread with the fewest accounts. The accept loop, HTTP and
the per-socket envelope tasks run on a multi-threaded tokio runtime. They reach
accounts only through `Send` channels.

The FrameServer library change, in `hosts/native/src/server.rs`, keeps the
existing `serve()` behaviour and wire byte for byte:

- **`AccountRegistry`:** registers and removes accounts at runtime, while serving. Today the account map is fixed before `serve`.
- **`AccountHandle` (`Clone + Send`):**
  - `join(client, account_auth) -> ClientLink`. `ClientLink` yields `Outgoing::{Frame, Text}`; the first item is a snapshot frame.
  - `command(client, Command)`, `poll_scale(...)`, `leave(client)`.
  - `dispose()`, which stops the actor, closes its venue sockets and settles pending jobs as unknown.
- **`connection()`:** the existing WebSocket wire becomes one consumer of `AccountHandle`. `hosts/server` is a second consumer.

Sizing: an earlier range of accounts per region came from a CI replay. It does not match production
and is no basis for sizing. CPU limits a server today, not connections or memory; the measured number
of accounts per server is kept in TEAL-1575. What the runtime is built for:

- **Runtime:** a multi-threaded tokio runtime for sockets, plus `TEALSTREET_ENGINE_THREADS` account threads. FrameServer's own example is single-threaded and caps the whole server at `max_connections` 256; neither limit applies here.
  - Each account still takes `ServerConfig` per-account limits.
  - The server caps sockets at `TEALSTREET_MAX_CONNECTIONS` (default 4096).
- **Reconnect pacing:** account starts are paced at 5 to 10 per second per egress IP, with jitter. A mass reconnect queues inits rather than stampeding venue REST and WebSocket logins. Queued inits still get their snapshot when they start.
- **Markets** are still loaded once per account; loading them once per venue follows the shared feed.

### Shared public feeds (TEAL-1575)

With `TEALSTREET_SHARED_FEED` the accounts of an exchange read its prices, books and candles off one board
(`hosts/native/src/shared_feed.rs`), which one source brings (`src/shared_feeds.rs`). Private connections, orders and
signing stay each account's own. The source always calls from the server's own address; an account's proxy or tunnel
carries what has its key and no longer its public data.

- **The source** is an engine without an account, on a thread of its own. Accounts share one when the options that shape
  the public data are the same (testnet, site, the spot, inverse and option switches). It starts with its first account
  and ends five minutes after the last.
- **The board** holds the newest state and no queue. Each account reads what changed since it last looked, so a slow one
  skips ahead and holds up nobody. What no account needs any more (a book, a candle, an option's price) the source drops.
- **Old prices** mean what they mean on a connection of its own (TEAL-1577). If one of the source's connections drops,
  the coins it brought count as old on every account until each is reported again. If the source ends, all of them do and
  the books are gone. The source says every flush that it is alive; after 45 seconds without that an account counts its
  prices as old by itself, so a source that hangs is noticed too. The next source brings everything whole.
- **A source that crashes or hangs** is replaced after 1, 2, 4 ... 60 seconds. It can only lose its own thread.
- **`shadow`:** each account keeps its own connection and uses nothing of the board. Every 10 seconds it compares, and
  counts a price only if it differs twice in a row while neither side has moved.
- **`GET /health`** has `sharedFeed`, the setting as it was read.
- **A new exchange** goes into `READY` only once its adapter values the account on `Venue::on_public_feed` and opens no
  public connection under `PublicFeedPolicy::Shared`.

### Per-user admission fairness and resident capacity

Possession proofs and account construction share `admission_fairness` limits:
at most eight outstanding operations per authenticated user, across sockets and
credential identities, and two pacing admissions per second per user. An
operation canceled before dispatch returns its concurrency place immediately.
The global pacer still permits at most seven starts per second, with its existing
up-to-60 ms jitter. It advances only on actual admissions, so canceled or expired
waiters leave no future timestamp reservations. Per-user pacing happens before
the global wait; a user's later work cannot reserve the global queue in advance.
Short disconnects preserve the user's pacing cooldown. Idle pacing records expire
once no operation or cooldown remains; at most 4096 user records are retained.
The existing per-identity proof serialization and composed deadline still apply.
Excess per-user work returns the typed `init_unverified` refusal with
`transient:true`, `stage:"capacity"` and `error_kind:"rateLimited"`; it does not
close the socket or change another user's admissions.

DELEGATED residents are bounded by `TEALSTREET_DELEGATED_RESIDENTS_PER_USER`
(default 64) and `TEALSTREET_DELEGATED_RESIDENTS_PER_BOX` (default 4096).
Both limits are read at startup; zero, malformed and overflowing values refuse
startup. Both live and retained residents count, as do reserved new
constructions and COSIGNED-to-DELEGATED upgrades. Existing-identity rejoins and
settings successors reuse their slot. The sizing check on 2026-12-07 found a
maximum of eight registered venue accounts per user, with p99 seven across 189
users; among 101 users seen within 30 days, the maximum was eight and p99 six.
The user limit leaves eight times that measured maximum. The box limit bounds memory use; it says
nothing about how many accounts a server can carry.

A full user quota refuses the new admission without removing live accounts.
The closed refusal is `kind:"admission"`, `reason:"delegated-user-limit"`,
`initRefused:true`, `attached:false`, `outcome:"notSent"`; full box capacity uses
`delegated-box-limit` and `transient:true`. It makes no credential-validity claim.
An explicit DELEGATED init may set connection-local `replaceRetainedAccount`
to one of its owner's disconnected account labels. Only the successful new proof
and construction can replace it. The target must remain the same retained actor
with no live holder at final publication, otherwise the request refuses with
`retained-replacement-unavailable`. Ambiguous and foreign labels refuse. A failed
proof or construction preserves the old resident. Successful replacement stops
that retained actor's algos and erases its key through the normal disposal path;
no live resident is selected automatically. The replacement label is not a setting
or identity field and remains bound to the exact pending proof.

`/health.delegatedMemory.lockingAvailable` is null before a lock attempt, true
after successful locking, and sticky false after any failure. A failure emits one
process-wide error describing unlocked key memory and the lock-limit action,
with fixed telemetry kind `delegated.memory_lock_unavailable`.
The box keeps serving and zeroizes allocations through the same ownership path.

### Per-user venue request budget and fair notification queue

`venue_budget` shares one allowance per verified user and venue family across
keys, labels, sockets, proofs, retained residents and settings replacements.
Sibling products (including Spot/inverse/PM/demo variants) share the same family;
changing a route, site or network does not reset it. Authenticated public-only
accounts share their owner's allowance too; only the anonymous shared public
engine remains outside user attribution. Existing global venue pacing and ban handling
still apply. This is a host request-count bound, not a replacement for each
venue's weighted limits.

| Lane                                      | Burst | Refill per second | Named constants                       |
| ----------------------------------------- | ----: | ----------------: | ------------------------------------- |
| Admission, startup, socket opens          |   192 |                 2 | `STARTUP_BURST`, `STARTUP_PER_SECOND` |
| Live reads, history pages, candles        |   240 |                 8 | `READ_BURST`, `READ_PER_SECOND`       |
| Writes and their owned read prerequisites |   128 |                16 | `WRITE_BURST`, `WRITE_PER_SECOND`     |

Sizing uses the eight-account maximum from the registered-account census above,
not the 64-resident quota as expected usage. The normal-heavy control admits
eight eight-read proofs and resident startups plus four socket opens
per account (160 operations), then eight reads and sixteen write operations per
second for ten minutes. Read burst headroom permits thirty seconds of those
reads at once; the write burst permits eight seconds of those operations. These
are explicit workload allowances, not measured outbound request percentiles.
The two-per-second startup refill is independent of #4142's existing two
**admissions** per second: each physical request spends its own unit.

The native HTTP preparation boundary charges every page and retry before route
preparation (and before signing for managed HTTP); a write's managed read prerequisites retain their semantic
request timeout/class while using the write reserve. Legacy POST reads use their
command ancestry rather than HTTP method; write readbacks retain that ancestry
through response and timer continuations. Deferred independent reads do not inherit
the preceding response's write allowance. Hyperliquid amend sizing/mark/role reads
and KuCoin trading metadata chains retain their own prerequisite ownership.
On venues with partial-result history contracts, later-page budget refusals retain
accepted rows with a closed typed `rateLimited/notSent` completeness record. Strict
rejection contracts (including BingX) return the typed failure without rows;
the first page still fails typed.
Shared HTTP session authentication
(Paradex JWT and Coinbase DRB) and GRVT builder authorization also use the write
reserve so reads cannot prevent prerequisites needed by queued writes. A budget
refusal of a builder check settles waiting writes with the same typed error;
its normal network-failure retries remain unchanged. Read-only venue actions never borrow
the write reserve. Probes force every class
onto startup. Typed socket writes charge before claiming their physical handoff;
opens use startup. Heartbeat, authentication and subscription maintenance on
already admitted sockets remain under the existing engine socket/interest bounds,
outside the request allowance: exhausting reads or startup cannot kill a live
socket's heartbeat or deny authentication maintenance. A transport regression
runs eight accounts' two five-second heartbeat streams for ten minutes with
the request allowance exhausted. A refused HTTP preparation or
typed socket write returns `kind:rateLimited`, `outcome:notSent` and the fixed
calm allowance message, without waiting, automatic replay or retiring its socket.
Earlier effects of a multi-leg action retain their existing uncertainty rules.
Command history, funding, identity, leverage and candle reads preserve the typed
pre-send refusal through venue callbacks instead of entering network retries.
A budget-denied GRVT login stays temporary under the existing five-second
session retry; it never marks credentials invalid. Protective band preflight
reads preserve the same typed allowance refusal before any cancellation.
No budget failure consumes another user's allowance or installs a venue-wide hold.

`MAX_PAIRS` (32768) covers eight venue families for each of the box's 4096
possible users. Only entries idle for `IDLE_TTL` (96 seconds, the longest full
refill) may be reclaimed at capacity; reconnecting never clears debt. Capacity
or poisoned state refuses the requesting operation and preserves existing entries.

The host notification outbox retains `MAX_OUTBOX` (1000) and `MAX_BATCH` (50).
`MAX_USER_OUTBOX` (200) gives an eight-account heavy user room for sixteen fill
notices and three lifecycle notices each (152), plus 48 spare notices. At either
cap, an incoming fill may replace only its own user's oldest fill or other
low-priority notice. Lifecycle notices retain priority: within the user cap,
they can replace another user's fill or low-priority notice at total capacity;
otherwise they replace their own oldest priority notice when necessary.
Failed batches return in order with the same user cap and lifecycle priority;
retried fills cannot evict another user's notice. The existing single in-flight batch adds at most 50
items outside the queued cap. Delivery, deduplication, retry backoff and bounded
drain flush remain unchanged.

Account identity:

- **Private accounts on hosted venues:** `(verified uid, identity digest)`, for both hosted signing modes. Each connection maps its account labels to that identity and receives its own label and current `instanceId` on account frames. Different labels for the same identity share one actor. This identity namespace is independent of venue-generic admission and possession proof.
- **Public and unhosted accounts:** `(userId, accountName)` retains its existing behavior.
- **Different users:** never share an account, even with equal names.
- **Unauthenticated public:** `__pub_bybit` is a single shared, public-only bybit account.

Label lookups use the connection's registered labels. A conflicting legacy
label binding is refused without rebuilding either account. Algo broadcasts
reach every registered label while counting each socket once.

The identity digest is lowercase SHA-256 hex. Its input starts with the UTF-8
bytes `tealstreet/identity/v1`, followed by three UTF-8 components: verified uid,
scope, and canonical public key id. Each component is prefixed by its byte length
as an unsigned 64-bit big-endian integer. Scope is the compact JSON array
`[family, network, site]`; testnet and demo networks and regional namespaces
remain separate. An absent site is the empty string. Credential trimming follows the venue's signer setup
policy. The digest uses no process salt. Account labels and signing secrets are
excluded. Private hosted settings fingerprints exclude public identity keys;
GRVT's login key and provider-captured API passphrases participate through
process-salted digests. Wallet IDs
use canonical public signing values. Lighter keeps its `(userId, accountName)`
label identity. See
`docs/plans/callers/hosted-account-identity.md` for host field requirements.

Settings changes on a held private identity use the admitted connection's
`msg` operation `applySettings`, with `data: {requestId, settings: InitPayload}`.
The settings must name the same label and identity. Replacement construction and
its captured authority checks succeed before retiring the resident account through
the existing settings-disposal path. A failed replacement keeps that resident;
DELEGATED retains the same provider. The captured token deadline is rechecked
before engine placement and publication; expiry keeps the resident intact.
The reply is `applySettings:done` with
`{requestId, success, result}` and the current registration's `instanceId`.
Parked holders and the DELEGATED resident copy participate in settings refusal.

Hosted remote sign requests include canonical `keyId` alongside the connection-local label.
Hosted private TWAP persistence carries the identity digest in `ownerId`.
Restoration requires that identity and can follow a renamed label. Public TWAP
books retain their existing persistence shape. Connection-local labels and
registration IDs remain the account binding at the hosted write-frame boundary.

Account construction, from `init`:

1. Validate `InitPayload`. Apply the same normalization as `buildHostedAccountConfig`: the key is passed through, and there is never an API secret.
2. Build options JSON for `safe_cex_venues::build_with_signer`:
   - credential refs only;
   - the remote signer's `options_json` (`remoteSigning: true`, `payloadSigner: false`);
   - `hyperliquidBuilder` with a whole, non-negative fee; an explicit 0 stays 0, and an
     unusable one is dropped so the engine uses its default (TEAL-927). The account
     fingerprint leaves out a builder that is the engine's own default (wallet and fee), so an
     init that names it and one that names none join the same account (TEAL-965). An explicit 0,
     another fee or another wallet still differs;
   - on OKX venues (`okx`, `okxeu`, `okxdemo`, `okxeudemo`, `okxspot`, `okxdemospot`) of a private account, the init's
     optional `okxBrokerId` becomes `extra.okxBrokerId` only when it is 1-16 ASCII
     alphanumerics (a valid OKX `tag`). Anything else, including a non-string, is dropped
     without refusing the init, and the engine sends the main code. COSIGNED and DELEGATED
     share this path; the box never looks the code up itself. The code is part of the
     account fingerprint (`extra`), so a device joining with a different code needs
     apply-settings, as for `hyperliquidBuilder`.
3. Get the routing plan from m26ps4's `resolve_routing_plan`. Build `NetworkTransport::with_routing(plan, token_provider)`. `token_provider` returns the socket's current `proxyToken`; after a resume it returns the new socket's token.
4. Register the account on an account thread, join this socket, and send a snapshot frame.

A construction error replies `msg` `{op:'error', accountName, data:[message]}`.
This is the same as `sendInitError`.

Unsupported venues, including saved BitMEX accounts, are refused before routing
or account replacement. Their error has `data:[message, {forceToast:true,
initRefused:true, kind:'unsupported', outcome:'notSent'}]` so the client stops
waiting for that account without disrupting other accounts on the socket.

Sessions and resume (same semantics as today):

- **Session id:** every socket gets a `resumeId`.
- **On close, `resumable=1` sockets:**
  - private accounts are parked under `resumeId` for 60s, bound to `userId`;
  - other accounts are disposed;
  - chases and TWAPs live with the account and keep running through the park (Sam, the COSIGNED blip window); a socket close no longer ends chases. A joining socket gets the algo store rows again.
- **Resume:** a new socket presenting `resume=<id>` with the same `userId` adopts parked COSIGNED accounts only when its first frame is `resume {resumeProof}` carrying the proof issued to that session (TEAL-376). The URL id alone resumes nothing and takes no live session over; any other first frame is handled normally after a `session {resumed:false}`, so the client joins with a fresh proof. A user the router has fenced, or a user drain is moving, when that frame arrives resumes nothing either, and both are checked again after a takeover's wait; `Registry::take_over` itself refuses without the open session's proof. The 60-second grace is a deadline checked at every claim, not only the expiry timer. It receives `session {resumed:true}` when at least one account resumes. DELEGATED accounts are not adopted at open. The socket whose resume consumed the id (and only it) may claim each parked DELEGATED label, within the same grace, with `init {signingMode:"delegated", resume:true, resumeProof}` and no `sealed`. `resumeProof` is the parking socket's in-band session-frame value, never sent in a URL; owner, label, venue, identity digest and handover settings must match the parked account. The claim keeps the resident actor and signer, with no key offer, handover or venue probe (AGT-54). Any mismatch, an expired grace, a foreign or second socket, a router fence or the DELEGATED kill switch answers the transient `resume_unavailable` init refusal, and the client falls back to the ordinary handover. On an account a Cosigned choice barred (a release or an AGT-383 in-place return), the refusal is the permanent `mode_released` instead. Unclaimed parked holders retain their original expiry; a sealed init always takes shared admission.
  - Its first `init` with an identical fingerprint keeps the account and sends a snapshot.
  - A different private fingerprint is refused until an admitted client uses an
    explicit settings action; parked clients and resident copies keep their settings.
    The top-level `apply-settings` resets before re-init; identity-bound Bybit
    accounts also support the staged `msg applySettings` action described above.
- **Resume alias:** a used `resumeId` stays valid as an alias for 120s, which is `RESUME_ALIAS_MS`.
- **Grace expiry:** parked accounts are disposed with the reason `no browser for 60s`, recorded in the order audit log. No browser is attached to tell, so when chases or TWAPs were running the registry keeps one notice per (user, account) and sends it as an `error` on that account's next init; it is dropped once delivered or after 24 hours.
- **Stop notices name their algo.** Every "Chase on X stopped: …" or "TWAP on X stopped: …" (live, break-glass, SIGTERM, grace expiry, failed signer) is its own `error`, `data: [message, {forceToast: true, algo: {kind: "chase"|"twap", id}}]`, where `id` is the algo's `activeChasers`/`activeTWAPs` row id, so the page dedupes exactly. Errors the page missed still arrive joined in one notice without `algo`.

## Remote signer (claude-4yjlw0)

This has landed as the crate `safe-cex-remote-signer` (`sdk-rs/hosts/remote-signer`, #2381). `src/signer.rs` only wires it in.

- **`SignerLink::new(socket_id, outbox)`:** create one per account. `socket_id` is a `u64` the server assigns per client socket. It is the twin of TS `WebSocketRemoteSigner`, which is also per account.
  - `Outbox` is `Arc<dyn Fn(String) -> bool + Send + Sync>`. It queues one text frame on the account's owning socket and returns false when the frame was not sent.
  - The frames are `{"t":"sign-req","d":RemoteSignerRequest}`, with `t` first, and the timeout is the 15s `SIGN_TIMEOUT`.
- **`remote_account(link, venue, Some(accountName), engine_options_json)`:** returns a `RemoteAccount` with:
  - `provider`, which you pass to `build_with_signer` / `FrameServer::add_venue_with_signer`;
  - `options_json`, which you construct the engine with;
  - `on_fatal(cb)`, which fires once after 10 consecutive failures spanning at least 30s. A timeout is not a failure here: only an error or undecodable answer, or a socket that cannot take the request. It disposes the account, and the page re-inits when its pong no longer lists it.
- **Input:** `engine_options_json` holds the options the server would otherwise build. That includes the public `key` and an optional `passphrase`, with no secret.
- **Output:** `options_json` has those fields stripped and carries `signing` (opaque refs), `remoteSigning: true`, `payloadSigner: false` and `publicMode`.
- **`sign-res`:** call `link.resolve(socket_id, d)` only on links of accounts this socket joined. A `sign-res` names only its request, and one socket carries every account's requests, so every `sign-req` has a fresh random id: a venue-wide fixed id let one account's reply settle another's request (TEAL-1098). A request resolves only from the socket it was sent on, and only once. An oversized field settles as an error.
- **Resume:** on park, call `link.suspend()`. A sign already sent keeps waiting, and a sign requested while suspended (an algo order during the gap) waits for `attach`. Both wait within their one 15s `SIGN_TIMEOUT`, then fail as unavailable without counting toward the fatal streak. Neither is queued past the timeout, and the chase or TWAP reports the failed placement. On resume, call `link.attach(new_socket_id, new_outbox)`, which re-sends every pending sign over the new socket; only that socket's answer resolves it, and a sign it cannot take aborts. On dispose, call `link.mark_unavailable()`, which aborts everything. A resume naming a session that is still open for the same user (its socket dropped with no close frame, so the 30s idle check has not fired) takes it over: the old socket loop is told to close now, parks its accounts, and the new socket resumes them (`Registry::take_over`), so an abrupt blip is a resume, never a re-init. A sign that times out with nothing heard from its socket since it was sent is `Suspended` (no browser), not a signer failure, so the blip never counts toward the fatal streak.
- **Echo:** `link.send_echo()` alternates bare and padded-to-last-sign-req probes, one outstanding at a time. Feed `echo-res` `d` to `link.echo_res(d)`, which returns `(rtt, EchoSize)`.
- **Wire coverage:** the wire is the existing browser responder's ws-auth wire. That covers:
  - the HMAC families, with hex, base64 and hex-base64 encodings, a passphrase Present, and the extraData codecs `secondsTimestamp`, `bybitExpiry` and `binanceSpot`;
  - `bitunix-double-sha256`;
  - `hyperliquid-address` and `hyperliquid-l1`;
  - `lighter-tx`;
  - `paradex-public` and `paradex-stark`.
- **Address and key binding:** Hyperliquid's address and Paradex's Stark key bind through the engine's owned address setup (`create_public_address_setup`). This needs the native host's `address-nonce` feature for those venues.

### Signing correlation in the journal

`sign.timeout` records the SHA-256 `request_id_hash`, original `sent_socket_id`
(or null before enqueue), current server `socket_id`,
monotonic `request_age_ms`, `attachment_age_ms`, `last_heard_age_ms` and a closed
`cause` (`unanswered`, `suspended`, `held`). Attachment age is time on the
current link attachment, not the lifetime of the browser tab. The original
15-second deadline and all response/ownership/fatal guards are unchanged.

**Silent browser (TEAL-824).** COSIGNED signs only in the page; a hidden tab's
page can stop running while its worker keeps the socket heard. A sign request
that times out on the current socket after a frame was heard marks the link
silent. While silent, an HTTP `GET` sign request (a read) is sent only when no
other request waits on the browser; the rest wait inside their own 15 s and fail
NotSent as `held` (`Signing provider is unavailable`, not counted toward the
fatal streak), never sent. Writes, WS logins and setup are asked as before. Any
`sign-res` from the signing socket, even one past its deadline, an `attach`, a
return or a promotion ends the silence and releases held reads at once. The one
read still asked is how a woken page is noticed. A hidden COSIGNED tab cannot
co-sign; DELEGATED is the mode that trades in the background.

After all authenticated Session resolvers decline a reply,
`sign.response_unmatched` records the same ID hash (null for a malformed ID),
receiving `socket_id`, `socket_age_ms` and that socket's saturating
`unmatched_count`. Samples are limited to one per second per receiving socket;
`coalesced_count` preserves suppressed counts on the next sample or a final
socket-close summary with a null ID hash. No per-request diagnostic map exists.
Correlating sampled hashes distinguishes a reply to a timed-out
request from one seen on a different socket; an unmatched line alone does not
assert which case occurred. No request history or response payload is retained.

These warning lines are journal-only. IDs are always hashed because incoming
reply IDs are untrusted; signatures, bodies, keys, labels and user IDs are never
included. A timeout with a recently heard worker does not prove that its page
thread was able to sign; missing replies alone do not prove a routing fault.

## Routing (claude-m26ps4)

The module is `safe_cex_native::routing::resolve`. It sits beside the
`RoutingPlan` type that `NetworkTransport::with_routing` already applies, so the
server gets no new crate dependency.

Interface:

- **`account_transport(exchange, AccountTransport{tealstreetProxy, tealstreetTunnel, proxyRegion}) -> ResolvedTransport`.**
  - It ports `resolveAccountTransport`.
  - It also ports the metadata defaults that `accountToExchangeOptions` applies to a hosted account: `requiresCors`, `enforceWsTunnel`, `supportsTunnel` and `privateProxyRegions`.
- **`resolve_routing_plan(exchange, &RoutingInputs, real_rest_base_url) -> Result<RoutingPlan, RoutingError>`.**
  - `RoutingInputs` is the routing-relevant subset of the normalized `ExchangeOptions`: `tealstreetProxy`, `tealstreetTunnel`, `proxyRegion`, `bybitSiteId`, `tealstreetWsRoute`, `publicDataOnly`, `hasKey`, `payloadSigner`, `overrideProxyUrl`, the presence of a secondary key, secret and passphrase, `secondaryProxyUrl`, and the presence of a passphrase.
  - It carries no credential values and no JWT.
- **Relay:** off, as on today's hosted server, which never calls `setWsRelayEnabled`.

It reproduces the TS resolver exactly for the hosted (Tealstreet transport) case,
using the Vultr hosts from after NX #8306. Hosted shares the browser table:
tunnel, relay, proxy Worker and public CORS.

- **Source of truth:** one generated JSON file holds the per-venue routing data: the routing table, metadata transport flags, the `TOKYO_EGRESS` list and the hosts. A vitest test fails if the JSON drifts from the TS.
- **Goldens:** a vitest file records the TS `resolveEngineRoutingPlan` output, and a cargo test asserts the Rust output equals it.
  - Venues: every core venue (binance x4, bybit x4 plus hyrotrader, okx x4, bitget x3, Hyperliquid plus spot, blofin, bingx, lighter plus robinhood, paradex, phemex).
  - Matrix: proxy, tunnel, region, site, publicOnly and secondary.

The server calls it once per `init`. `CONNECT_REGION` supplies the region
default exactly where the TS server reads it.

## Crate layout (`hosts/server`)

    src/main.rs       env config, runtimes, signal handling
    src/config.rs     environment surface (table above)
    src/http.rs       axum router: /health, /capabilities, upgrade
    src/auth.rs       RS256 proxy JWT verification
    src/envelope.rs   serde types for every message above, golden-tested against server.ts shapes
    src/session.rs    per-socket task: envelope, keepalive, idle timeout, echo, reconcile
    src/accounts.rs   account threads, (userId, accountName) registry, park and resume
    src/methods.rs    callMethod to engine Command
    src/frames.rs     FrameServer Outgoing to msg frame/notice mapping, base64
    src/signer.rs     4yjlw0 (wires safe-cex-remote-signer)

Dependencies: `axum` (with `ws`), `tokio`, `jsonwebtoken`, `base64`, `serde_json`,
`safe-cex-native` and `sentry`. `sentry` runs without default features: only
its panic event builder and the reqwest transport, over the rustls/ring stack the
server already links. There is no native-tls, no host contexts and no sessions.

## Algos (claude-tbz5hr chaser, 55ao7t TWAP, zs5e83 exec)

Algos run server-side on the account's thread. They sit on the same `AccountHandle`
a socket uses, as one more in-process client:

- **Store:** `join()` yields the snapshot and then every flush frame. An algo keeps its own `FrameApplier`-equivalent Rust store, decoding with `safe_cex_engine` frame reading. The store is never shared mutably with the engine.
- **Commands:** `command(client, Command)` gives a completion through the same done notice. The no-retry and orphan rules apply.
- **Timers:** a tokio `LocalSet` on the account thread, so algos may hold `!Send` state beside the engine.
- **Lifecycle:**
  - Algos are owned by the account entry in `accounts.rs` and die on dispose. Chases and TWAPs keep running while the account is parked.
- **Wire:** algo ops (`chaser:*`, `twap:*`, `exec`) reach the algo through a registry in `accounts.rs`: `fn algo(op) -> Option<&dyn AlgoFactory>`. Replies use the existing op names.

### Hosted risk policy delivery (TEAL-656)

A current DELEGATED registration sends `{"t":"risk.policy","d":{accountName, instanceId, revision,
mode, plannedStops, frozen, excluded, owned}}`. It is bound to the socket's joined registration and
supplies no order authority; a COSIGNED one is ignored.

- **`mode`** has effective `enabled` and `autoStopLoss` booleans and, for a governed account, its
  resolved max loss, buffer and floor. Off and exempt both report disabled. With `revision` it is all
  the automated-opening gate reads (`Running::automation_risk_policy`, the highest reported; none
  reported stays distinct from revision zero).
- **The records** are the settings values `trade.enforcedRiskPlannedStops`,
  `...AutoStopFrozen`, `...AutoStopExcluded` and `...AutoStopOwned` (`holds` included), from the same
  settings read as `mode`, `{}` when empty. A client sends its own account's rows only, so the frame
  stays well under the socket's 256 KiB. The box reads just the rows under `accountName` and files
  them under the name the resident runs as (`RiskPolicy::delivery`).
- **A report with any record missing never starts the resident**, which would manage positions the
  trader excluded and could not know its earlier stops. Web sent only `mode` when this shipped, so
  such an account's pages keep Auto SL. If one names a newer revision than the resident has, the
  resident stops writing and says `client`, until that revision or a later one arrives whole.
- **`unsendable: true`** beside `mode` says the client has records it cannot send (unreadable, or over
  its size limit), so the resident's may be out of date. Absent means false.
  - At the revision the resident has, or a higher one, it hands Auto SL back: the resident stops
    writing and says `client`. It cancels and moves nothing, so the resting stop stays. A stop change
    already sent finishes first, under the delivery fence below.
  - It stays handed back until a whole report arrives at that revision or a later one.
  - Without the marker, a mode-only report at a revision the resident already has whole changes
    nothing: older pages and phones send that. A lower revision is ignored either way.
  - A marked report is read as mode only, whatever records it carries.
- **An equal revision is delivered again.** The settings route does not raise it for an exclusion,
  a planned stop or an ownership change. The resident then takes the exclusions, planned stops,
  ownership and holds; the mode and frozen max loss need a newer one. An older frame is dropped by the session.
  Send a report after every settings read or save that changed any member, and at each handover.
- **Each delivery fences the resident** from `Account::deliver_risk_policy` until it is applied: the
  delivery carries a token (`Running::risk_transit`), and neither admission nor a queued write's
  authority passes while one is out.
- **A max loss the resident froze** survives a delivery that never carried that trade's record, since
  only a page can save one. A page's own record wins, and Auto SL off ends it.

### The server reads the policy itself

With `TEALSTREET_RISK_POLICY_URL` (https) and its own key `TEALSTREET_RISK_POLICY_TOKEN` the server asks the web app
for a user's policy and hands each DELEGATED account its own, so a change reaches an account no client is connected to
(`src/risk_policy_read.rs`). Unset, clients alone report it, as above.

- **The web route:** `POST {userId, accounts: [label]}` answers `{revision, accounts: {label: {mode, records?,
  unsendable?}}}`, all from one stored row. Each entry is what a page reports for that account, by the same function, so
  the rules exist once. `named: false` marks an account the stored settings do not know by that name, perhaps because it
  was renamed: the server takes the mode and keeps the records it has.
- **Why it reads.** Not on a clock, but for the minute-by-minute tries during an outage. A read follows
  `POST /proof/risk-policy` from the router, an account that starts, a client that joins one, and a client whose report
  differs from the last read. One read at a time per user; a reason that comes up during one starts another after it.
- **`POST /proof/risk-policy {userId, revision?}`**, Access-checked like every `/proof/*` route. The router sends it
  after each save, with the revision where the save raised one; an exclusion, a planned stop and the ownership record
  raise none. Should the stored revision still be older, the server reads again after 0.25, 0.5, 1, 2 … 10 s, and never
  takes the older one for it. The answer `{applied, revision, accounts}` comes after at most 3 s. `applied` is true once
  every DELEGATED account of the user here has taken a policy whose read began after this message, or there is none; the
  router asks again until it is. 404: this server does not read. The messages are in
  `tests/data/risk-policy-messages.json`; the router's code and that file change together.
- **`X-Tealstreet-Risk-Revision: <n>`** on an upgrade, believed only beside a valid Access JWT, names the newest revision
  saved. A user who moves here while a save is on its way is then read until it shows, though the word went to the
  server they left.
- **A client's report is taken as before, and the stored row decides.** Where the two differ at one revision the next read
  follows at once.
- **Who may read:** a new or replaced exchange server must be added to the Vercel firewall rule "Risk settings only for
  the exchange servers" before it goes live. Otherwise each of its reads is refused, the last settings stay, and the
  alert `RiskPolicyUnread` fires.
- **Nothing usable for a minute:** the account keeps its last policy and its resident is told (`Input::PolicyUnread`),
  that account's alone. Its stops stay at their prices and their sizes follow the position, as at an old price
  (`StoreView::stops_stay`); a side without one gets its stop by the last policy. The trader is told once. Auto SL on
  with records that are missing, no objects or unparsable counts as nothing usable, since it could place a stop on a side
  the trader excluded; the account is never given the mode without them, which would hand Auto SL to a client that is not
  there. Off needs no records. An outage is then tried again every minute; bad records only for the next reason to read.
  A 429 is a failed read too, and nothing is asked until its `Retry-After` is over (at most a minute).
- **Whose records:** an account is read by the name its last client used. Where another account's client used the same name
  later, it is that one's, and the first takes the mode alone, asked for under a name no settings hold.
- **A read overtaken by a new reason is dropped** before any account sees it, and another follows.
- **Reads that work and never show the revision for a minute:** the save never landed. The stored policy stays, nobody is
  alarmed, `applied` is true, and one more read follows after five minutes.
- Nothing of a user is logged.

### Resident Auto SL (TEAL-835)

`src/resident_auto_stop.rs` runs `safe-cex-enforced-risk`'s Auto SL maintainer (`host::maintainer`,
the policy the web page runs) on a DELEGATED account's algo thread, over the same account port.
Its book is the CLI gate's (`cli_gate::read_store_book`): the store alone, every resting opening
reserved on a fresh ledger, less the filled lots `LandedFills` proves the position holds (TEAL-1150,
`algos/enforced-risk/README.md`). Plan of record: `REALTIME_EVENTS_v1` §14–15 in the monorepo.

- **Order coverage (TEAL-935).** On a venue declaring `Venue::reports_unreadable_orders` (OKX,
  Phemex: every order keeping its list stale reaches the user as `orders.unreadable`), the resident
  plans, writes and releases holds only on a current list (`OrderCoverage::Current`): a hold is
  released after a native read confirms the projected `OrderView` (order revision plus freshness
  generation), a write is admitted only on that view (`command_from_order_view`, refused `notSent`
  with `RESIDENT_ORDER_VIEW_CHANGED`), and a frame restoring freshness wakes the waiting resident.
  Every other venue keeps the loaded-list gate it had before (`OrderCoverage::Loaded`), since its
  list can stay stale with nobody told. When the list is stale only for `Store::orders_stale_symbols`
  (TEAL-992) the resident pauses those symbols alone: no plan, write, hold release, flat proof or
  closed-trade reading on them, their known stops kept, and every other symbol maintained. An
  unreadable order on no known market, or a gap, pauses the account. The waits, `risk.autoStop.paused`
  and `risk.autoStop.resumed` below are then per symbol. Each wait's start
  (at most one a minute, or once that minute ends) and its end with the duration are journal lines.
  A wait that lasts `ORDER_WAIT_NOTICE_MS` (a minute) while the resident is the writer sends
  `risk.autoStop.paused` (`ordersUnconfirmed`) once for each open side it maintains (excluded sides
  are not), through `AlgoNotify::push_risk` like `risk.autoStop.failed`. A shorter wait sends
  nothing. A told side is marked `paused: true` on its entry in the holds record (`HeldSides`), so
  the mark crosses a same-box rebuild in memory and a move with the client's saved copy, and no
  second pause is told for it. The mark has its own time, `pausedAt`, and merges by it alone:
  marking or clearing it never moves the entry's `at`, which a successor reads as when the stop was
  held, so it can never claim a stop the trader took after that. An entry holding only a mark is
  not idle, so a same-box rebuild keeps it. `risk.autoStop.resumed` goes once per marked side, and clears the
  mark, from whichever resident first writes on a current list: the one that told the pause or any
  successor (rebuild, reconnect, handover, a router fence's new owner). An abort or crash with no
  successor sends nothing; the next owner clears the mark if the record survived. The record
  reaches another box only through a client's saved copy, and the box sends it only to live holders,
  so two gaps remain (as for holds): a pause told while no page is connected, then a box restart or
  move, ends with no `resumed` (the client has the stored `paused`, the next box no mark); and an
  all-clear sent and cleared while no page is connected, then a move, leaves the client's copy
  marked, so the next box sends a second `resumed`. An exit that
  stops the server updating the stop never sends `resumed`, which would be untrue; it ends the
  pause without a notice, and the client learns of it otherwise:
  - Auto SL turned off (a delivered policy with it off, or the side excluded): the client's own
    setting; the resident clears the mark without a notice.
  - Account no longer server-run: `account-signing-mode` (`actualMode: cosigned`) to the joiner,
    `mode_released` to other DELEGATED devices.
  - Account removed: the client's own dispose.
  - Key gone: `delegated.shutdown` at the retention deadline, `account.keyRefused` when the venue
    refuses it.
    Both kinds rank with `risk.autoStop.failed` in the event link's outbox. Copy keys:
    `trade.enforced-risk-auto-stop-paused-ordersUnconfirmed` and `trade.enforced-risk-auto-stop-resumed`.
- **Writer.** It sends only while all hold: `TEALSTREET_RESIDENT_AUTO_STOP` on (the default; read
  once per process), a client delivered the account's policy (`AlgoInput::RiskPolicy`, highest revision
  kept; see "Hosted risk policy delivery" for what an equal one brings), the
  resident key can still sign (`ResidentCopy::available`, false on a poisoned lock), the account
  is still the published one (its holders not disposed: a settings successor sharing the key
  keeps it signing, and the old host reads its `Dispose` only later), the account's disposal has
  not begun, and no live client writes it (a standing-down holder does not). Each send rechecks, so a client that attaches mid-round
  ends the round, as does a delivery queued during it; queued deliveries are all applied before
  the next round. `Account::deliver_risk_policy` is the one ingress (`risk.policy` lands
  in it): it publishes the revision on the account (`Running::risk_revision`) before the algo
  host reads it, so a round on an older revision yields, and stops before its next write, even
  while the newer one still waits in the host's inbox. A client whose DELEGATED init (or resume)
  carries `autoStopStandsDown: true` (TEAL-838; web and mobile send it for a DELEGATED registration)
  does not count as a writer; every hold path records it before the hold (a refused hold restores
  what it was), and any other mode clears it. The algo host reads whether any live holder
  maintains, and a count of maintaining holds ever recorded (a held socket that stops standing
  down counts too); any other live holder makes the account the client's. It never takes the TEAL-648 lease.
- **Says what it places to pages it cannot see (TEAL-1248).** A LOCAL page on another device never attaches here, so
  neither side saw the other and an account could get two stops. A client's `risk.policy` may name the opaque `lease` key
  its pages claim the TEAL-648 lease by. While the resident is the writer and Auto SL is on, or where it gives filled parts their stop
  (`filledPart`, TEAL-1292, Auto SL on or off), the event link repeats
  `writers {owner, lease, covers}` every 2 s (`event_link/writers.rs`); the hub shows it beside that lease and such a page
  leaves the covered stops to the server. `covers` names every kind of stop the resident places, so a new kind must be
  added in `say_cover`. Any end (a client takes over, Auto SL off, a stop, a drop or a panic) goes at once; a dead box or
  link lapses in 8 s and the page places again. With no key nothing is said. Two stops for a while beat none.
- **Says nothing it cannot do (TEAL-1248).** The resident drops the cover when a placement was refused or failed, and when
  it has waited `COVER_KEPT_MS` (8 s) for current lists, for a placement's answer or for an unknown one's outcome; a
  shorter wait never flips the maintainer. Either list out of date counts on every venue, also where the resident still
  plans on it: a position opened meanwhile does not show there. So does a list out of date for one symbol only
  (TEAL-992): the cover speaks for the whole account. A rate-limited placement counts as an unknown one. It keeps trying, and its `writers` entry says `asks`: the hub answers `pages`
  with what the page holding the lease says it places. The resident stops writing only while such a page says `autoStop`,
  or `filledPart` with Auto SL off (`page_places`), so with no page, an older page or an older hub it writes as before. The cover comes back once the lists
  are current and the failed side holds its stop, is flat or is excluded, with the takeover below. The settle is skipped
  only when the hub just said no page places them and none did meanwhile.
  **One write stays its own (`cancel_orphans`):** on Coinbase US futures, where reduce-only is not enforced, it still
  cancels a stop it placed whose side is flat, once both lists were read again since it saw that. The page cannot: the
  stop has no tag, so it takes it for the trader's. A refused cancel is told once and tried again after 2 s, then up to 60 s.
- **Takeover from a page it could not see.** When it starts saying so, its first write waits `TAKEOVER_SETTLE`, and the
  maintainer (`MaintainerState::take_over`) removes no extra stop on a symbol until a complete positions list and an
  orders read, both later than that, are in. An extra that read shows goes only at the kept stop's price or farther: the
  nearer one TEAL-692 would remove stays. Where the engine can prove no such read, the extra stays: the read is asked for
  again with a capped backoff for as long as it is wanted, and logged once when that passes a minute.
  A page's stop is known by the auto stop tag, or as the whole stop holding the side's one slot. Where a venue lists it
  with neither, the resident waits `OWNERSHIP_GIVE_UP_MS` (30 s) and then places its own beside it, and both stay.
- **Not on Coinbase spot (`refuses_auto_stops`).** It holds no position for a stop to protect. The resident sends nothing
  there, tells a joiner `client`, and logs why once per account host. Coinbase futures and perpetuals are maintained since
  TEAL-1122 ("Coinbase US futures" below).
- **Advertisement.** When the writer changes it broadcasts `msg` op `auto-stop-writer` with
  `{autoStopWriter: "resident" | "client"}` to live holders, and sends it again to each joiner
  even when it did not change: a joiner is answered as its join is taken, also while a write waits
  up to `WRITE_ANSWER` (60 s) on the venue, since the box counts a standing-down joiner as no writer
  from its hold on. While a write waits, a joiner (one that maintains Auto SL itself included) and a
  stop are answered with the writer the resident acts as (a stop sends nothing until then); the
  change goes out once that write
  settles, after its hold is recorded and the holds record (`auto-stop-owned`) published, so the
  record that names the resident's stop goes out before a page is told `client`. A page knows the
  stop from it only once clients read that record (TEAL-918, below). It says `client` on every exit: a stop, and a panic (the
  algo host's task guard); an abort (dropping the resident: an algo host dispose or router fence)
  says it at once, even with a write unanswered, since nothing runs after it. A standing-down
  client stops its own maintainer while it reads `resident`, and holds back after each init or
  reconnect until it hears (5 s at most); an older box sends nothing and an older client sends no
  flag, so both fail toward the client writing. A same-socket re-init records the flag again, so a
  flip is heard.
- **Takeover settle.** When the resident becomes the writer after live clients were told `client`
  (in a round or not), or after a client that maintains held since its last read (the count
  rising, from zero, so one that came and went before any read counts), it says it writes at once
  but waits `TAKEOVER_SETTLE` (2 s, the web's takeover settle) from that moment before its next
  write, so a placement that client had in flight shows first. A holder released or parked on a
  socket close wakes it, so the settle usually starts then; a departure it hears during a write, or
  one with no wake (a detach), is seen at its next read. A maintaining client that joins, queues
  its own stop and leaves after a write's settle check read the count, before that write's
  admission, makes admission refuse it (the count rose past the one it carries), and the settle
  starts again from the refusal, with a recheck when it ends (#4464 review J2).
- **Stops for filled parts (TEAL-1292).** Where `attachedStopStartsWhenWhole` is set (Hyperliquid
  perps, BloFin, Bitunix, ApeX), each round ends by asking the engine which partly filled entries are due a stop of
  their own (`VenueAction::FilledPartsDue`, `sdk-rs/engine/src/cover_due.rs`) and sends one
  `CoverFilledPart` at a time, Auto SL on or off. It needs a delivered policy and goes out under the
  same checks, admission and authority as an Auto SL write (`may_send`), so a client that writes the
  account stops it. A failure is a `warning` to the clients. A refused or unknown one is told once
  and tried again later; the command itself never sends a second stop while the first may still land. One
  that was not sent is only logged.
- **Risk events (TEAL-984).** A stop placement that fails sends `risk.autoStop.failed`
  `{symbol, side, reason}` (T1 the stop price) over the event link
  (`AlgoNotify::push_risk`; `DELEGATED_RETENTION.md` "Host notification lane"). Reasons
  are closed: `notSent` (the engine proved it unsent), `venueRejected` (refused, no order kept) and
  `unconfirmed` (no answer, an unreadable one, one that may have rested, or a stop taken and not listed
  15 s later: its side is held); the
  set is closed in the events crate (`AUTO_STOP_FAILED_REASONS`, enforced by `validate`). Once per
  position side, so a retry loop never pushes each attempt; a stop never listed is told once each
  ("A stop taken and never listed"). The side is armed again when it holds
  its maintained stop again, whoever placed it: a placement the venue acknowledges, a held placement
  found resting, or an authoritative orders read (loaded, not stale) showing a working loss stop of
  that side the policy owns whose id was not resting when the side alerted (a page that took the
  account over placed it; a handover that placed none leaves the side alerted). The ids resting at
  the alert are recorded with it, so the stop a refused move or WOO growth part leaves behind never
  arms the side, and neither does a page's amend that keeps its id. It is also armed again when an authoritative positions read shows
  it flat (`side_open`: a read still loading, or incomplete without the row, proves nothing)
  (REALTIME_EVENTS_v1 §6.4). The set is in memory: a rebuilt
  resident or a box restart may send a side's event again, under a new id. A side skipped because
  an earlier stop may rest sends nothing more, nor does a write its authority fenced after
  admission: a maintaining page joined, the key went back to a client, or a newer revision arrived
  (the resident replans, and a failure then is not fenced). `risk.gate.refused` belongs to the
  automated-opening gate (TEAL-985), which is not on this box yet.
- **Holds.** The maintainer keeps the web's 15 s loosening hold, 30 s own-write hold and its skip
  of attached legs, against writers it cannot see (a LOCAL page).
- **Distance refusals (TEAL-971).** A stop the venue refuses for its distance is re-priced
  inside the band the refusal teaches, in the same round, as the web does (TEAL-643); a refused
  price waits out its backoff before it is sent again. The policy is the crate's (its README,
  "Auto SL distance refusals").
- **Telemetry (TEAL-631).** Every Auto SL record the crate emits (`Event::Record`: decisions,
  writes with the venue's code, lifecycle, unprotected windows, gate refusals; see the crate's
  README) is one journal line, `resident auto-sl <type> key=value ...`. A window and a failed write
  log at warn level, the rest at info. The run loop also wakes for the next window due
  (`next_unprotected_overdue`). A window still open after 20 s logs at error level and sends one
  `resident_auto_stop.unprotected` Sentry event per episode, carrying only the verified user, user
  tag, venue, the closed reason (`target`; not `cause`, which would make it a transport warning),
  error kind and a venue code only when short and plain: never the account name, a symbol or an
  order id. Telling live clients `client`, or a round ending with a client writing, ends the
  resident's open windows (`handedOver`), since their pages watch those sides from then on. A
  symbol left with nothing ends its windows (`flat`) and its telemetry memory goes with it.
- **Writes.** Stops are reduce-only `stop_market`, triggered at the price, good till cancelled,
  amount 0 for a Full stop, carrying the auto stop tag where the venue keeps it (below) and no
  caller id elsewhere; the resident remembers the ids it placed. They trigger
  on mark wherever the venue's metadata lists mark (`sl_trigger_type`, from the crate's
  `auto_stop_trigger`, TEAL-755); elsewhere no source is sent and the venue's default stands.
  KuCoin Futures keeps its default (last) until it keeps mark fresh without an open book, and
  Coinbase lists mark only on its USDC perpetuals. The
  price is still chosen against last, so a stop within the mark/last spread may trigger at once. A journal
  line `resident auto stop <kind>` precedes each write's order audit line. Outcomes map as TS
  `mayHaveTakenEffect`: `notSent` and `rejected` with no kept order took no effect (the maintainer
  backs off; a refusal made while the private connection was down is tried again once it is back
  and the orders were read since, TEAL-1060); anything else, an unreadable placement answer included, may rest. Hosted completion
  retains the refusal kind and venue code. A definite BloFin whole-stop refusal with `102114`
  backs off like any first-stop refusal (10 s doubling to 3 min) and also holds the side until a
  loaded, non-stale order view shows the slot empty. A whole-position take profit on that side fills
  the slot too, but there the resident's stop is sized to the position, as on WOO, which ends the hold; beside
  the trader's whole stop it places none (TEAL-939, TEAL-1041). The observed stop gone, or a same-side whole-stop cancellation dated after the
  refusal, releases it at once. The observed stop gone does so only until it is refuted: once a stop sent
  before its backoff ended is refused again, later ones wait the backoff out, or a view that keeps dropping
  the order would draw a refused stop each time. The backoff lasts until an own whole stop is placed
  or kept, or the trade ends (the hold too, on an out-of-date order list as well, TEAL-1011): it outlives a sized stop, which is kept until a refuted backoff ends. A complete post-refusal relist that lists no
  blocker explains nothing, so it releases only once the backoff has run out, and repeat refusals keep
  growing it (TEAL-995; it used to resend at every relist).
  One refused with the private connection down is tried again once on the reconnect, refuted or not, and
  a refusal then backs off from 10 s again, as on the web (TEAL-1060). Keeping an own whole stop ends the hold.
  A trade closed and reopened between two views is never seen flat, so its position tells the two apart: an entry
  that moved on a position that did not grow forgets the slot 10 s after the last refusal, and a position that grew,
  which may be an add, ends its backoff then and still needs a relist, so 10 to 20 s. Neither is sooner, since an
  entry can move on every update. Forgetting the slot forgets it was refuted too, so an entry that keeps moving beside
  a view that keeps dropping the order draws up to about two refused stops per 10 s, as on the web. One reopened at
  the same entry and no larger still waits the backoff out (TEAL-1063).
  Each refusal keeps its warning, with BloFin's reason, up while the side is held. A new read cover
  wakes a held side even if the order rows are unchanged (TEAL-969).
  A placement that is or may be resting holds its side (`Unresolved`), reserved inside the admission step before
  the command is queued, so a task cut short mid-write leaves it held; only a proven no-effect
  answer frees it. Nothing on a held side is maintained (no placement, amend or cancel), past the
  maintainer's 10 s frame hold too. An acknowledged one holds until an authoritative read of the
  orders (`loaded.orders`) shows a working (`Open`) protective stop of its symbol and side under
  one of the ids its answer returned (an id alone could be another symbol's order; a row still
  creating, updating or cancelling keeps it held), or shows such a row closed or cancelled, or
  one of its ids filled with no row of it live and its position side proven flat by the crate's
  `side_open` (a partial fill, an incomplete positions read with no row, or zero contracts with
  notional left keep it held; TEAL-898 1). For Orderly, a native terminal stop-loss execution can also settle an acknowledged
  group when its symbol, side and group ID match and authoritative orders show no live stop in
  that group. The native adapter joins a consistent terminal stop-child execution to an
  authoritative flat observation of the guarded side at or after the fill. Both need venue
  timestamps. A replay can supply a missing timestamp without invalidating an in-flight position
  read. A contradictory quantity or an inherited root status cannot prove the child terminal.
  A resting stop’s ids are handed to the maintainer as its own before the hold goes, so a successor
  that inherited the hold moves that stop rather than placing a second. The resident's maintainer takes a sent stop as arrived only
  by an id (`MaintainerState::arriving_by_id`; the page adopts one by its trigger price), so a
  trader's untagged stop at that price is never owned or moved. **The auto stop tag (TEAL-871).**
  Where the venue's adapter keeps a caller id on one standalone stop and maps it back onto its
  rows (Bitget x3 and Hyperliquid on every stop; Bitrue on one unsplit stop, within its 31
  characters; OKX x4 and BloFin on a sized stop only, since they merge a Full stop with the
  opposite Full leg and refuse that merge for a caller id), the
  resident sends its stop with a freshly minted id in the crate's auto stop namespace
  (`auto_stop_tag`, `tag_auto_stop_client_order_id`), and the hold keeps it. A row carrying that
  tag is that placement's order, by the same rules as an id: working and `Open` ends the hold as
  resting (its id is handed to the maintainer as its own), closed or cancelled ends it as gone,
  and a settled row's id is kept so a later fill names it. A creating row carrying it (BloFin's
  optimistic `creating:<id>`) is not the venue's order and ends nothing. A row's absence ends
  nothing either, including after a resync that reloads the orders without it. Elsewhere (Bybit,
  Binance and every other venue) the stop goes untagged, as before: an unknown one, or an empty acknowledgement,
  has no id to correlate, so it holds and that side stays the client's: it fails closed, never
  re-sent. **It ends once an orders list asked for `WRITE_ANSWER` (60 s) or more after the answer, and not stale,
  shows no stop on that side at all** (`lost_gone`, TEAL-656): the stop did not land, so the side is
  tried again. The resident asks for that list itself, every 30 s, as no engine lists orders again on its own. No row ends that untagged hold, not even the stop
  landing at the price it was sent at after the plan has moved (Claude r2), since nothing tells
  it from a trader's stop there; adopting it by price is not done. **The concession:** while no
  client maintains (none attached, or only pages standing down, TEAL-838), that side has no
  maintained stop and no time limit: a standing-down page hears `resident` and writes nothing, and
  nothing tells it which side is held until the web reads the holds record (TEAL-918). Each such hold is reported as
  `resident_auto_stop.unresolved`: an error journal line and a Sentry event, throttled per
  fingerprint. Both carry only the closed fields `signer.failing` does (verified user, user tag,
  venue name), never the account name, symbol or an order id. The holds live in the registry by
  `(user, registry_name)` (`Registry::resident_holds`), so an account rebuilt on this box (new
  settings, a replacement) inherits the holds still open. **Across a box restart or move
  (TEAL-875)** they live in the TEAL-648 ownership record (`trade.enforcedRiskAutoStopOwned`), in
  one map, `holds`: account -> `["symbol","buy"|"sell"]` -> `{at, held, ids}`, `at` epoch ms
  (`resident_held_record.rs`). **Copies merge per side, the later `at` whole, held winning a tie.**
  It is not merged like the record's other maps: split into a held and a released map, each capped
  on its own, the cap could keep one half of a pair and so drop a live hold or revive a released
  one. At most 200 sides are kept per account, and only released ones are dropped to keep to it.
  Only symbol, side and venue ids are recorded, never key material.
  The box keeps that record beside the holds and sends it, whenever it changed since they last
  heard it and to every socket that joins, to live holders as `msg` op `auto-stop-owned`
  `{autoStopOwned: {holds, ids}}`; the client merges it into its ownership record and saves it.
  `ids` (TEAL-656) is `{<account>: {<stop id>: <epoch ms>}}`, the shape of the ownership record's own
  `ids`: every stop the resident placed that the venue's orders list. A page reads an untagged stop
  as the trader's, so without it a page closed during the write would never move that stop.
  - It goes out in the frame that releases the hold, before any `client` that follows, and in the
    whole record each joining socket hears (init or resume). A newly named stop alone sends a frame.
  - It follows the venue: a stop replaced under a new id is named by the new id once it is listed,
    and an id no longer listed is dropped. The frame names what is live, so a client adds its ids and
    removes none.
  - Each time is when the resident's write was held, so a trader's later disown of the id wins on the
    client, delivered here or not. An id the trader claimed is not named, whatever time the claim carries.
  - A member may be absent: no `holds` where none was ever recorded, no `ids` while no stop is named.
  - Both maps are keyed by the name the receiving device gave the account.
  - Ids live in this box's memory. A box restart before any client saved them loses them, and the
    stop then reads as the trader's: left in place, never doubled, not moved.
    A delivered policy's `owned` is merged into the box's record (the box's own later releases win,
    so a stale copy never revives a hold) and every side it holds that the box does not is held
    again. The resident merges its account's ownership on every delivery, including repeated and
    older policy revisions.
    The mode and frozen max loss need a newer revision; planned stops and exclusions an equal one.
    What copies may carry is bounded: they never take the account past 200 held
    sides, a side with over 16 ids is held without them, and a time ahead of this box's clock counts
    as now. A restored hold reconciles like any other, and also ends once its
    write is past `WRITE_ANSWER` and an authoritative orders read shows no live protective stop of
    its symbol and side under any id, so an id-less one does not hold for ever. A hold of this box's
    own that another box released ends the same way. Until then it is recorded held after that
    release, so a saved copy keeps it, and without ids, which at the new time could claim a stop the
    trader took before it. Where another box later held a different placement of the side, either may
    rest, so the side is held without ids and ends only on that evidence. A trader claim (`disowned`)
    takes precedence over any hold found resting, restored or this box's own, whichever of the two
    arrives first: the browser's clock and the server's cannot order them. This can leave a reused
    slot with the trader while its old claim is still recorded. The claim ends once a delivered copy
    holds a newer own record of the id beside it: that client took it back, as a page does when the
    exchange refuses the trader's stop. Only times in one copy are compared. Which ids came from a
    hold is kept in memory and across a rebuild on this box; after a box restart or a move to another
    box, a saved acknowledgement and a claim are again ordered by their times.
    An account whose last hold ended loses its release times with the registry entry, so a stale
    copy can hold a side again after a rebuild; that fails closed and ends as above.
    **The gap:** the record reaches
    durable storage only through a client, and the resident writes only while none is attached, so a
    hold made and then lost to a restart before any client joined is gone; the restored resident then
    relies on the store, where any untagged stop that rests reads as the trader's; a tagged one is
    still claimed by its tag. **A rebuild on this box keeps confirmed ownership (TEAL-871):** the
    stops the resident confirmed as its own are kept beside the holds (`HeldSides::confirmed`,
    memory only, pruned to those an authoritative orders read still lists, at most 200). Every
    resident sharing the entry merges its own in at each round, writer or not, so a predecessor
    not yet disposed that ends a shared hold still hands the stop on. The registry keeps such an
    entry with no account using it for 48 h after its last confirmation (a rebuild may dispose
    before it builds). A rebuilt account's resident takes each on once, at its first delivery or at the
    first round after a predecessor confirms it, as its own at the time it was confirmed, and only
    where the trader has not disowned the id since. An id the resident scoped to another symbol or
    side owns nothing there, but a disown of it still stands. **An amend answered with
    a replacement's id** (a venue that amends a stop by cancelling and re-placing, as Bitget does a
    UTA whole stop) hands that id to the resident as its own and holds the side as a placement under
    it until the store shows it, so the resident neither places beside the replacement nor reads it
    as the trader's. **A write's answer settles only the holds it took**, by a token each hold carries, so a
    predecessor's late answer never releases or replaces a successor's hold on the same side. **A side
    held when a round planned** is planned again, not written, once its hold has ended, wherever
    it ended: the plan was made without the stop that ended it. **Amends and cancels hold too (TEAL-898 3).** Each takes a hold on the sides it changes
    inside the admission step, under the ids it targets; a proven no-effect or applied answer drops
    it, and anything else keeps it (unknown, partial, no answer in `WRITE_ANSWER`, or a task cut short),
    reported as `resident_auto_stop.unresolved` with its own summary. Nothing on that side is written
    meanwhile, so an unknown amend or cancel is never resent. An amend's hold ends once an
    authoritative read shows a working row of it at the amended trigger or amount, or no row of it
    live with the side proven flat; a row at the old values proves nothing, since the amend may
    still land. A cancel's ends once no row of it is live. **No placement while a stop may settle
    (TEAL-898 2):** no stop is placed while the orders read is not authoritative, or while a
    protective stop on that side is creating, updating or cancelling. **Held sides are checked again
    under the locks (Claude r5):** admission refuses a write whose side another resident on the
    account (a successor built before publication) held after the outside check, rather than
    overwriting that hold. **The new stop first on a reprice (TEAL-1087,
    replacing TEAL-898 4):** Hyperliquid, Bitrue and Coinbase reprice by placing the new stop, then
    cancelling the old one. The resident cancels it only once a current order list shows the side
    covered without it, at the auto price or at least as near: an accepted answer does not prove a
    stop rests. Two stops for a moment are chosen over none: Hyperliquid and Bitrue enforce reduce-only,
    so there the second to trigger opens nothing (Coinbase US futures do not, below). The placement
    holds the side until its row shows (by id, tag or client id), so while one is unseen nothing else
    is really sent there. **A stop taken and never listed (TEAL-1087):** the old one stays, and 15 s
    after the answer the trader is sent `risk.autoStop.failed` (`unconfirmed`), or as its hold ends if that
    is sooner: once for each such stop, even on a side already told. A hold restored after a restart counts
    the 15 s from its restore and is told without a price, which the record does not keep; nor does it
    keep that a stop was told, so a restart can tell one again. The hold ends
    once an orders read asked for 10 s or more after the answer shows no row of it, so a changed target
    can be tried: at most `MAX_UNSEEN_REPLACEMENTS` in a row, the last staying held until the side is
    flat. A placement with no id or tag proves nothing by being absent and stays held. One that shows
    late and farther is cancelled only while a current list shows others covering the whole position; a
    closed side's replaced stop only once the side is proven flat. A refused cancel keeps
    both stops and is retried after 2 s, doubling to 60 s; an unknown one holds the side as above. An untagged placement cut short before
    its answer (its task ended mid-write) is reported as unresolved too; a tagged one is not, since
    its tag still finds it. **Coinbase US futures (TEAL-1103, TEAL-1122):** the engine refuses every
    stop amend, so a stop is resized that way too, and the new one names the old (`replaces_order_id`), or the
    engine would count both against the position and refuse it. Reduce-only is not enforced there, so a price
    that crosses both in between can open the opposite position: that short window is chosen over leaving
    no stop, and everything below keeps it short or tells the trader (`lists_its_own_sends`). **A row proves
    nothing by itself:** the engine lists an order as its placement is accepted, so the side stays held, and the
    old stop rests, until a list asked for since the answer shows the new one (`account_orders_read_at`; the
    resident asks for that list at once, `RefreshOrders`, and it takes about 3 s). **If the new stop fills first**
    the old one is cancelled before anything else on the side, whatever the side holds then
    (`note_replacement_filled`). A stop taken and never listed keeps its side held until it shows or the side is
    flat (TEAL-1087). A second stop on that side (the old one's move, after a stop was added) waits for the same list
    without a warning. A refused cancel is sent once more after 1 s, then backs off with both stops resting, and the
    new one is never taken back. An unknown cancel holds the side until a list asked for since still shows the stop
    open, then goes out again. The trader gets `risk.autoStop.failed` (`unconfirmed`) when both stops still rest 15 s
    after the new one was accepted, and for what the maintainer warns of there (`TOLD_WARNINGS`: stops over the
    position's size, a part with none, a leftover stop, a failed move, a stop past the max loss), once a side as
    any other. A closed side's own stops are cancelled only if this resident saw it open; after a restart the
    trader is told that one is left. Untested on a live account. The algo port settles the account's pre-dispatch refusals and keeps
    partial-effect evidence only for the resident's own commands, each marked for as long as the
    resident awaits its write (answered, refused before it was queued, timed out or drained on a
    rejoin), so no id stays marked for another algo's later command; other algos' answers are
    unchanged. The engine's uncertain-placement fence cannot stand in, since it admits enforced
    reduce-only orders.
- **A first stop waits on an orders read (TEAL-1002, TEAL-1006).** A store shows a cancel at once
  but can show the stop that replaced it only after the next orders read (Hyperliquid answers a
  whole stop with no order id), so another device's place-before-cancel read as a side with no stop
  and the resident placed a second one. Before it places on an empty side, the maintainer
  (`MaintainerState::reading_before_first_stop`) asks the engine for a read of the symbol's orders
  (`RefreshOrdersWithToken`, the page's `requestOrdersRead`) and waits for that read's causal cover
  (`AlgoStore::orders_read_covers`, projected with the rows). A cover usually lands within one read.
  **The wait is bounded, as NX #11900's is:** with no cover after 3 s the stop is placed all the same,
  since a second reduce-only stop is recoverable and a position with none is not. Every other hold
  still comes first (`Unresolved`, the frame and refusal waits, put-back, ownership, the trader's
  Full slot). An engine that cannot prove a read (`Venue::refreshes_orders` false; the list is
  `UNSUPPORTED` in `registry/tests/orders_read_support.rs`) refuses it `Unsupported`: that first stop goes at the next look (0.6 s), and later ones on the symbol at
  once, as does every one when the OS gives no randomness to name a read. There, and wherever a
  stop goes without a cover, the two-device race stays open; each is journaled with its reason.
  **What withdraws a cover:** any later order row change on the symbol, and on a venue that reads
  the whole account (Hyperliquid) a change on ANY symbol. An account whose rows keep changing
  (laddered fills, a chaser or TWAP) may therefore never show one and waits out the 3 s.
  **Cost:** a wait asks twice at most (0 and 1 s), both under one token, so an empty side holds one of
  the engine's 64 token slots (120 s each); a break in the watch adds one more. A refused stop reads
  again only after its backoff, but BloFin's `102114` and a trade that begins on an out-of-date order list ask at once,
  3 times at most for each refusal or trade, 3 s apart, each time under one token of its own (TEAL-1011). A read speaks for one watched emptiness: a stop seen on the side, the
  side flat, or a client that maintained since starts it over. Passes more than 2 s apart read again
  once, and a second such break past 3 s places. Two devices that both send a side's very first stop
  at once are not ordered by any read.
- **Two notices to clients**, as `warning`s, since they stand their own maintainer down:
  - _No stop shows._ While the maintainer's warning on an open side stands and no order limits its
    loss (`limits_loss`: a loss stop, or a closing trigger proven on the loss side of the last
    price; never a take profit), clients hear why, once, and again only after the side was protected,
    flat or its warning cleared.
  - _A second stop may still be open._ A first stop placed because the 3 s wait ran out says so once
    it is placed. An engine that can never prove a read stays journal-only.
- **Ownership (TEAL-871).** The resident's crate state is `AutoStopState::resident()`. An id it
  remembers (an answered placement or amend, a shown hold) is scoped to the symbol and side it was
  placed on, so another symbol's or side's order sharing that id (venue ids need not be unique
  across symbols) is not its own; ids a client recorded, unscoped, stay account-wide, so the
  TEAL-648 record format is unchanged. It adopts no stop by its shape or price: no older build's
  whole stop (`adopt_legacy_auto_stops`) and no leg after its fill (HyroTrader
  `is_own_leg_after_fill`). The page's state is unchanged.
- **Admission and signer hold.** Each write is admitted in one step under the registry's
  `accounts` lock, then the account's holders lock, the order `stop` takes them. It checks that
  the account is still the registry's current entry for its key (a replacement is installed
  before the old account's holders are disposed), that its holders are not disposed, that no
  live client writes it (`Holders::client_writes_auto_stop`), that no maintaining hold was
  recorded since the count the write's settle check read (`Holders::maintaining_holds`, passed to
  `Gate::admit`; #4464 review J2), and that no revision newer than the round's was delivered
  (`deliver_risk_policy` publishes under the holders lock). Then it holds the resident key
  (`AccountSigner::hold_resident`, the barrier a signature in flight uses) and queues the command.
  A client attaching, a replacement, retirement or a delivery lands wholly before or after it. The
  hold lasts until the write settles, so an AGT-383 return to COSIGNED in place refuses
  `mode_transition_busy` meanwhile rather than the browser signing a resident write. Its answer
  is awaited at most 60 s (`WRITE_ANSWER`), so a write the account never answers cannot keep that
  return busy for good; past the bound the write may still rest and its side stays held.
  **Queued writes are fenced (TEAL-872..874).** The command goes out under a send authority
  (`Gate::authority`, `AccountPort::command_with_authority`) that the engine reads again before
  each signature and IO handoff it owns (`Engine::set_command_authority`, #4426). It runs the same
  checks as admission under the same locks, for the round's revision and against the same
  maintaining count admission was given (the settle check's, never one read later), and then takes a signing
  lease on the resident key (`AccountSigner::resident_authority`). So a write already queued is
  refused `notSent` once the account was replaced or retired, a client holds it live, a newer
  revision was delivered (TEAL-873), or the key was returned to the browser or erased (TEAL-872);
  a held lease keeps a return to the browser `mode_transition_busy` for one signature or claim.
  Retirement (`Registry::stop`) does not wait for a held lease: it sets `disposed` under the
  locks every lease is taken under, so a lease is either taken before it began or refused, and a
  claim already under way may finish after it returns, its side held in the shared holds for a
  successor. Waiting there would deadlock against a claim reading a second observer's authority
  under those locks, or block an async thread for a native signing task's lease. A command
  carrying a host authority cannot join a shared execution (a HyroTrader intent) while its write
  is signing (`Cx::join_execution` refuses `State`): the signature's guards were taken from the
  members present when it began (#4464 CodeRabbit).
  A `notSent` or `rejected` answer whose authority no longer yields a guard is the gate ending
  after admission, not the venue refusing: the resident answers the maintainer `AccountChanged`,
  so it never enters the maintainer's first-stop refusal backoff (10 s doubling to 180 s). It
  settles again when a maintaining client was held since (2 s from the answer) and otherwise
  replans at once, on the newer revision when one was delivered (#4464 second review).
  A failed move is tried again without a frame, 2 s after the first failure and doubling to 60 s
  (`Event::RetryAfter`, TEAL-1049), whatever other recheck the side has due. A trade that closes ends
  the wait. That other recheck is one a side, kept at the earliest time asked for (TEAL-1086).
  A request already claimed may still reach the wire.
  Where the engine cannot keep that authority but names the command of every order write
  (`Venue::names_command_writes`: KuCoin Futures, TEAL-1617), the native host asks it itself, last before the
  write leaves, and keeps nothing while it is signed (`WriteGuard`). An edit is asked before its first write only:
  stopping between its two orders could leave two stops, or none where the cancel goes first, so a page that takes
  over meanwhile finds it finished. An order write that names no command is refused while a guarded command waits. No other
  command is ever asked. Limit, on every venue: a write that goes directly is asked just before the HTTP client takes
  it. With no open connection the client opens one after that and does not ask again; the request's own limit (20 s)
  bounds the wait. A tunnelled write is asked as the open tunnel takes it. On a venue with neither (coinbase, grvt, kraken, mexc,
  orderly, paradex, phemex, polymarket, woo) every resident write is refused `notSent`, so the
  resident never claims the account there (`cannot_write_here`): a page that offered to stand down
  hears `client` and keeps placing the stops. With no page open nobody places them. The algo
  port settles the native host's own pre-dispatch refusals (`pending command limit reached`,
  `account command IDs exhausted`) as `notSent` at once; `command ID already pending` names an
  earlier command still in flight and settles nothing.
- **On by default.** `TEALSTREET_RESIDENT_AUTO_STOP` defaults on (Sam, 2026-12-18: ship it
  switched on); `0` turns it off. An account whose client never reported its whole policy has no
  resident writer (above). What stays open:
  - the auto stop caller-id tag on every venue (TEAL-871 stays open for it). It is sent where the
    adapter keeps it (above). Elsewhere the venue has no caller id on a stop at the endpoint the
    SDK uses (Bybit, inverse, demo and HyroTrader set stops through Set Trading Stop) or no adapter
    claims protective-id support (`CLIENT_ORDER_IDS.md` "Other venues"), so tagging there needs
    venue work first. On those venues the crate's `owns_auto_stop` still claims every auto-stop-tagged order, so
    the resident may amend, cancel or consolidate a LOCAL page's or a parked tab's tagged stops,
    while that page reads the resident's untagged stop as the trader's. Two Tealstreet users who
    register one venue key as DELEGATED get a resident each, and each reads the other's untagged
    stop as the trader's and places its own;
  - the resident's stops recorded in the TEAL-648 ownership record (clients standing down,
    TEAL-838, is in place), and the web reading the holds record (TEAL-918): until it does, a
    side held without an id has no writer while pages stand down, a page handed back `client`
    after a write cannot tell the resident's not-yet-shown stop from the trader's, and the 2 s
    takeover settle is a timer, not a wait for the departing page's own writes to settle;
  - openings on their way in the resident's book (TEAL-633). The crate keeps a sent entry's frozen max loss
    until its row shows, but reads the entry from the book's `extra_entries`, and the resident's book is the
    store alone. A round between a standing-down page's send and the entry's row therefore still drops the
    record, and the entry's stop is then priced from the balance at its row;
  - a page that maintains Auto SL itself and joins after a resident write was claimed. While a
    resident write is in flight it is told `resident`, and `client` once that write settles
    (TEAL-838); a write still queued is refused by its send authority, which also refuses once
    any maintaining client held the account after the write's settle check read the count, live or gone; but it learns of the claimed one only from
    `auto-stop-owned`, which clients do not read yet (TEAL-918). On an untagged venue with no
    optimistic row (Bybit, Binance) it can place a second stop until that stop shows;
  - a departing page's own stop that shows within the takeover settle, on a venue where it
    carries no auto stop tag. The settle lets it show first, but the resident reads an untagged
    stop as the trader's: on Bybit it places its own beside it (two stops, or the second
    overwriting the first in Bybit's one Set Trading Stop slot), and on Bitget the page's
    tagged stop is adopted, so the tag protects there, not the settle. This closes with
    TEAL-871's tags and the TEAL-648 ownership record (#4464 second review);
  - a departing page's own placement past the takeover settle. The resident sees only store
    rows: a placement the page had in flight that shows after `TAKEOVER_SETTLE` (2 s), or whose
    outcome stayed Unknown with no row, is not seen, and the resident may place beside it. The
    page's Unknown intents live in the router ledger, which the box does not read;
  - ownership times across clocks and symbols (#4464 reviews). The crate records an answered
    write's ids at the answer, on the box's clock, and a disown carries the page's clock, so a
    disown made while the write was out, or stamped by a page clock behind the box, loses to it.
    Disowns are account-wide while the resident's ids are scoped, so on a venue whose ids repeat
    across symbols a disown of an id on one symbol disowns the resident's same id on another. Past
    `MAX_RECORDED_PER_ACCOUNT` scoped ids the oldest falls back to the account-wide record. An amend
    that stays Unknown on a venue that amends by re-placing (Bitget UTA) holds its side until the
    position closes, since the replacement's id is never named;
  - clients saving `auto-stop-owned` into the ownership record, and the settings route
    and SQL merge keeping its `holds` map (TEAL-918; the box half, TEAL-875, is in place). Until then an
    unknown placement's side is free again after a full **box restart**, and its stop may be sent
    a second time, and an untagged resident stop reads as the trader's after a restart. Confirmed
    ownership is published as `ids` (TEAL-656) and comes back in the policy once a client saves it;
  - the rest of the web's one-whole-stop rules (TEAL-959). The crate keeps NX master's: the
    single slot on Bybit, HyroTrader, Orderly venues, Bitunix, WOO and paper, a whole stop of the
    trader's left alone on OKX and BloFin too, a sized stop split over WOO's max lot counted as
    one, and the 5 s wait on Bitunix, WOO and BloFin for a stop the engine puts back. BloFin
    answers a placement with its pair's id, so the resident records and holds it as
    `<id>__stop_loss`, the id its row has. Like the web on every frame, the resident notes those
    stops on every round woken by rows, writer or not, so taking over mid-put-back still waits; a
    stop shared and unshared within one round's sends is missed. No host decides openings
    with the crate yet, so the put-back wait of one is not ported. The web's look for an answered stop no list shows
    (`stopMayStillShow`) is a plain 30 s wait in the crate, with no orders read; the resident's
    own hold on that side covers it (TEAL-1060).
    Whole orders sent on the account by anyone but the resident (a client, a script, another algo)
    are told to it before they go out, with the orders it shows then, and once answered
    (`watch_whole_orders`, TEAL-1060), as the web's `sendTraderFullStops` does. The trader's own
    whole stop takes the side's slot: the stop resting there is no longer the resident's, unless
    the send is proven to have done nothing. An Auto SL stop a page sends without its tag reads as
    the trader's here. On WOO and BloFin the engine puts the resident's whole stop back under a new
    id beside a whole take profit; once the answer names that id, the resident keeps the row as its
    own while the price is the same. A take profit set in the venue's app, one whose answer never
    came, BloFin's stop put back after a take profit's cancel, or a stop already put back before the
    note reads as the trader's, so the resident stands aside. Before the first policy arrives no
    stop is known as the resident's, so what it is told is dropped.
    Orderly, WOO, BloFin, Bitunix and Hyperliquid never adopt a whole stop as an older build's
    (`NO_LEGACY_ADOPTION_VENUES`). Orderly and Bitunix add a price-based path: a slot stop owned by
    the trigger Auto SL last kept there (`keep_own_slot_trigger_recorded`,
    `adopt_own_legs_after_fill`), which is how the page knows its own stop after a take profit
    rebuilds it under a new id. The resident has it off (`is_own_leg_after_fill` under
    `AutoStopState::resident`, TEAL-871), so on Bitunix a rebuilt stop reads as the trader's: the
    resident stands aside on that whole-stop slot rather than adopting by price.
    **On Orderly it follows its own stop across a rebuild (TEAL-1005, `follow_rebuilt_slot_stop`).**
    The price alone proves nothing, so all of this must hold on complete order lists: its own whole
    stop was listed on that symbol and side at that trigger and is gone; the new one is the only whole
    stop there and was not there before it; the pair's take profit changed with it, which is what
    makes Orderly rebuild; it shows within 30 s, in the same open trade. Either row may change first. The new
    stop may be listed before the old one leaves. Where the old one leaves first, no stop is placed for up to
    5 s (`rebuild_wait_left`, `PUT_BACK_MS`), since it would race the rebuild and the trader's new take
    profit; with none listed by then a first stop goes in as usual, so a stop the trader cancels is put back that
    much later. As usual includes the 10 s a fresh placement has to show (`WHOLE_PENDING_MS`): a stop that leaves
    within them is placed again only once they end. The memory ends with the trade, also one whose stop filled and left nothing on the symbol
    for a pass to look at (`forget_ended_slot_stops`). A trader's claim on the new id
    or on the one it replaced wins whenever it is heard, and a whole stop a client sends for the trader
    ends the memory at once. What is left: a trader who, on Orderly's own site, replaces the stop
    at exactly its price while also changing the take profit cannot be told apart, and that stop is
    moved as Auto SL's, as it is on the page. The memory is this process's: a pair rebuilt while the box
    was away, or before a rebuilt account's first look, reads as the trader's. After a restart the followed
    id is still the resident's (it is in the saved ids), but a late claim on the stop it replaced no longer
    ends that; a claim on the followed id does (the limit TEAL-931 has too).
    On the page the path
    carries Auto SL's stop across the rebuild only at its own symbol, side and trigger price; a stop
    left at another price, or on the other side, stays the trader's (TEAL-956,
    `orderly_keeps_its_stop_rebuilt_under_a_new_id_at_its_price`). With no take profit changed, the
    resident stands aside (`orderly_resident_stands_aside_on_its_rebuilt_stop`).
  - Orderly's amount-0 whole-position stop (TEAL-956). It cancels the side's proven
    `POSITIONAL_TP_SL` in the resolved margin mode and re-posts it at the resident's price with
    its take-profit, so the trader's stop price is lost and the new one can be looser. A quantity
    `TP_SL` stays beside it, and unproven provenance blocks the placement. If that re-post is
    refused, the adapter re-posts the cancelled pair at its own prices once, warns
    `orders.replaced` naming the legs it put back, and still fails the command as `rejected`
    with no partial ids: the side is as it was, so Auto SL takes its refusal backoff rather
    than the unconfirmed hold (`an_orderly_rebuild_refused_and_put_back_backs_off_across_rounds`).
    Its answer names the pair's root algo id, not the stop leg's; a `Standalone` leg under that
    root is the resident's (`Unresolved::names`;
    `orderly_knows_its_stop_leg_under_the_root_id_its_answer_named`). If the put-back (or the surviving stop a
    take-profit cancel re-posts) fails too, it raises `child_leg.failed` at error level, and the
    notice and the command's error name every leg lost, the trader's take-profit included. An Unknown outcome is never resent or put back: it
    warns to check open orders instead.
- **Holders.** Any live socket that does not stand down makes the client the writer. A client that
  stands down (TEAL-838) keeps the resident writing beside it; one that maintains no Auto SL and
  sends no flag (an older mobile build) leaves nobody maintaining the account: it fails safe.
- **Unread balance and pending sides (TEAL-1039).** Until the account's balance loads (`loaded.balance`, false
  again after a reset even though the old balance is kept), a side whose max loss is a percentage of it
  is not priced, frozen, placed or moved (`waits_for_balance`, NX's `waitsForBalance`); a fixed max loss or
  one already frozen for the open trade goes on. The frame that loads the balance wakes a round. It shows
  as a `balanceUnread` unprotected window.
- **Pending sides (TEAL-1043).** A side the turn-on marked `'pending'` in `enforcedRiskAutoStopExcluded` (open
  then, balance unread) is judged once, by whoever can first: a page (NX #12235, `judgePendingExclusion`), or
  the resident itself, since no page may be open and a side within its max loss must not go without a
  stop for that. The rule is the same (`judge_max_loss_alone`): **within** its max loss the resident takes the
  side over, **past** it the side is the trader's, as a turn-on's exclusion is. **Unknown is no verdict:** until
  the balance, price and position are all known the side stays pending and untouched, with an open unprotected
  window (`balanceUnread`, else `unknown`). Each verdict is a journal line. Only a page saves one: the settings go on
  saying `'pending'`, so the next page to open judges the side too and tells the trader.
  **The resident's verdict, and a mark's end at flat, stand across deliveries** that still carry the same mark. A
  delivery with another mark or none is a page's newer word and wins, and Auto SL off ends every one.
  **Excluded by a page after the resident placed its stop** (the price moved between the two verdicts): that stop
  stays resting as it is and is the trader's from then on, neither moved nor cancelled, since cancelling it would
  leave the position with none. **After a box roll or an account rebuild** the verdicts and ended marks are gone
  (memory only): the new resident judges a side still open anew at the price it finds, and a stop already resting stays either way.
- **Balance readings (TEAL-1058).** A loaded balance of 0 or below is a reading: as in NX, a max loss of 0.
  **NaN or infinity is none (TEAL-1058):** it waits as an unread one does and is reported once per spell as
  `resident_auto_stop.balance_not_finite`, an error line and a Sentry event with the venue only.
  **Each market is priced from its own margin currency (TEAL-1091),** as in NX (`balance_slice`, NX's
  `getBalanceSlice`): that currency's total plus unrealised PnL where the venue reports one
  (`AlgoStore::currency_balances`), else the account's. A currency that is no finite number holds back only its
  own markets, is reported once per spell of its own (the journal line names it, Sentry never does) and wakes a
  round when it reads again. An account total that is no finite number holds back only the markets
  priced from it, as in NX: one whose own currency reads goes on.
  **A coin with no row** on a venue that does list balances per currency (OKX in single-currency margin) is not
  read yet: its coin-margined markets wait, with a journal line and no Sentry event, and the row wakes a round.
  NX waits too (`lacksMarginRow`, TEAL-1132): the account's total is other currencies' money.
  **A dollar currency with no row** there (its name contains `USD`) is priced from the account's total, as in NX, and so
  is every market of a venue that lists none. The fallback is one journal line per account and currency, naming the
  currency and saying it reads the account's total (no amounts), when a round first prices from it; again only after a round saw a row of that currency
  and it went. A venue that never listed any says nothing. Only markets Auto SL manages, under a percentage
  max loss, are waited for or reported.
  **A saved max loss is never read in another currency (TEAL-1162),** as in NX #12403: the crate's README, "The currency
  of a saved max loss". One saved with no currency is read only beside its coin's balance, so there a missing row is
  watched for under a fixed max loss too. The resident reads Binance COIN-M's missing coin as missing, where NX has a 0.
  **The last price Auto SL wrote does not outlive the process** (accepted): after a restart a stop gone from the order list is
  placed again from the saved max loss and the list as it is then, so it may rest farther than the last one did.
  **While one is bad or missing** the balances are read again only on a frame that changed a balance
  (`Change::balance`), a position or an order, on a delivery or a due recheck, never on tickers alone.
  **A row of 0 is a reading,** a max loss of 0: no stop fits, and a pending side is judged past it and left to the
  trader, as in NX. An adapter must therefore never publish 0 for a currency it has not read. Phemex does, until each
  currency's first read, and is safe only while positions arrive with their own currency's balance (TEAL-1133).
- **A closed trade's max loss (TEAL-1071).** The resident follows each open trade's frozen max loss from the delivery that
  brings it, then on every positions read and every change of rows, of what is loaded or of the private connection, writer
  or not, and while a write of its own is out. Only proof that the trade closed ends it, never time (`closed_trade.rs`;
  the rule and its limits are in the crate's README, "A closed trade's max loss"). After a restart or a handover that is
  the exchange's answer or the first complete positions list asked for since. It asks with the engine's `readPositions`,
  one read for all sides, after 15 s doubling to 5 min, only while it is the writer and only where the venue has the
  read (`fresh_positions`; Bybit has it except on spot); a round never waits for the answer. `Store::positions_requested_at`
  dates a complete list by the oldest request behind it, so a list built from several reads is never taken for newer than
  it is. `Store::positions_undated` counts the lists proven over a stream, which have no date. A page may still hold the
  ended record in its settings, so the resident drops it from each delivery that carries it unchanged. The resident of an
  account rebuilt on this box takes that over beside the holds (`HeldSides::keep_trades`), with which trades are in
  doubt. Neither outlives the process. A loaded balance that is no finite number still proves the list was read, as in
  NX, so a trade that closes meanwhile is over.
- **Not yet.** `risk.*` events (warnings go to the journal, but for the two notices above), sizing
  automated openings, running chases/TWAPs in the book, and two store extras the CLI reads
  (`balance_info`, `contracts_native`). Each step re-reads the store and rebuilds the book on the engine
  thread, and every DELEGATED account runs a task that wakes every 5 s, before any policy
  arrives too. Measured idle (1000 residents, debug build): about 0.08 ms CPU per resident per
  minute.

## Multi-node (fe7lgm; post-cutover design, not implemented)

Today `connect-tyo` is one Cloudflare tunnel to exchange-01. exchange-02 is a
cold standby with cloudflared off. Losing exchange-01 drops every hosted user
until someone starts the standby by hand. This section plans two boxes
without letting one account run on both.

### Invariants

1. **One owner.** A private `(userId, accountName)` has a running engine and algo host on at most one node at a time. Two owners could mean two TWAP schedules or two chase loops placing orders for the same key.
2. **Resume where issued.** A `resumeId` only means something on the node that issued it, because parked accounts live in that process's memory.
3. **Fail closed.** If a node cannot tell whether it owns an account, it does not run algos for it. A user can always recover with a fresh `init`.

### Topology: active/standby behind a load balancer

- **Both boxes run the server.** Each has its own Cloudflare tunnel and cloudflared. Neither box is cold any more.
- **Per-node hostnames.** Each tunnel serves `connect-tyo-<node>.tealstreet.io`, for example `connect-tyo-01`. It is used only for resumes.
- **`connect-tyo.tealstreet.io` sits on a Cloudflare Load Balancer:**
  - the primary pool is exchange-01's tunnel and the fallback pool is exchange-02's;
  - pools are health-checked on `GET /health`;
  - it is failover, not round-robin, so all fresh inits land on one node and invariant 1 holds without coordination in the steady state.
- **No automatic fail-back.** After a failover, the operator marks the old primary's pool disabled until a quiet window. Otherwise new inits split across both nodes while old sessions still run on the other one.
- **New environment variable:** `TEALSTREET_NODE` (for example `01`) is the node's identity. It appears in `/health`, in every log line (including `order audit`) and in the session frame. It is identity, not a feature switch: every node runs the same code.

### Session frame and client resume

- **The session frame gains the node:** `session {resumeId, resumed, node}`. The web worker (`ExchangeServerWorker.ts`) stores `node` beside `resumeId`.
- **Reconnect with a `resumeId`:**
  1. The client first dials `wss://connect-tyo-<node>.tealstreet.io/account?resume=<id>&resumable=1`, with a 5s open timeout.
  2. `session {resumed:true}` continues as today.
- **Fallback:** the client uses a fresh `init` on `wss://connect-tyo.tealstreet.io/account` (no `resume`) and drops the old id when:
  - the per-node dial fails or times out;
  - it returns `resumed:false`;
  - it closes with 1013 (overloaded).
- **A resume that reaches the wrong node** (an old client, or the load balancer) finds no parked session. It gets `resumed:false` with a fresh `resumeId`, as today, and the client re-inits on that socket. The server never forwards sockets between nodes.

### Parked sessions on failover

- **When a node dies:** its live and parked accounts die with it.
  - Resting venue orders stay on the venue.
  - The client's fresh `init` on the survivor rebuilds the account from the venue, so open orders and positions reappear in the snapshot.
- **When a node is alive but unreachable** (a tunnel or network partition): its parked accounts would otherwise live out the 60s grace while the client re-inits elsewhere. Two measures cover this:
  - **Parked algos keep running (Sam's decision, superseding an earlier "parked algos hold").** Chases and TWAPs keep placing for up to the 60s grace; their orders need the browser's signature, so during the gap each waits up to the 15s signing timeout and then fails visibly. Grace expiry stops them and disposes the account.
  - **Evict on init.** Before building a private account, a node sends `POST /internal/evict {userId, accountName}` to each peer (`TEALSTREET_PEERS`, a node to private-address list).
    - The request is authenticated with an HMAC under `EXCHANGE_SERVER_PEER_SECRET` and is served only on the private interface, never through the tunnel.
    - The peer disposes any parked holder of that account, running algo shutdown first.
    - A peer that holds the account for a live socket replies `409 {node}`. The initiating node then refuses the init with `msg {op:'error', data:['account is active on node <node>']}` plus a `redirect {node}` hint. A client that gets the hint retries on that node's hostname.
    - An unreachable peer does not block the init; the bounded risk of not waiting is covered by the next point.
- **A bounded window remains.** If a peer is alive, holds a parked account, and cannot be reached for eviction, it can still hold that account for up to 60s. Its algos are held, so it places nothing. This is the accepted residual.

### Server-side algos on failover

- **Chases end** when their socket closes (unchanged), so a failover never moves a chase.
  - A chase's resting limit order stays on the venue as an ordinary open order.
  - The client shows it, and the user can cancel or re-chase.
- **TWAPs move only through the client.** The browser keeps its TWAP state and sends `twap:state` after the init on the new node, which restores schedules there; restore already skips ids it holds. There is no server-to-server algo transfer: the client's copy is the one record both nodes can see.
- **Duplicate risk.** `twap:state` restoring on a node while another node still runs the same TWAP is the only path to duplicate algo orders. Invariant 1 (load balancer failover, held parked algos, evict on init) closes it. Note that `twap:state` places orders, so it is a write: the `order audit` log must record it like `twap:start`.
- **Exec** commands are one-shot. A failover mid-command reports through the order's normal outcome, `unknown` when the completion was lost, and the client reconciles from the snapshot.

### Later: a shared lease

If active/active is ever wanted, the server should hold an owner lease per `(userId, accountName)` in Redis instead of relying on the evict call:

- The lease is `SET acct:<user>:<name> <node> NX PX 15000`, renewed every 5s.
- A node that loses its lease stops the account's algos at once and disposes it.
- `REDIS_URL` is already in the environment contract.
- This adds a dependency, so it waits for the Cargo.lock freeze to lift.

## Hosted method scope (claude-dazzy3)

A COSIGNED account's main-thread mirror forwards each engine read to this
server by its `callMethod` name, using the same list as LOCAL
(`rust.mirror-forwarding.test.ts`, SDK #2506).

- **Translated:**
  - `fetchOrderBook` (when the venue has `orderBookQuery`);
  - `fetchStpMode` (`stpControls`; private accounts);
  - `fetchLeverageForSymbol` as the engine's `fetchLeverage`. The mirror answers from its frame-fed rails first and asks only when they can't; a public account gets `null`.
- **Unsupported on hosted.** These are visible `UnsupportedMethod` refusals, never a guessed command, and are pinned by `options_stp_writes_and_rails_max_leverage_stay_unsupported_hosted`:
  - `fetchOptionChain`, `fetchOptionChains`, `fetchAccountGreeks`: options are out of scope;
  - `changeStpMode`: AsterDEX only, not a core venue;
  - `fetchSymbolMaxLeverage` with the `rails` source (Polymarket). The `market` source answers on the mirror.
- HyroTrader challenge accounts use the canonical native REST origin and its
  derived public/private WebSocket paths. The server supplies that map for the
  probe and resident; client endpoint JSON and browser overrides are never used.
  Native Bybit-shaped private HMAC startup proves the exact `hyrotrader` name.
  Testnet remains unsupported, with no Bybit origin fallback or network I/O.
- Tealstreet Demo (`paper`, TEAL-594) runs COSIGNED and DELEGATED like any Bybit-shaped
  account. Its REST and private socket origins are compiled into the venue
  (`Variant::Paper`), so a demo key reaches only the paper service, and no other venue
  resolves to that origin. `routing_plan` ignores the account's saved proxy, tunnel and
  relay flags, and a testnet flag refuses. It sends no broker header and reads no
  identity, income or closed-PnL. Its credential scope is its own, apart from Bybit's.
  A stop or attached leg sends no caller ID, as on Bybit (`bybit_protection`).
  Its native private startup proves the exact `paper` name.

## Not in v1 (after cutover)

- `exec` (hosted CLI), and the hosted chaser and TWAP. These run in the TS worker today; they need native ports.
- Shared public data across accounts. Each account engine runs its own public feed, and venue-side public sockets are cheap compared with a cutover risk.
- Slack alerts and the per-venue REST diagnostics in `/health`.

## Candle server

Placeholder for its owner, covering binary, port, health and env.

## DELEGATED action frames v1

The additive `order.action` family dispatches amend, venue cancel, cancel-all and
nuke on the admitted DELEGATED account using its own venue. `delegatedOrderActionsV1` follows
the existing feature/hosted-venue gate and `TEALSTREET_DELEGATED_ORDER_FRAMES=1` startup
activation. Each session captures activation at creation; changes require the
existing box drain/restart and fresh admission. Hosts also require the router's separate
`delegatedOrderActionLedgerV1` and the two original frame/ledger flags. Requests
bind UUIDv7 identity, version, action kind and target IDs in a separate canonical
fingerprint domain. Placement's four frames and fingerprints are unchanged.

Amend/cancel/cancel-all use the existing method translator, native command
completion and audit. Internal action dispatch carries the original deadline
through cancel-all symbol reads and command translation. Each native command
rechecks both expiry bounds and its captured registration after any startup wait and
immediately before dispatch. The whole-action guards before translation/dispatch
have no-send proof and return the real reason with `notSent`; per-leg expiry
stays unknown when another leg may already have had effects. Expired-token new
submits/actions receive correlated `notSent` receipts without extending grace;
queue cancellation retains ordinary expiry errors, never an earlier-intent proof.
Nuke uses the account's existing native algo-host nuke,
awaiting cancellation and closing legs; a partial/interrupted action stays
unknown. Actor-queued nuke work carries the original registration and rechecks
its liveness, account holder and IO authority after load waits and after the
actor's store read. A server-owned account-port adapter also rechecks that
registration and both captured expiry bounds before every native command,
including close legs after an awaited cancel (the one exception is below). Nuke receipts carry the original
monotonic age deadline and UUID expiry through startup and actor store waits;
neither wait resets the budget. Expiry blocks every remaining native leg and
returns unknown with an expired message, without inventing a notSent proof.
Retirement fences new legs and drops stale outcomes; already handed-off work
remains uncertain. An aborted/abandoned nuke settles unknown on
its captured output, never another owner's registration.

**Cleanup after a nuke's limit (TEAL-1034).** A nuke stops the account's chases and TWAPs
first, and one of their orders can land, or need its cancel, after the 10 seconds. Those
cancels go through `AccountPort::cancel_own_orders`, whose fence (`ActionGuard::check_cleanup`)
gives 15 more seconds, but only for a cancel by order ID that only removes risk
(`cancel_removes_risk`). Cancelling a reduce-only order, stop, take-profit or trailing stop
does not, unless the account's complete position list shows that symbol closed; that order
is left in place and named. Token expiry and a replaced registration still refuse
everything, and placements, closes, amends and symbol-wide cancels keep the 10-second limit.
Each cancel is sent at most three times, and again only when the last try provably did
nothing (never sent, or rate limited): an unanswered or unknown one is never resent. All
chases are settled at once, so a slow cancel does not use up another's time.
When it ends, the nuke names each algo order it could not prove ended ("These automated
orders may still be open: …") first in its unknown receipt, up to five, and each algo's own
notice names its orders too. An accepted symbol cancel afterwards counts as proof, except
where it misses unseen orders. A TWAP whose own outcome is unknown lets its chase slices'
orders go without a write (#3355), but not once a nuke or disposal is settling those chases
(`Chase::take_over`, TEAL-1066): an order still on its way is then cancelled when it lands.
Disposal waits only for its 10-second deadline, so an order landing after that can stay open.
A chase let go before the nuke stays in the book until its placement answers, so the nuke
finds it too; an order whose cancel was already unknown is named, not cancelled again. With no
nuke, the order that lands is named and left, but the book remembers it until it is seen to
end (in memory only), so a later nuke cancels it once, an algos-only stop included, even though
the notice told the trader to cancel it themselves. Disposal does not. If a reconnect drops the
order's row without showing its end, that nuke still tries to cancel it and, when the refusal
proves nothing, names it as possibly open. `stopAlgos` settles unknown with the same words; the legacy
reply, whose browser goes on to cancel, carries them as `warning`, and its audit line
records those words instead of `ok`.

Hosted typed EXEC uses the same 10-second dispatch deadline. It can still
report the venue's reply to a request handed off before expiry while the
initiating registration and token are valid. The outcome notice and correlated
EXEC reply describe the known effects and any skipped steps. Partial order IDs
are retained as reconciliation evidence. Break-even warns
of missing protection if the old stops may have been removed and the new stop
was unsent or unconfirmed. The initiating guard follows queued commands to
the final native send, including sequential batches and nuke cleanup cancels.
Direct HTTP and HOW recheck the guard when the send begins. Exchange replies
can still settle released work, and reads that settle it are never fenced. The
typed action receipt still reports admission separately.

Unmanaged venue writes keep the same guard: `Venue::http_write_command` names the
command behind each one, so a write queued behind a session refresh (Paradex's
JWT) or later in the same job is refused as `notSent` once that command expires.
Shared prerequisites such as the refresh itself name no command. A venue that
adds an unmanaged write must name its owner there. A managed write refused after
the engine's release claim, at the handoff or by the transport's own recheck, is
also `notSent` with its reason (`HostEvent::HttpNotSent`): the engine withdraws
the release and settles it like a refusal before the claim, and a venue that
recorded the release undoes that in `Venue::on_release_withdrawn`. The proxy
edge's exact refusal of our own login settles the same way (cause
`PROXY_AUTHORIZATION`), because the edge checks it before forwarding. Everything
else stays unconfirmed and is never resent: a connection failure, a send that
began, a timeout while a request waits in the tunnel's queue, a panic, and a
member of a claimed mutation group, whose siblings may have been sent.
A `notSent` error may still carry a batch's counts (Bybit names the row that
stopped it); without an accepted order ID, an effect or an unsettled row they are
not partial evidence (`order_frames::partial_effects`), for EXEC and typed receipts.
A refused typed receipt also carries the exchange's own code as `venueCode`, beside `error`
(`order_contract::copy_refusal_code`, TEAL-1273). It is for grouping only and never decides the outcome.
Never move it into `error`: an older router or page reads an unknown key there as a malformed action receipt.
An EXEC command that reaches its time limit keeps `notSent` as its own outcome only when
its first step was the only one begun, that step's one reply proves nothing was sent, and
no earlier request in it was answered or failed. A swarm, a multi-symbol `buy`/`sell`, a `close`
and a `bump` need that proof from every one of their requests. Anything else is `unknown`, always including a later step, an `@` step and a nuke
(`safe_cex_exec` `deadline.rs`).

This deadline guard is separate from a resident write's send authority (TEAL-872):
the authority is a revocable signing lease that only venues with fenced writes
accept, while the deadline covers every venue. A command can carry either or both
(`AccountHandle::command_guarded`).

Typed action outcomes are `applied`, `refused` with a proven `notSent`, or
`unknown`. Multi-leg failures and errors lacking no-dispatch proof are unknown.
An engine `rejected` error (every released leg definitively refused by the venue)
with no partial IDs/counts, protection change or non-`notSent` element is that
proof and settles `refused`/`notSent`, as placement intents already do (AGT-68).
Every cancel-all leg settles through its shared completion group, including
pre-dispatch lease, capacity and command-ID refusals. A locally unsent leg
cannot refuse the whole action after another leg may have crossed physical IO.
Receipt counters share the existing registration lifecycle and size bounds.
`order.actionCancelQueued` belongs to the router and never issues a venue cancel.
Rejecting that frame uses the ordinary error envelope: it supplies no proof
about an earlier action and cannot fabricate an action refusal or negative ACK.
See `docs/plans/callers/delegated-action-frames.md` and the shared synthetic
`tests/data/delegated-actions-v1.json` contract.

## DELEGATED restart key status (codex-oqblq9)

The existing interruption marker also accepts `reason: "waiting-for-key"`.
Marked DELEGATED handover requests expose `delegated:status` waiting for a key;
only admitted handovers report key availability. This does not acknowledge a
restored job or create persistence. Client-held TWAPs retain the existing paused
restore/explicit-resume gate; lost chases and absent schedules cannot be rebuilt.
See [restart recovery](../../../docs/plans/callers/delegated-restart-recovery.md)
for the wire contract, scope and measured recovery limits.

### Financial references in a selected ticker table

The server independently unions the requested selection with non-flat positions
and nonterminal orders. Initial snapshot chunks retain private-first ordering
for historical-fill handling; the union arrives before readiness. Zero contracts
alone do not prove flatness: notional must
also be zero. A changed live reference set publishes a complete public catalogue and
ticker baseline before the private rows, retains the old/new union until those
rows pass, then emits the reduced baseline. This also covers private-only updates
while the public timer is waiting. Catalogue publication avoids references to a
public catalogue still queued by pacing. Such structural changes are infrequent;
ordinary quantity changes retain existing pacing. Legacy full-table bytes pass
unchanged. All private section payloads/string references and their relative order
remain original, and each frame's `STATUS` stays beside its positions table after
the union; source ticker observations are remapped, never replaced with a
receipt timestamp. Unreadable financial state uses the existing resnapshot path
instead of guessing which ticker rows can be removed. No wire or input limit changes.

### Algo Live Activity reads (TEAL-322)

The same `/proof/live-activity/position` route accepts `kind: "algo"`, `jobId`
and `algoType` (`twap`, `chaser`, `exec`). It resolves one unambiguous hosted
account label under the user and venue, including COSIGNED accounts. Reads
return `{status:"algo",algo:{jobId,algoType,symbol,side,status,target,filled,
averagePrice,endsAt,updatedAt}}` or `unavailable`; they never restore or run a job.
The account actor retains bounded recent job snapshots for the gateway after
completion. TWAP/chaser progress uses measured fills; submitted slices do not count.
Every EXEC instead reports `completedSteps`, `totalSteps`, `currentStepSymbol`
and `currentStepSide`, including parallel, zero-step and non-order commands.
The registration symbol stays `EXEC` while the current command's market changes.
Expired action fences end the activity through a read-only observation; they
never resume a command or weaken the trading fence.
Unknown fills/prices are null. `algo:activity` broadcasts the same snapshots to
connected clients; `algo:orders` associates acknowledged TWAP slice identities.

Only a completion event reports `completed`, `stopped` or `failed`, and no later
snapshot replaces those. Terminal `unknown` (with null `endsAt`) marks a TWAP
halted by a typed `twap:outcome`, which no later snapshot revives; a running job
missing from the account's complete chaser/TWAP lists, which may run again if a
restore lists it; a chase whose `isStopped` is set while its cancel settles; and
any non-terminal row when its algo host stops, whether by dispose, feed end or
router fence. Once the host stops, later progress or listings cannot make a row
live again; completions emitted while it settles still refine them.

Each job's order journal is bounded: at most 64 unmeasured owned ids and 1024
held (measured) orders. Overflow drops the id and withholds `averagePrice`, leaving
measured fills as a lower bound. A held order retires into cumulative totals once
the venue closes it, or once it has left both the book and its job's current ids. The
last 256 retired ids are remembered so a re-listed one is never counted twice.
A filled order that ends before its executions arrive waits, up to 64 per job,
for them to price it; overflow folds the oldest in unpriced. The account keeps
at most 8192 executions from every batch, rejoins included: unmatched ones are
evicted first, and tracked evidence over half that budget is dropped and marks
its jobs incomplete. A completion confirming the measured quantity keeps its average.

Hosted activity observers and snapshot-only chaser/TWAP events compile only for native targets. Browser WASM retains its existing algo execution and app-owned LOCAL activity updates.

### Owner algo observations (TEAL-340)

`POST /proof/live-activity/algos {userId}` uses the same Access verifier and
returns `{status:"algos",accounts,observedAt,ownerEpoch}` or `unavailable`, with
`Cache-Control: no-store`. It observes only existing private DELEGATED accounts
under the complete owner ID. It never joins, restores, holds, parks or renews
retention, and never dispatches a trading command.

Each account result has its canonical `accountId`, `exchange`, display
`accountName`, up to two `algos` in Unicode scalar job-ID order and its full active `total`.
Rows carry job/type/market/side/status, nullable measured fills and average,
target and market-step display precision; EXEC additionally carries measured
step progress. Precision preserves the shortest decimal step exactly (up to
twelve digits); relative floating-point tolerances never drop display digits.
Idle TWAPs never started and terminal rows are omitted. A late
EXEC progress event cannot revive a terminal row. Quiet active rows are retained;
evicting any active snapshot makes complete membership unavailable.

All host observations are queued together under one one-second deadline. Each
host reads its current chaser/TWAP membership and its event-owned EXEC snapshots,
without publishing or extending account lifetime. Account membership and every
candidate's signing generation must remain unchanged across the observation,
including COSIGNED candidates that could become DELEGATED. Router lease fencing
or a lease revision change refuses the result. `observedAt` is the request's
initial wall-clock millisecond timestamp; price reads cannot renew it.

At most 64 owner accounts and 64 KiB of encoded response are allowed. Any failed
host, invalid active row, missing market precision, poisoned lock, changed
membership/mode/lease or timeout answers `unavailable`, never a partial empty
list. `ownerEpoch` is the observed router lease epoch, nullable when none exists;
it is source metadata and grants no authority. The NX router companion must
reconcile every possible owner, validate this explicit shape, and deduplicate
canonical accounts by source epoch without guessing between conflicting copies.
This is the engine prerequisite for the single price activity's bounded algo
rows; the legacy per-job proof route remains available during native migration.

## Resident movement guards (TEAL-659 prerequisite)

The per-user drain start additionally accepts optional boolean
`protectResidents` (default false). With it true, an unexpired retained DELEGATED
provider refuses the start with HTTP 409
`{released:false,reason:"delegated-resident"}` before latch creation or conversion.
A live or reserved socket returns HTTP 409 with reason `live-socket`. A
protected latch also rejects new socket reservations while it waits on jobs.
The last socket remains counted until teardown finishes publishing retention.

The idle-release proof additionally accepts optional `purpose`, either
`"return-home"` or `"recovery"` (the default). Return-home requests apply the same
resident guard; recovery requests keep the current release rules. Unknown purposes
refuse parsing. A proof retry must use the original request ID and purpose.
Reusing an active request ID with a different purpose returns `request-spent`.
Both checks hold `User::state` through the registry/holder read and
latch decision. Refusal does not revoke a provider, stop a job or change a latch.
`/proof/user-drain` and the existing lease/release authorities are unchanged.

**The router's lazy return to the home box is not active.** Before it moves a user it wants
`residentTransferV1` from this box, in the capabilities and in the proof, and this box sends
it in neither. That is on purpose until the transfer protocol exists: without it a move would
lose a resident signer. The router then keeps the owner where it is. An idle ask that moves
nobody does not need the capability.

The guards add no export path or transfer capability advertisement. Planned-roll
resident migration still requires the reviewed box-to-box protocol and router
coordinator; these prerequisites alone do not make a resident survive a restart.

### Create-only rebalance starts (TEAL-818)

The local admin inventory advertises `rebalanceStartV1: true` and `bootId`.
Each candidate without a drain returns a `rebalanceStartToken`. The token
proves only that no latch has existed for that user since it was minted: every
latch creation (operator, protected, idle release or rebalance) clears it, and a
later inventory mints a new one. Users absent from the inventory have none. For this path, callers persist the selected
mode, cap and `rebalanceAttempt: {bootId, startToken, attemptId}` before posting
to `/admin/user-drain/start`. The attempt ID is caller generated. Use the same
request on an uncertain response. Only omission of `rebalanceAttempt` selects
the legacy start. An explicit null or malformed attempt returns HTTP 400.

Under the user admission lock, the start consumes the inventory token and
creates a latch. A matching attempt replays the same latch with its current
status. A different latch returns HTTP 409 `already-draining`, including an
idle release latch. The original requested cap and protection mode are bound to the attempt.
A retry with different values returns `attempt-mismatch`, even if a legacy
operator request has strengthened the latch's effective protection. A token the box no longer holds
(consumed, cleared by another latch, or never issued) returns
`stale-start-token` if no latch can be replayed. A protected start refused with
`delegated-resident` or `live-socket` installs no latch and spends the token
under the user lock. Any delayed or retried start with that token is stale.
The admin inventory advertises `rebalanceRefusalSpendsToken:true` for callers
that require this behavior before sending protected starts. A different boot returns
`source-restarted`. Losing the original latch or source incarnation requires
reconciling the pending move before starting a new attempt.
