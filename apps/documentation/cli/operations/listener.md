---
title: Listener
sidebar_position: 1
---

# Listener

The listener uses the signed-in user’s identity and approvals. Login changes close existing sockets and restart the listener for the new user; a pending approval cannot cross that change. See [user profiles and migration](./config-files.md#login-logout-and-migration).

The local listener is an HTTP + WebSocket server that the standalone CLI binds
on `127.0.0.1:53219`. It exposes three things to localhost: a health endpoint,
a per-hook webhook fire endpoint, and a WebSocket upgrade that lets the web
app drive the standalone CLI as a remote target. Standalone-only — there is no
listener in the web CLI runtime. Relevant when you want to pair the web tab to
a running CLI or keep accounts streaming on a dedicated host while you switch
browsers. Hosted TradingView webhooks do not use this server: they arrive
over the CLI's outbound relay connection — see
[Hooks & webhooks](./hooks-and-webhooks.md#hosted-webhooks).

---

## HTTP surface

| Method + path     | Auth                            | Purpose                                                                  |
| ----------------- | ------------------------------- | ------------------------------------------------------------------------ |
| `GET /health`     | none                            | Liveness probe. Returns `{ ok: true, pid, port }`.                       |
| `POST /hook/<id>` | `X-Hook-Token: <32-hex secret>` | Fire a registered hook. See [Hooks & webhooks](./hooks-and-webhooks.md). |
| WS upgrade `/ws`  | origin allowlist + double-trust | Bidirectional channel for the web `listener` target.                     |
| anything else     | —                               | `404`.                                                                   |

`GET /health`:

```text
$ curl http://127.0.0.1:53219/health
{"ok":true,"pid":42101,"port":53219}
```

---

## WebSocket handshake

When the web app's CLI tab targets `listener`, it opens
`ws://127.0.0.1:53219/ws` and runs through this sequence:

1. **Origin allowlist.** The Sec-WebSocket-Origin header is checked against
   the configured allowlist before the socket is accepted.
2. **`hello` frame.** Client must send `{ t: 'hello', clientId, label?, challenge? }` as
   its first frame. `clientId` is a UUID the web app generates and persists
   per browser-tab namespace; max 64 chars. `label` is an optional human
   string for the trust prompt.
3. **Trust check.** The CLI looks up `clientId` in
   `~/.tealstreet/trusted-clients.json`. Paired clients pass through
   silently. Unknown clients, and entries approved before pairing, pause the
   WS handshake and trigger a REPL prompt asking the operator to approve or
   deny.
4. **Accept or reject.** On approval the CLI replies
   `{ t: 'welcome', listenerId, pairingProof?, user: { email } }`. `pairingProof`
   answers the hello's `challenge` (current browsers send one in every hello). On rejection it replies
   `{ t: 'rejected' }` then closes the socket with code **4001**.
5. **Topic subscribe.** Welcomed clients receive snapshots for the topics
   they care about: `accounts`, `tasks`, `hook-output`.

Once a client is welcomed, all further interaction happens via the wire
frames below.

---

## Wire frames

Every frame is JSON with a discriminator field `t`. Listed in handshake-then-
runtime order.

| `t`                         | Direction    | Payload                                                                   | Purpose                                                                                                                                                                                                                  |
| --------------------------- | ------------ | ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `hello`                     | client → CLI | `{ clientId, label?, webCrossTradeActive?, challenge? }`                  | First frame after socket open. Identifies the web client. `webCrossTradeActive` defaults `false` and signals that this tab is the cross-trade leader with enabled configs — drives the CLI dual-engine warning.          |
| `client:state`              | client → CLI | `{ webCrossTradeActive }`                                                 | Post-hello update to the per-session feature flags carried in `hello`. Fired when the web tab's leader/lock state changes mid-session.                                                                                   |
| `welcome`                   | CLI → client | `{ listenerId, pairingProof?, user: { email } }`                          | Acceptance. `listenerId` is the CLI's persistent UUID — the web app pins it to detect "different CLI" on the next connect. `pairingProof` answers the hello `challenge`; the web has the server verify it on every connect. Email is display-only. |
| `rejected`                  | CLI → client | (empty body)                                                              | Trust denied. Always followed by close code `4001`.                                                                                                                                                                      |
| `cmd:exec`                  | client → CLI | `{ id, command, account?, symbol? }`                                      | Execute `command` as if typed at the REPL prompt. Optional `account` / `symbol` scope the run.                                                                                                                           |
| `cmd:output`                | CLI → client | `{ id, kind, text }` — `kind ∈ print \| success \| warn \| error \| info` | Streamed output. Same `PrintKind` values as the REPL renders (see [Output](../reference/output.md#output-kinds)). Webhook fires also stream on the `hook-output` topic.                                                  |
| `cmd:done`                  | CLI → client | `{ id, success, error? }`                                                 | Run finished. Stray late `cmd:output` frames from `;` / `&` chains may still arrive after this — match by `id`.                                                                                                          |
| `mutate:account`            | client → CLI | `{ id, op: 'upsert' \| 'delete', account?, name?, updatedAt? }`           | LWW merge of an account from the web side into the CLI's `accounts` list.                                                                                                                                                |
| `mutate:ack`                | CLI → client | `{ id, data? }`                                                           | Mutation succeeded.                                                                                                                                                                                                      |
| `mutate:err`                | CLI → client | `{ id, error }`                                                           | Mutation failed.                                                                                                                                                                                                         |
| `state:accounts`            | CLI → topic  | `{ accounts: [...] }`                                                     | Full snapshot. Pushed on subscribe + after each write (debounced).                                                                                                                                                       |
| `state:tasks`               | CLI → topic  | `{ tasks: [...] }`                                                        | Snapshot of `tasks.json`.                                                                                                                                                                                                |
| `state:cross-trade`         | CLI → topic  | `{ running, pid?, startedAt?, configCount, configs: [...] }`              | Engine running-state snapshot fed by `~/.tealstreet/cross-trade-running.json` (daemon heartbeat) + the `cross-trade.json` registry. Stale heartbeats (>15s) report `running:false`. See [Cross-trade](./cross-trade.md). |
| `mutate:cross-trade-config` | client → CLI | `{ id, op: 'upsert' \| 'delete', config?, configId?, updatedAt? }`        | LWW merge of a `StoredCrossTradeConfig` row from the web side. Same shape as `mutate:account` — incoming wins on strict `updatedAt` >.                                                                                   |

---

## Auth model

Three opaque identifiers cooperate to gate the WS.

| Identifier   | Lives where                                            | Used for                                                                                                              |
| ------------ | ------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------- |
| `clientId`   | Web app (browser-tab namespace UUID; max 64)           | Sent in `hello`. Looked up in `trusted-clients.json` for double-consent.                                              |
| `listenerId` | `~/.tealstreet/listener.json` (generated on first run) | Sent in `welcome`. Web pins it on first approval and surfaces a warning if a later `welcome` returns a different one. |
| `pairingSecret` | `~/.tealstreet/pairing.json` (owner-only)           | Registered with your account by the startup check-in. Never sent over the socket: `welcome` carries only an HMAC answer to the browser's challenge, which the server checks on every connect. |

Layers on top:

- **Double-consent.** First connection from a new `clientId` always triggers
  a REPL prompt. The operator must approve before the socket completes. See
  [Trusted clients](./trusted-clients.md) for the persistence shape and
  revocation commands.
- **Origin allowlist.** Enforced before the handshake even starts.
- **JWT email.** The `welcome.user.email` is pulled from the standalone
  CLI's stored OAuth token. Display only — there is no incoming JWT and the
  email is not used as an auth credential.

---

## Kill switches

All three default to `true`. They live under `listener.*` in `config.json`
and are read fresh on every call — no memoization, no restart needed.

| Flag                   | What it gates                                          | Effect when `false`                                                         |
| ---------------------- | ------------------------------------------------------ | --------------------------------------------------------------------------- |
| `listener.enabled`     | Whether the loopback server binds at all.              | Server never starts. `POST /hook/<id>` returns **503**. WS upgrade refused. |
| `listener.accountSync` | `state:accounts` broadcasts + `mutate:account` accept. | Accounts topic stops emitting; `mutate:account` returns `mutate:err`.       |
| `listener.remoteExec`  | `cmd:exec` frames and `POST /hook/<id>` fires.         | `cmd:exec` returns an error frame; webhook fires return **423**.            |

To set them, edit `~/.tealstreet/config.json` directly:

```json
{
  "listener": {
    "enabled": true,
    "accountSync": true,
    "remoteExec": false
  }
}
```

---

## Files on disk

All under `~/.tealstreet/`. Override the directory with the
`TEALSTREET_CONFIG_DIR` env var if you need a non-default location.

| File                   | Contents                                                          | Sensitive?                        |
| ---------------------- | ----------------------------------------------------------------- | --------------------------------- |
| `listener.json`        | `{ listenerId, createdAt }`                                       | no                                |
| `pairing.json`         | `{ pairingSecret, createdAt }`                                    | **yes — owner-only (0600)**       |
| `trusted-clients.json` | `{ clients: [{ clientId, label, origin, approvedAt, paired }] }`  | owner-only (0600)                 |
| `hooks.json`           | `{ hooks: [{ id, name, secret, command, account?, createdAt }] }` | **yes — contains shared secrets** |

Older `listener.json`, `trusted-clients.json` and `pairing.json` files in your
profile are tightened to 0600 at startup (not on Windows, which has no such
file modes). A `pairing.json` that others can read and that the CLI cannot
tighten (for example, one written by `sudo`) is replaced with a new secret,
never used.

See [Config files](./config-files.md) for the full per-file map.

---

## Port and reconnect

- Default port `53219`, hardcoded.
- **75 s client-hint timer.** If nothing connects to the listener within
  75 s of CLI startup, the REPL prints a hint reminding you to refresh the
  web tab. The web app caps its reconnect backoff at 60 s, so 75 s is
  enough headroom to assume the web side has given up.
- **Topics**: `accounts`, `tasks`, `hook-output`. A client opts in
  per-topic after `welcome`.

## Web auto-connect gate

The web app only probes `ws://127.0.0.1:53219` if it has reason to
believe the CLI is running on this machine. Without that gate, every
web user (the vast majority of whom never run the CLI) would see
`WebSocket connection failed:` errors in their browser console on
every page load.

The CLI fires a single `POST /api/cli/checkin` on every startup with
its `process.platform`. The web mounts its loopback worker if
**either**:

1. It already has a `trustedListenerId` for this device (from a prior
   successful pairing).
2. The current web platform (`darwin`/`win32`/`linux`) has a fresh
   check-in (< 14 days) for your account. The web reads it on page load
   and again whenever the tab regains focus, so a CLI started after the
   page loaded is found the next time you switch back to the tab.

Mobile browsers and the iPad desktop-mode UA are hard-skipped — they
can't reach loopback anyway.

The check-in also registers a private pairing secret for this CLI with your account. The
web connects only to a listener that proves it holds the
secret your logged-in CLI registered, so another program listening on the same port can't
receive your accounts. Each computer you run the CLI on registers its own
secret, and those secrets coexist: up to ten installs per platform that have
checked in within 30 days. Beyond that, a new install's check-in is refused
(HTTP 409) until an unused one expires; an install that paired before is
never locked out. If a browser says it couldn't prove this is your logged-in CLI, update the
CLI, restart it while logged in, then reload the page.

**First-run experience**: launch the CLI once. On the next web page
load, the gate flips on and the pairing flow runs as documented in
[Pairing](./pairing.md). After that the trustedListenerId fast-path
takes over and the worker stays live across reloads.

If the check-in fails, the CLI says so at the prompt with the reason,
for example `listener: not logged in` or `listener: could not tell
Tealstreet this CLI is running (HTTP 503)`. Until it succeeds, a browser
or desktop app that has not paired before will not offer to connect;
see [Troubleshooting](./troubleshooting.md#the-web-app-never-offers-to-connect-to-the-cli).

For the end-to-end web ↔ standalone setup, see [Pairing](./pairing.md). For
the current webhook status and local hook primitives, see
[Hooks & webhooks](./hooks-and-webhooks.md).
