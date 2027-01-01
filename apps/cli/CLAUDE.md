# CLAUDE.md — @tealstreet/cli

Terminal-based crypto trading interface built on Bun. Interactive REPL for direct exchange interaction.

**Remote signing lives in `services/exchange-server/`.** The legacy in-CLI `serve` mode + `serve-config.ts` (instance keypair, paired sessions, relay config) was deleted in the listener rebuild — only `src/tasks-store.ts` survives from that subtree for `~/.tealstreet/tasks.json` persistence. **The local loopback listener (`src/listener/`) is the WS+HTTP surface the browser talks to** on `127.0.0.1:53219`. Bound when the REPL launches, closed on REPL exit. See [`operations/listener.md`](../documentation/cli/operations/listener.md) for the end-to-end spec — wire shapes, auth, kill switches, ops.

TradingView webhook delivery is unavailable on the current Tealstreet service. The hosted relay client was removed from the CLI (TEAL-565). Local HTTP hooks and browser-to-CLI loopback pairing are available.

## ⚠️ RULE — keep the user-facing docs in sync

**User-facing CLI docs live in [`apps/documentation/cli/`](../documentation/cli/)** as a dedicated Docusaurus content-docs instance and ship to `docs.tealstreet.io/cli` on the next build. They are committed directly — no sync script, no mirror.

**When you change anything covered by a public doc, update the matching doc in the same commit.** This is not optional and it is easy to forget — a feature can be fully shipped (merged, released) yet invisible to users because the docs never moved. If you touch behaviour in the left column, the right-column file changes in the **same commit/PR**, full stop.

> **Before you commit any `apps/cli/src/**`behaviour change, ask: "which row of this table did I just touch?"** If the answer is any row, that doc file must be in your staged diff. Also update the matching part of`README.md` (contributor view) and the [Logging](#logging) section of this file when they overlap. Three homes, one source of truth — they drift the moment one is skipped.

Concrete pairings:

| You changed                                                                                                                                  | Update                                                                                                                                                                                                                                         |
| -------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cmd:exec` / `cmd:output` / `cmd:done` wire frames, `hello`/`welcome`, close codes, listener auth, `POST /hook/<id>` shape, kill-switch keys | [`cli/operations/listener.md`](../documentation/cli/operations/listener.md)                                                                                                                                                                    |
| New / renamed / removed REPL command, new flag, new alias                                                                                    | [`cli/reference/commands.md`](../documentation/cli/reference/commands.md)                                                                                                                                                                      |
| Logging behaviour — `console.*` routing, operational-noise suppression, severity taxonomy (`log-classify.ts`), `print`-above-prompt          | [`cli/reference/output.md`](../documentation/cli/reference/output.md) + the [Logging](#logging) section below                                                                                                                                  |
| Output surfaces — alert bar (`status-line.ts`), bottom footer (`footer.ts` / `footer-segments.ts`), scroll region (`scroll-region.ts`)       | [`cli/reference/output.md`](../documentation/cli/reference/output.md), [`commands.md#footer`](../documentation/cli/reference/commands.md#footer), [`config-files.md`](../documentation/cli/operations/config-files.md)                         |
| Write-op audit log / command tracing — `audit` command, `runId` grouping, `[fill]` attribution, rotation                                     | [`commands.md#audit`](../documentation/cli/reference/commands.md#audit) + [`config-files.md`](../documentation/cli/operations/config-files.md)                                                                                                 |
| Sizing / price grammar changes                                                                                                               | [`cli/reference/sizing-and-prices.md`](../documentation/cli/reference/sizing-and-prices.md)                                                                                                                                                    |
| Chain operators / loops / repeat / if / wait / retry behavior                                                                                | [`cli/reference/workflow.md`](../documentation/cli/reference/workflow.md)                                                                                                                                                                      |
| New / removed `$constant` or math grammar                                                                                                    | [`cli/reference/variables.md`](../documentation/cli/reference/variables.md)                                                                                                                                                                    |
| `set @x` / `sets @x` / `track max/min @x` / alias / capture syntax                                                                           | [`cli/reference/aliases-and-vars.md`](../documentation/cli/reference/aliases-and-vars.md)                                                                                                                                                      |
| Recipe-shaped patterns (trailing stop, bracket, fan-out, TWAP, listener-from-web)                                                            | [`cli/quickstart.md`](../documentation/cli/quickstart.md) and the matching `cli/recipes/*.md` deep-dive                                                                                                                                        |
| Local hook subsystem                                                                                                                         | [`cli/operations/hooks-and-webhooks.md`](../documentation/cli/operations/hooks-and-webhooks.md)                                                                                                                                                |
| Trusted-clients allowlist + pairing UX                                                                                                       | [`cli/operations/trusted-clients.md`](../documentation/cli/operations/trusted-clients.md) and `operations/pairing.md`                                                                                                                          |
| Recording / SQLite schema changes                                                                                                            | [`cli/operations/recording.md`](../documentation/cli/operations/recording.md)                                                                                                                                                                  |
| Release pipeline / homebrew / binaries                                                                                                       | [`cli/operations/releases.md`](../documentation/cli/operations/releases.md)                                                                                                                                                                    |
| Config files under `~/.tealstreet/`                                                                                                          | [`cli/operations/config-files.md`](../documentation/cli/operations/config-files.md)                                                                                                                                                            |
| Cross-trade engine — daemon, store, listener broadcast, web-CLI safety warning                                                               | [`cli/operations/cross-trade.md`](../documentation/cli/operations/cross-trade.md) + [`commands.md#cross-trade`](../documentation/cli/reference/commands.md#cross-trade) + [`config-files.md`](../documentation/cli/operations/config-files.md) |
| Safety guards (simulation / fatfinger / whitelist)                                                                                           | [`cli/reference/safety.md`](../documentation/cli/reference/safety.md)                                                                                                                                                                          |

Files excluded from the published site (via `docs.exclude` in `apps/documentation/docusaurus.config.js`): `**/CLAUDE.md`, `**/TODO.md`, `**/*.private.md`. Convention notes can stay co-located without leaking.

See [`apps/documentation/cli/CLAUDE.md`](../documentation/cli/CLAUDE.md) if one exists for the authoring convention; the dedicated `/cli/` plugin instance and its sidebar live in `apps/documentation/sidebarsCli.js`.

## Brands — one source, two binaries

`src/brand.ts` is the only place a product name, executable name, config
directory, web-app URL, docs URL or release repo is spelled. `scripts/build.sh
<brand>` inlines `TEALSTREET_BRAND` with `--define`; dev runs and tests carry no
define and resolve to `tealstreet`, so every pinned `~/.tealstreet` and
`tealstreet-*` expectation in the suite stays valid. The `disrupt` brand logs in
through `https://app.disrupt.trade` (the apex is a landing page and 404s on `/api/cli/*`), stores under `~/.disrupt/`, and self-updates
from `DisruptTrade/cli`.

**That URL is the entire auth change.** The web app picks the Auth0 tenant from
the request host (`tenantFromHost` in `apps/web/src/utils/auth/auth0.ts`), so
`/api/cli/login` on `disrupt.trade` returns a proxy token whose `userId` is
already `disrupt:<sub>`. The relay, tradetunnel and `/api/cli/*` routes are
shared and verify the shared `privateProxyKey`; do not add a brand switch to
any of them. **Infrastructure names are NOT branded** — `TEALSTREET_*` env vars,
`--tealstreet-proxy`/`--tealstreet-tunnel` flags, the relay URLs and the HoW
`Origin: https://preview.tealstreet.io` header (a WAF requirement) stay the
same on every brand. Renaming them would break docs and scripts for nothing.

Adding a config-dir or display-name literal anywhere under `src/` is a brand
leak: route it through `BRAND`. One known limit, accepted for v1: both brands
bind the listener on `127.0.0.1:53219`, so they cannot run at the same time.
**The disrupt build must never print a tealstreet.io URL** — its `docsUrl` is
the `DisruptTrade/cli` README, and `src/brand.test.ts` greps the disrupt brand
for `tealstreet.io`. The internal HoW `Origin` header and the listener's origin
allowlist are not user-visible and are exempt.

**Docs for a whitelabel are GENERATED, never hand-maintained.**
`scripts/brand-docs.mjs <brand> <out>` rebrands `apps/documentation/cli` (drops
front matter and `:::` admonitions so GitHub renders it, rewrites binary name,
config dir, env prefix, release repo, hosts and the routing flags, writes a
`README.md` index in sidebar order) and REFUSES if any page still names the
source brand. Pages whose content genuinely differs — install channels — are
whole-file overrides in `docs-brands/<brand>/`; keep them in step with the
source page when it changes. The release workflow pushes the result to the
brand's release repo under `docs/` on every `<brand>-cli-v*` tag, authored as
the token's owner, and `BRAND.docsUrl` points there. This is also why the REPL
and `account add` help on a whitelabel show `--proxy` / `--tunnel` /
`--ws-route`: both spellings are accepted on every brand (`cli-core`'s
`getCliBrand().flags` picks which one help shows), so the docs never have to
print a `--tealstreet-*` flag.

**Release:** `BRAND=disrupt yarn release:patch` pushes `disrupt-cli-vX.Y.Z`.
`cli-release.yml` derives brand, binary name and repo from the tag prefix and
skips the npm and Homebrew steps for anything but tealstreet; the Windows smoke
workflow only tests npm's version, so it never covers disrupt. Both brands share
`package.json`'s version. The release step publishes with
`DISRUPT_CLI_RELEASE_TOKEN` for disrupt and `TEALSTREET_CLI_RELEASE_TOKEN`
for tealstreet: the latter is scoped to the Tealstreet org and 403s on
`DisruptTrade/cli`, which is how v0.10.17 ended up published by hand from a
local `build.sh disrupt` of the tagged commit.

## Runtime

`src/rust-engine.ts` initializes the Rust browser artifact from a Bun embedded
asset; standalone binaries need no workspace or extracted WASM file. Build
`corepack yarn -s rust:build-wasm (on the tealstreet-sdk mirror; in tealstreet-next run `bash sdk-rs/harness/build.sh`)` from the repository root before source runs
or CLI compilation. The `*.wasm.test.ts` consumer tests (selected with
`SAFE_CEX_WASM_TESTS=1`) prove saved-account native state and an isolated
compiled binary. They do not prove live routing or authenticated connectivity.

**Bun** (not Node.js). Compiled to standalone binaries via `bun build --compile`. Cross-platform: darwin-arm64, darwin-x64, linux-x64, linux-arm64, windows-x64.

**Windows shipped 2026-09-27 and is deliberately partial.** `bun build --compile --target=bun-windows-x64` works off an unmodified tree, so the build was never the obstacle — the POSIX assumptions around it were. Two of them survive:

- **`bun build --compile` appends `.exe` itself** on a Windows target. The asset name, the `SHA256SUMS` line and the cached filename must all carry it or the npm launcher `spawnSync`s a path Windows will not execute. `assetName()` in `scripts/install-binary.cjs` is the single derivation; `src/install-binary.test.ts` pins it. Don't re-derive the suffix from `process.platform` at a second call site.
- **`tealstreet update` replaces the Windows binary by RENAME, in `src/windows-update.ts`.** Windows locks a running `.exe` — it cannot be overwritten or deleted, but it can be renamed and the open handle follows. Hence stage beside, rename current to `.old`, rename the download into place, delete `.old` on the next launch (`cleanupStaleUpdate()`, called from `index.ts` right after `interceptConsole()`). **The rollback in `swapInPlace` is the load-bearing part**: if the second rename fails and the first is not undone, the user is left with no `tealstreet.exe` at all. `windows-update.test.ts` pins that, and it fails without the rollback. A stale `.old` is also cleared before the swap, because Windows `rename` does not overwrite and one leftover would otherwise break every future update.
- **`detectInstallMethod()`'s probes must not use shell-specific syntax.** They carried `2>/dev/null`, a POSIX redirect that `cmd.exe` reads as a path under a non-existent `/dev`, so both probes threw on Windows and detection fell through to `binary`. Use `stdio: 'pipe'`.

**Windows install paths are smoke-tested; the REPL is not.** `.github/workflows/cli-windows-smoke.yml` in the public `Tealstreet/tealstreet-sdk` repo runs on a GitHub-hosted `windows-latest` runner: npm install, `--version`, `--help`, `account list`, a direct `.exe` download and the self-update. It checks npm's latest version once a day and skips one that already passed, so a new release is tested within a day; dispatch the workflow with a version to test it at once. It is separate from `cli-release.yml` on purpose: a hosted-runner outage must not fail a release that already published. Its npm install retries only `ETARGET`, for six minutes, because npm's version endpoint can show a release before its install metadata does; `cli-windows-smoke-tests.yml` tests that retry offline.

**The REPL's rendering is still unverified.** It drives DECSTBM scroll regions, a top alert bar and a bottom footer over Node `readline`. That should be fine under Windows Terminal / PowerShell 7 (ConPTY) and is expected to render badly in legacy `cmd.exe`. Nobody has run it — there is no Windows machine on the team and CI has no Windows job, so a `--version` smoke test is the most that can be automated. Treat a Windows REPL bug report as plausible rather than surprising.

### The npm package has NO `dependencies`, and that is deliberate

`files` ships three things: `bin/tealstreet.cjs`, `scripts/install-binary.cjs` and the README. The launcher downloads the platform binary and `spawnSync`s it, and between them those two files require **node builtins only**. Nothing in the tarball imports a package.

Everything the CLI actually uses is compiled INTO the binary by `bun build --compile`, so it is build-time, and it lives in `devDependencies`. **Do not move it back.** Ten of those entries are `@tealstreet/*` workspace packages at `"*"` which are not published to npm, so listing them as runtime deps made `npm install -g @tealstreet/cli` fail with `E404 @tealstreet/cli-core` for every user — resolution dies before `postinstall` ever runs, so the `--optional` flag on it saves nothing. Reported from Discord on 2026-09-24, broken since the package was first published.

## Tradetunnel / HoW WebSocket Runtime

CLI accounts that normalize to HoW/tradetunnel use the shared
`@tealstreet/http-over-websocket` package through safe-cex. That path is
load-bearing: in Node/Bun it uses a header-capable WebSocket constructor,
attaches `Origin: https://preview.tealstreet.io` plus a browser-like
`User-Agent`, and forces HTTP/1.1 via vendored `ReconnectingWebSocket` ALPN
options. Direct safe-cex exchange WebSockets to `*.tealstreet.io` use the same
header/ALPN branch in `packages/safe-cex/src/exchanges/base.ws.ts`. Do not add a
CLI-local tradetunnel socket or route tradetunnel through bare Bun native
`WebSocket`.

`src/ws-shim.ts` is separate: it protects other `*.tealstreet.io` WebSocket
clients from Bun's HTTP/2 upgrade behavior by using `tcp-websocket`. It is not
the HoW/tradetunnel auth path and should not replace `HOWWebSocket`.

## Architecture

```
src/
├── index.ts                 # Entry point (Commander.js setup)
├── repl.ts                  # Interactive REPL (readline-based)
├── config.ts                # Config: ~/.tealstreet/config.json
├── exchange-factory.ts      # Exchange instantiation from config
├── exchange-manager.ts      # Multi-exchange lifecycle
├── exchange-listeners.ts    # Exchange fill/exec-log/error/warning handlers (`setupExchangeListeners`)
├── auth.ts                  # OAuth2 login flow (port 9876 callback)
├── updater.ts               # Version checking + auto-update
├── logger.ts                # Rate-limited, deduplicated logging
├── scroll-region.ts         # Single owner of the terminal DECSTBM scroll region (top bar + footer reserve through it)
├── status-line.ts           # Top alert bar (transient warn/error/critical, auto-dims) — reserves the TOP rows
├── footer.ts                # Bottom status footer surface (always-on) — reserves 2 BOTTOM rows (divider + content); flicker-free deduped redraw; setFooterRenderer injects content
├── footer-segments.ts       # Pure built-in footer segment renderers (connection/account/balance/pnl/…) + DEFAULT_SEGMENTS
├── platform-adapter.ts      # Standalone platform adapter (non-web)
├── commands/                # CLI commands
├── listener/                # Loopback :53219 WS + HTTP (see apps/documentation/cli/operations/listener.md)
│   ├── index.ts             # startListener / stopListener
│   ├── http.ts              # /health + POST /hook/:id + WS upgrade
│   ├── ws.ts                # WS handshake + post-hello dispatch
│   ├── auth.ts              # Origin allowlist + JWT email decode
│   ├── state.ts             # listener.json + trusted-clients.json
│   ├── prompt.ts            # REPL approval prompt via adapter
│   ├── clients.ts           # REPL `clients list` / `revoke`
│   ├── account-broadcast.ts # state:accounts + fs.watch + dedup
│   ├── tasks-broadcast.ts   # state:tasks + fs.watch
│   ├── hooks-store.ts       # hooks.json + secret/token plumbing
│   ├── hook-repl.ts         # REPL `hook list/create/revoke/rotate/show`
│   ├── adapter-context.ts   # AsyncLocalStorage adapter override
│   ├── config.ts            # 3 kill-switch readers
│   └── handlers/
│       ├── cmd.ts           # cmd:exec → cmd:output → cmd:done
│       ├── account.ts       # mutate:account upsert/delete (LWW)
│       └── hook.ts          # handleHookFire (POST /hook/<id>); hooks are managed from the REPL only
├── record/                  # Market data recording (SQLite)
│   ├── database.ts          # SQLite DB (~/.tealstreet/recording.db)
│   └── recorders/           # Recorder implementations
├── tasks-store.ts           # ~/.tealstreet/tasks.json persistence
├── cross-trade-store.ts     # ~/.tealstreet/cross-trade.json persistence (StoredCrossTradeConfig = safe-cex CrossTradeConfig + id/updatedAt/deletedAt; LWW + tombstones, mirrors config.ts:accounts)
├── commands/cross-trade.ts  # `tealstreet cross-trade list|add|enable|disable|remove|run` Commander surface
├── audit-log.ts             # ~/.tealstreet/audit.log append-only write-op trail (TSBUG-107; off by default, `audit` cmd)
├── enforced-risk-settings.ts # synced enforced-risk settings read/PATCH (TEAL-471, TEAL-751)
├── auto-stop/               # Auto SL host: news-gateway socket, maintainer lease, crate-driven driver (REPL), `one-shot.ts`, `autosl`/`risk`
├── spike-triggers/          # Spike rule host on Auto SL's gateway socket (REPL), claims, orders, the `spike` command (TEAL-1316)
├── scripts-store.ts         # ~/.tealstreet/scripts/*.ts file-based loader (SPEC §5.1) + initial-load promise for the dispatcher race-fix
├── script-dispatcher.ts     # parseScriptInvocation — pure helper for runStep's `script:<name>` arm (SPEC §6.1)
├── bun-transpile.ts         # Bun.Transpiler primitive for `runScriptFromHost` (fn-ref skips it; here for forward-compat)
└── utils/
```

## Operating Modes

### One-shot commands must tear down explicitly

`runSingleCommand` ends at `teardownOneShot`, and that function calls
`process.exit`. **This is load-bearing, not belt-and-braces.** `stopExchange`
alone leaves the process alive: `virtualClock` re-arms a 15-minute sync timer
that nothing else clears, and the HoW tunnel sockets hold a ping timer —
`disposeHOWWebSockets` exists and had zero callers. The REPL never showed this
because every REPL exit path already calls `process.exit`. Shipped 0.10.5 hung
on every `tealstreet <command>` that touched an exchange; a user had to Ctrl-C
out of `balance`. `src/one-shot-teardown.test.ts` pins the wiring.

Private startup resolves before the public ticker seed, so `buy $100` and `chase` were refused with "Price data
is not available yet". `src/oneShotPrices.ts` waits (one 10 s budget per run, then a warning naming the market),
but only for commands that cannot run without a price: a new one that needs `ticker.last` goes on its list, and
anything that cancels, closes or only reads must never be on it. Both paths call `beforeChain` BEFORE the
key-rejection checks, so a key rejected during the wait is still terminal; `runStep` calls `beforeStep` for an
order later in a chain (`cancel; buy $100` cancels at once).

A rejected API key is TERMINAL on this path (exit 1) for any command whose
`requiresConnection` is not `false` — `start()` has no auth gate, so a venue
that rejected the key still "starts", and running the command anyway is what
printed a zeroed balance table that read as an empty account. Registration is
lazy, so the gate calls `ensureCommandsRegistered()` before asking the registry.

`yarn workspace @tealstreet/cli torture` exercises the whole one-shot surface
against real accounts from the keys sheet, in an isolated `$HOME`, and fails on
anything that hangs or leaks a stack trace. Nobody had tested non-REPL mode
before it.

**REPL mode** (default): Interactive terminal with readline. Watch modes (`wa`/`wp`/`wo`/`wm`) use alt screen + raw mode.

**Listener mode** (passive, always-on by default): The loopback `Bun.serve` on `127.0.0.1:53219` is bound during REPL startup and torn down on REPL exit. Gated by `config.listener.enabled`. See [`operations/listener.md`](../documentation/cli/operations/listener.md).

## Crash reporting (`src/sentry.ts`)

Sentry project `tealstreet-cli`. **Gated on `TEALSTREET_CLI_VERSION` being
defined**, which `scripts/build.sh` inlines via `--define` — so `bun run
src/index.ts` never reports and only released binaries do. `TEALSTREET_TELEMETRY=0`
opts out; `TEALSTREET_FORCE_SENTRY=1` forces it on for local verification.

Load-bearing details:

- **`uncaughtException` must flush before `process.exit`.** The handler in
  `index.ts` awaits `flushCliSentry()` (2 s cap) before exiting — a bare
  `process.exit(1)` drops the crash we most want to see.
- **A closed stdout or stderr reader is not a crash** (`tealstreet ... | head`,
  TEALSTREET-CLI-9). `endQuietlyOnClosedOutput` (`src/broken-pipe.ts`) exits on an EPIPE
  from those two streams only, with the `--json` document's code; nothing is printed or reported.
- **Nor is a terminal that went away** (a closed SSH session or pty under a running TUI,
  TEALSTREET-CLI-A/B). Bun reports it three ways, all verified in a real pty: SIGHUP, EIO on
  stdout's `'error'` event, and `setRawMode failed with errno: 5` on stdin's, which has no
  listener and so reaches the crash handlers. All three call `endOnDeadTerminal`: every
  long-running mode's `onTerminalGone` stop runs (the REPL's `stopSession`, each recorder, the
  cross-trade daemon), then the run exits with that same code, after at most 10 s; a terminal
  lost before a `--json` run's document exits 129, as a SIGHUP's default action did. **The SIGHUP
  listener is what lets the stops run at all**: Bun's default kills the process. **It is
  installed only when stdout is a terminal**, because a listener replaces an inherited ignore:
  `nohup` ignores SIGHUP and moves stdout off the terminal (GNU's moves stdin too; BSD's on
  macOS leaves it), so a recorder or `cross-trade run` under `nohup` must outlive the SSH
  session. A run whose stdout is redirected without `nohup` keeps the default and dies
  unstopped on a hangup, as before this change. **Every end of the REPL session goes through
  `src/repl-session-end.ts`**: `startRepl`'s readline and each one `recreateReadline` rebuilds
  after a watch screen close through `endReplSessionOnClose`, and `exit`/`quit` in either through
  `endReplSession`, all awaiting the one `stopSession`. The rebuilt readline used to exit on close
  without it and ignore `exit`. Each
  stop is shared by every caller (`stopOnce`, or the daemon's `stopping ??=`), because a
  hung-up pty also ends readline at once, and a second instant run would let its caller exit
  mid-cleanup. Sentry's own uncaught-exception integration sees the raw-mode error before the
  CLI's handler, so `beforeSend` drops it by `isDeadTerminalError`. A new long-running mode
  registers its stop there, or a dead terminal ends it unstopped. `terminal-gone.test.ts`
  drives a pty and fails if any of the three parts is removed, runs the fixture under GNU
  `nohup` and an emulated BSD one to pin the gate, and hangs up or types `exit` after a real
  watch screen and `recreateReadline`. Watch mode's own SIGTERM exit (143) still skips the stop;
  outside a watch the REPL has no SIGTERM handler at all.
- **This binary runs on user machines against their own accounts**, so the
  shared restrictive Sentry `dataCollection` baseline is used, `server_name` is
  deleted, and the HTTP/fetch integrations are filtered out (`Http` plus
  `NodeFetch` in Sentry v10 / `Fetch` in v11; they would attach exchange request
  URLs). `beforeSend`/`beforeBreadcrumb` redact key-shaped values (32+ chars of
  unbroken base64/hex) and any sensitive-looking key name. Don't relax these to
  "get better context" — the context is exchange API credentials.
- Uses **`@sentry/bun`**, not `@sentry/node`. The runtime is Bun and the output
  is a `bun build --compile` binary; `@sentry/node`'s OpenTelemetry
  auto-instrumentation is not reliable there.
- Same 2-per-5-minutes throttle as the web/mobile clients.
- **No diagnostics-channel integrations, and no `tracesSampleRate`.** `@sentry/bun`
  11.21 warns on stderr at every command when a channel-based integration is
  installed without a Bun preload or bundler plugin. The CLI drops the
  web-framework error integrations (Express, Fastify, Hapi, Hono, Koa, Nitro), and
  leaves `tracesSampleRate` unset because even `0` installs the channel-based
  database tracing integrations. `src/sentry.test.ts` runs these options under Bun
  and fails if stderr carries a `[Sentry]` line.

User-facing doc: [`cli/operations/config-files.md`](../documentation/cli/operations/config-files.md) → "Crash reporting".

## Config Files

All relative to the active user directory under `~/.tealstreet/profiles/<profile hash>/users/<user hash>/` (Disrupt uses `~/.disrupt/`). Paths must resolve through `storage-context.ts` on access:

- `config.json` — Account credentials, default symbol, auth token, the `listener.*` kill-switch block (`enabled` / `accountSync` / `remoteExec`, all default true), and the `footer.*` block (`enabled` on unless explicitly false, `intervalMs`, `segments[]`) for the bottom status footer.
- `tasks.json` — Persisted long-running tasks
- `cross-trade.json` — Cross-trade engine configs (`StoredCrossTradeConfig[]`). Shape extends safe-cex's `CrossTradeConfig` (master/copiers) with `id` + `updatedAt` + `deletedAt` for LWW + tombstones. The CLI daemon (`tealstreet cross-trade run`, wired in B3) and the web side both read this same shape so the listener bridge can sync edits across runtimes. Chase mode is accepted at `add` but skipped at `run` in v1 — Market and LimitSlippage only.
- `vars.json` — User variables (`set @x …`) — `Record<string, string>`
- `aliases.json` — User aliases (`alias <n> "<cmd>"`) — `Record<string, string>`
- `aliases-sync.json` — alias changes queued for the server plus its revision cursor (`src/alias-sync.ts`, shared logic in cli-core `aliasSync`). The SERVER orders changes (`supabase/cli_aliases.sql`); never add device timestamps. Only user changes through `FilePreprocessStore`'s overrides are queued — `applyRemoteAliases` and construction-time loading must not be, or every pull echoes back as a push.
- `enforced-risk.json` — the last good read of the user's synced `trade.enforcedRiskMode` and planned stops
  (`src/enforced-risk-settings.ts`, TEAL-471), from `GET /api/cli/enforced-risk` with the proxy token. A failed
  read or an expired login keeps it, so an outage never switches an enabled mode off; signed out, nothing is
  enforced. With no stored read, any failure (an expired login, or the 404 of a server without the route) warns
  once per login that the mode is not enforced, or, behind a push or resync, that openings are refused. Read at REPL start, every 20 s, and before any command whose last read is older than 30 s.
  cli-core's `prepareCliOrder` gates with it (see `packages/cli-core/CLAUDE.md`). The stored values stay raw so the
  crate applies defaults, exclusions and ownership evidence from one snapshot. A read without the ownership field
  cannot authorize a maintainer write. Enable Auto SL in web/mobile, whose owner-bound flow prepares exclusions and
  ownership before saving. `autosl off` PATCHes `{autoStopLoss:false}`
  with `X-Tealstreet-Critical-Base` from the same login. The companion NX route clears exclusions and returns the
  committed snapshot. Older in-flight GET responses cannot roll back its revision.
- `cli-export.json` — Default target for the `export` / `import` REPL
  commands (vars + aliases + reserved `binds`).
- `listener.json` — Persistent `listenerId` UUID (web clients pin it)
- `pairing.json` — Owner-only `pairingSecret` the startup checkin registers; `welcome` answers a browser's challenge with an HMAC under it, never the secret itself. One readable by others that cannot be chmodded is replaced, never registered; state files are written through a fresh exclusive temp file
- `trusted-clients.json` — Approved web `clientId` → `{label, origin, approvedAt, paired}`. An entry without `paired` predates pairing and is approved once more before it is trusted (`isTrusted`)
- `hooks.json` — Webhook registry (id + secret + command). **Contains shared secrets.**
- `scripts/` — User-authored custom scripts (one `.ts` file per script) plus three seeded files: `tsconfig.json` (only-if-missing), `types.d.ts` (regenerated on every CLI launch so ambient types stay in sync with the running binary's script-API surface — content comes from `@tealstreet/script-authoring`'s `script-types-bundle.ts`, see Phase 6 gotcha below), `hello.ts` (only-if-missing example). Loaded via dynamic `import()` by `src/scripts-store.ts`; the directory IS the registry (no JSON manifest). Invoked via the `script:<name>` REPL prefix — see SPEC §6.1 + `apps/documentation/cli/reference/commands.md#scripts`. REPL `script reload` re-scans. Phase 5's dispatcher arm in `repl.ts:runStep` awaits `awaitScriptsLoaded()` so a cold-REPL `script:foo` doesn't race the fire-and-forget initial load.
- `cli.log` — User-scoped log file (appended on startup)
- `market-data.db` — SQLite for market data snapshots

### Auto SL in the REPL (`src/auto-stop/`, TEAL-751)

The CLI HOSTS the enforced-risk crate's `AutoStopMaintainer` (combined wasm engine, registered with the policy
in `rust-engine.ts`); there is no TS Auto SL policy here. `maintainer.ts` reads the store into the crate's views,
executes the writes it asks for (reduce-only stop on the trigger source the crate names, `auto_stop_trigger`, TEAL-755,
whose client id is the venue's `mintClientOrderId` tagged by the crate's `tagAutoStopClientOrderId`, none when it
returns null; `updateOrder`; `cancelOrders`), schedules its
rechecks and prints its warnings once (`console.warn`). The crate's view takes the store's positions as they are
(flat rows with `liquidationPrice`) and one `trades[symbol]` spec per symbol (`maintainer.wasm.test.ts` drives a
real round). `lease.ts` is the CLI's
port of the web's `autoStopMaintainerLease.ts`; `gateway.ts` is the one authed news-gateway socket for `lease.*`
and `settings.*` (a second socket beside the webhook relay's, which cli-core owns).

- **The lease key is web's `autoStopLeaseKey`, byte for byte** (test vector in `maintainer.test.ts`), so the CLI
  and browsers contend for one lease. The CLI claims `visible: false` every 2 s: a visible browser takes the lease
  from it at once, and it never takes one from a browser. **The device id is per REPL process**
  (`autoStopDeviceId`), never per install: the gateway renews any socket naming the holder's device, so two REPLs
  sharing a persisted id were both holder. Two labels of one venue account contend once (the first label).
- **The gateway's answers name no claim, so they are credited strictly in order** (`answeredClaimAt`): an answer
  is never moved to a newer claim than the one it answered, and never falls back to the last claim. A
  departed contender's claims stay queued, so a late answer to one is never credited to its replacement. A
  `lease.error` (it answers a claim without naming it), an answer with no claim, or a full claim queue make the
  order uncertain: every contender goes `pending` and the socket restarts, since no answer to an old socket's
  claim reaches a new one. A grant credited too late would outlive the gateway's. **A stale-stream release retires
  every claim still out** (`generation`): they keep their FIFO slots, so later answers still match in order, but a
  delayed answer to one grants nothing to the same contender after it resumes.
- **Background rounds write only as `holder` with an unexpired grant, checked before EVERY send step.** Stricter
  than web: no `fallback` standing. Standby, no answer, a closed or silent socket, `lease.error`, or settings not
  current (a pushed revision newer than the read, or a read older than 60 s) send nothing. A grant lost mid-round
  answers the crate `accountChanged` and the round ends.
- **A stop is placed or moved only on a setting read within the last 2 s (TEAL-1054)**, as on web: the drive loop asks
  first, 1 s at most (`confirmEnforcedRiskSettings`), and looks at Auto SL's switch again. With no answer a live link
  vouches for a read under 60 s old; with the link down no stop goes until a read lands, and the trader is told once. That
  holds the background rounds alone: openings and spike rules go by `settingsCurrent` as before. An opening starts the read
  as it begins and waits for it only where a stop has to move first; that move goes even if it is not answered.
- **Simulation sends nothing** (`simulation on`, persisted in `simulation.json`; `repl.ts` passes
  `preprocessStore.getSimulation`): the driver's sync stands down and releases every lease, and the drive loop checks
  it again immediately before every place, amend and cancel, so turning it on stops a round already running. A
  pre-entry tighten under simulation refuses its opening. An unreadable flag counts as on.
- **The pre-entry tighten runs on the device that sends the order, whatever its standing** (as web, TEAL-648):
  `tightenThenAdmitAutoStop` (exported from `auto-stop/index.ts` for the gate) runs the crate's tighten to its end,
  then returns `admitOrder` under this process's Auto SL state; `autoStopActive` says when the gate takes that
  path. **The admission is read after the tighten and applied in the same synchronous
  step, inside the driver's queue** (`inputOf`, `apply`): two openings never admit against one budget, and a fill
  or a lower limit that landed during the tighten is read. A confirmed Auto SL off retires the maintainer at once
  (`active` reads the settings, not the 5 s sync), and an opening queued under it is refused, never admitted
  without its stop. It still writes only on current settings, waits up to 5 s for a running round
  (serialized with rounds; one that waited longer is refused and never runs later).
- **The frozen max loss record follows the lease** (TEAL-726, as web's `frozenWriter`). The settings read carries
  `enforcedRiskAutoStopFrozen`, and a route without it reads as not current, so nothing writes. **Settings requests
  are numbered when sent, and answers are ordered by that number, never by clock**: an older answer never replaces
  a newer one (frozen writes do not move the critical revision), a pushed revision and a `settings.resync` are
  tracked apart, and a new grant writes nothing, and admits no opening, until an answer to a request sent after the
  grant is installed (`requestEnforcedRiskReadAfterNow`, `enforcedRiskSettingsReadSeq`). **Changes are side by
  side**: each round or tighten diffs the core's record before and after and queues the sides it changed, tagged
  with the grant it ran under (`send` for a pre-entry tighten). A side whose grant ended is dropped, never sent, so
  the next holder's freeze is never overwritten. One PATCH (`writeAutoStopFrozen`) is out at a time; sides changed
  meanwhile go after it settles. **Writes are fenced by the frozen record's write counter** (NX #11883):
  `enforcedRiskAutoStopFrozenRevision` on every read and PATCH snapshot (0 when absent), and the PATCH body is
  `{enforcedRiskAutoStopFrozen, enforcedRiskAutoStopFrozenBase: <number>}`; there are no expected sides or per-side
  ids, and sending the old `Expected` key is a 400. **The base is the higher of the installed
  read's counter and this process's last taken write's `frozenRevision`** (`frozenBase`), until the read requested
  after that write's answer is installed: a read sent before the answer never rewinds it, a late answer never names a
  counter a read already passed, a follow-up queued behind the CLI's own write lands, and a batch split across writes
  names each previous write's counter in turn. Every change is checked against the installed read first. If the record moved since the base (anyone's write, web's included),
  the server writes nothing and names every side: they are all dropped, the returned counter is NOT adopted, and no
  frozen write goes out until the read requested after it is installed (`frozenReadBarrier`). A failed write keeps
  its changes and recomputes the base when it is retried on the next run, unless a newer read shows the side moved
  from what the change started from (`movedSince`): then the read decides. A change built on this process's own
  write is checked from the read after that write landed, and starts from that write's start if it did not land. A
  write taken with no counter in its answer counts from its base and holds further writes until the read after it; a
  round over a read that already passed a write still out starts from that read, never from the write; what a
  run started over is taken with its `before` (`frozenRunStart`), since a change may be sent or answered while it runs. A change
  queued behind its own write stays over a read that shows that write, and a change made over a read newer than the
  write's base waits for the read after that write's answer. The core's record is the stored one with
  the unconfirmed sides over it, so another device's side on the same account stays; an acknowledged side is kept
  over it until a read sent after the write is installed. No read resets the record while a round or tighten is
  running. **When the grant's read is installed, an unsent change from before it is checked against the side it
  adopted** (`changedFrom`, local only): one whose side differs is dropped and the read decides; unsent changes
  never price a stop over another device's record. **Grant numbers are unique across instances and a round's change
  is bound to its tracked entry**: a replaced exchange instance under the same name drops the old one's unsent
  changes, and a round that ends after the replacement captures nothing. Account/symbol maps are null-prototype
  (`emptyRecord`, `own`), so an account named `constructor` is written like any other.
- **A grant settles before it writes** (as web's `TAKEOVER_SETTLE_MS`): a round waits 2 s for a write the previous
  holder had in flight to show, then for an account frame after it (10 s without one), as well as for the post-grant
  settings read. **Only an account observation ends it early** (`accountObserved`: private stream initialized and
  healthy, positions and orders loaded); a ticker on a dead private stream does not. No round runs while the book is
  not loaded (`bookLoaded`), the fallback included. A takeover lost before that read landed clears its barrier, so this device's openings are not
  refused as "taking over" while it stands by.
- **The settings link is web's** (`criticalSettingsLink.ts`): `settings.subscribed`, `settings.resync` and
  `settings.unavailable` each require a fresh read, and while the gateway's link is down a read is current for 15 s
  (`ENFORCED_RISK_LINK_DOWN_CURRENT_MS`), not 60, with reads every 10 s. A pushed revision or resync no read has caught
  up with makes `readEnforcedRiskSettings` answer `updating` where the stored read has the mode on: the gate refuses an
  opening (or algo start) NotSent, naming the failed read's `cause`, until the read lands; closes and fills still use
  the stored read. **A stored read with the mode off is always `known`**: a user who has it off is never held up, even
  while the settings service is down (the price is that a push turning it on counts only once it is read). With no
  stored read it answers `updating` too (closes under the crate's defaults), never `off`: the setting may be on.
- **The lease renews only while this process can maintain**: a frame notes the lease only when the settings read is
  current, so with reads failing or the stream down it lapses after its frame window and a device that can maintain
  takes over.
- **The gate reaches the maintainer through `cliAutoStopHost`** (`auto-stop/index.ts`, set in `repl.ts`): an answered
  Auto SL entry and the stop it carried are recorded as Auto SL's (`noteOwnEntry`), a trader's size-less stop takes the
  side's Full slot before it is sent and hands it back on a definitive refusal (`takeFullSlot` / `restoreFullSlot`),
  and an opening algo on an Auto SL side is priced at the side's frozen max loss (`algoStart`), refused while settings
  are behind or a takeover read is out.
- **Which stops are Auto SL's is sent to the server** (`writeAutoStopOwned`, the crate's `takeOwnedRecord`): a stop
  the venue cannot tag (Bybit's Full slot) is Auto SL's only by that record, merged as a set. Only what changed since
  the last call travels, and each change is sent once, in turn; a failed one stays at the head for the next run.
- **An Auto SL opening carries its stop** (the crate's CLI gate, as web's `applyBracketStop`): the order holds the
  bracket the reservation priced, so a fill is stopped even if the REPL drops before the maintainer's next round.
  As on web, an add goes bare where a Full stop already covers its fill.
- **A stop never moves farther on a count that may be low** (TEAL-1150): the driver gives the maintainer the fills the
  position has not shown yet (`unprovenCliFills`, cli-core's `ledger.ts`), and a read that proves them schedules a round.
- **`pause` and `readOrders` steps send nothing**: a pause answers `done` after its wait, and an orders read only once
  the store holds a read asked for after the step. Of the crate's recheck times for a side, the earliest wins.
- **A stop that was sent and is not listed yet is looked for before another is placed** (TEAL-1288, the page's rule): after
  10 s the crate asks for an orders read every 3 s, places at once when a read does not list the stop, and places
  anyway 20 s after the send. Only this binding opts in (`reading_for_unseen_stops`): a host must answer `readOrders`.
- **What Auto SL waits on is the crate's answer too** (`AutoStopMaintainer.waits`: an unread balance, a side not judged
  since the turn-on, an out-of-date list, unread data, a stop not shown yet). `waits.ts` only dates and words it, for
  `autosl status` and one `warn` per wait after 15 s (web's `BALANCE_WAIT_NOTICE_MS`), with all accounts in one line because
  the terminal drops lines past its rate limit. It is asked after each round and never schedules one. Refusals
  (past max loss, a rejected stop) are the crate's own warnings, not waits. **An out-of-date or incomplete list proves
  nothing**: a stop only it shows is `unproven`, a wait it no longer shows goes back to the crate as `kept` and is
  answered again, and status says `unknown`. For 30 s after a stop is sent no text asks for
  one's own; past that it does, whatever the lists' state: the stop may never have landed.
  `storeViewOf` only reads; a run's view goes through `runViewOf`, which first settles the fills the store proves.
- **`breakeven` on Auto SL's own stop makes it the trader's** (cli-core's `editTraderStop`); `move` and `bump` do not.
- **An exclusion the crate forgot is scoped to its revision and written back** (TEAL-600): an excluded flat symbol is
  visited so the crate can forget the mark when it sees the side flat. Each forgotten mark keeps the critical
  `revision` of the read it was seen under; reads at that revision are applied without it until the stored record
  drops it, and a read at another revision drops the mark (an off/on cycle may have excluded a new trade there).
  `writeAutoStopExcludedForget` PATCHes `{enforcedRiskAutoStopExcludedForget: [[account, symbol, side], ...]}` with
  `X-Tealstreet-Critical-Base`, one revision and at most 32 KiB per write. 200 answers the sides removed; 409
  `critical_settings_moved` drops that revision's marks and the next read decides; any other failure keeps the mark
  and retries after the next round. A mark read without a revision stays local.
- **A script's close/open split is the crate's** (`HostBindings.classifyExposure` -> `cliClassifyExposure`), so the
  close a script sends first is the one the CLI gate then admits the opening against.
- **Renews only on private-stream frames** (`privateStreamLive`); 10 s without one releases once and stops
  claiming until frames resume.
- **An opening waits for a maintainer still starting** (`awaitReady`, up to 5 s: the engine loading, a settings read,
  a takeover's read). `active` is true from the moment Auto SL is on, so an early opening is never priced on the path
  without it; one that cannot be served in time is refused with the real cause. An algo start is synchronous, so it
  is refused with that cause at once. The driver's loops are self-rescheduling timeouts (`every`), never intervals.
- **The maintainer is REPL only.** `startAutoStop` is called from `startRepl` alone, before the prompt, and
  `stopAutoStop` on both exits (it releases every lease first); a login change rebuilds it.
- **One-shot commands use `one-shot.ts`**: no socket, no lease, and no write to an existing stop. An opening is
  admitted by the same crate class on the STORED frozen max loss (re-read when not current; refused, saying so, when it
  cannot be read) with `stopsStay`: the crate also checks it against the stops where they are and refuses what only a
  moved stop would fit. A side with no frozen record (a new position) uses the setting. The stop it carries is recorded
  as Auto SL's, and `saveOneShotAutoStop` awaits that write before the process exits. An opening chase or TWAP is
  refused. Known gap: a one-shot `stop` or `breakeven` does not take Auto SL's Full slot over.
- **Nothing under `auto-stop/` imports `rust-engine` statically** (it reads the wasm asset at import): the engine
  registers the maintainer class in `core.ts` when it loads. `terminal-gone.test.ts` runs without a wasm build in CI.
- `autosl off` is refused from a webhook body or web-tab `cmd:exec` locally in `repl.ts`; cli-core's
  `webhookRefusal` list should carry `autosl` too.

### Spike rules in the REPL (`src/spike-triggers/`, TEAL-1316)

The CLI HOSTS the crate's `SpikeEngineHost` through the host shared with the web
(`packages/script-api-core/src/order/spikeTriggers`); there is no rule logic in TypeScript here.

- **It lives and dies with Auto SL's gateway socket** (`onGateway` in `auto-stop/index.ts`), so a login change
  rebuilds both. Its lease is its own (`spike:<Auto SL's lease key>`), always claimed `visible: false`. No answer from
  the gateway means nothing fires; there is no fallback standing.
- **Only a `landed` claim sends** (`claims.ts`). A 4xx is `failed`; a lost or unclear answer returns nothing, and the
  engine's own 5 s wait ends the firing unsent. Keep the claim timeout under that wait.
- **Orders take the typed command's path** (`orders.ts`): `prepareCliOrder`, `openingGuards`, `startCliChase`, the
  audit log. A deferred Auto SL opening is sized as it is sent, so the size told to the engine is `cliOrderAsSent`.
  `fatFingerCeiling` (USD, synced) is asked before the send and again after Auto SL's wait (`checkCliOrderAtSend`), at
  the size and price of that moment. A market opening whose price stalled (`priceAge.ts`) is refused at both, limit on
  or off. A rule's close skips the TradFi preflight (`prepareRuleClose`); a typed close does not. No order id back is
  audited `sent, not confirmed`.
  Sizes here are the venue's own; the audit line shows coins (`coins`), as rules are typed.
- **Simulation is standing `off`**: every send is refused `notSent`, and so is every cancel except of a rule's own limit.
  Stopping a chase still works.
- **On exit** `stopAutoStop()` stops the hosts, then `spikeOrdersEnded()` waits up to 5 s for their cancels and chases
  before the exchanges stop. `left-behind.ts` files name their process, so a CLI still running is not taken for dead.
- **Rules are saved whole against the critical revision** (`saveSpikeTriggers`); a rule this version cannot read is
  written back untouched. A server without the field reads as `spikeTriggers: undefined`, never as no rules.
- `spike add|edit|arm|disarm|remove` are refused from a webhook body or web-tab `cmd:exec`. In the shell, `add`, `edit`
  and `arm` run through `runSingleCommand` because they need the market and Auto SL's state.
- `session.wasm.test.ts` fires a rule on the real engine (`SAFE_CEX_WASM_TESTS=1`).

### `login` / `logout` / `auth` exist as subcommands AND REPL commands

They were REPL-only (`repl.ts` `processSingleCommand`), so `tealstreet login`
exited with `unknown command 'login'` — while the proxy/tunnel failure path prints
exactly `Tealstreet proxy/tunnel requires authentication. Run "login" first.`
That instruction is unqualified, so a reader naturally tries it in the shell.
Both surfaces now accept the same three names; keep them in sync if either moves.

`auth` (alias `whoami`) is the fast way to distinguish "never logged in" from
"token expired" — the proxy rejects both identically, but the second reports
`Logged in … Token expires in: 0 days`.

### `account add` must use the shared account contract

Manual `account add` and account import surfaces must call
`@tealstreet/safe-cex/src/accounts/buildExchangeAccountConfig` before saving.
That safe-cex module owns exchange-specific required fields (for example
Paradex `apiKey` + `paradexAddress` + `subkeyAddress`) and routing
normalization. Do not add CLI-local `SUPPORTED_EXCHANGES` maps or hand-built
credential schemas.

### `account add` must be able to set routing

`platform-adapter.ts` has always honored `tealstreetProxy` / `tealstreetTunnel` /
`proxyRegion` on a saved account (it forwards them through
`normalizeExchangeAccountConfig`), but `account add` had **no flags to set them** —
so every CLI-added account was written with routing off and egressed **direct**.
For an IP-whitelisted key that is an immediate rejection (`OKX 50110 invalid IP`,
`Binance 401 … request ip: …`), and the symptom looks like a bad key rather than a
routing gap. `--tealstreet-proxy`, `--tealstreet-tunnel` and `--proxy-region` close
that. Any future account-creation surface must expose the same fields.

Note the proxy/tunnel path then requires `login` — an account can be added
non-interactively but not _used_ through the proxy until the OAuth flow has run.

### `account demo` opens the built-in demo account (TEAL-593)

`src/demo-account.ts` mints with safe-cex `accounts/demoAccount.ts` (`mintDemoKey`) and the CLI login, then saves
venue `paper` as that module's `DEMO_ACCOUNT_NAME`. The web app must use the same name, or two devices end up with
two accounts on one key. It still carries its own copy (`apps/web/src/utils/demoAccount/mintDemoKey.ts`) until its
cutover to this module; add no third one. A live `paper` account keeps its
name and gets the fresh key; a real account holding the name is never replaced (`freeDemoAccountName`). A login
change while the request is out saves nothing. Every failure is printed and exits 1.

### `account list` never prints signing material

On `requiresNoSecret` venues (Paradex, Polymarket) `apiKey` holds a private key, so
the old first-4/last-4 line leaked 8 characters of it (AGT-321). Print account keys only
through `src/account-key-display.ts`: those venues, and unknown ones, show the public
`paradexAddress` when present, otherwise a fixed mask. `--json` prints no key at all.

## Auth Flow

1. CLI opens browser → `{web}/cli-login?callback=http://localhost:9876/callback`.
   `openLoginPage` prints the link instead when no opener exists (no `xdg-open` on a headless host,
   TEALSTREET-CLI-7); that is not an error, and the callback server keeps waiting.
2. User authenticates via Auth0
3. Browser redirects back with JWT
4. CLI stores token in config

## MCP: there is no CLI server

Tealstreet runs exactly ONE MCP server, the hosted connector at
`apps/web/src/app/api/mcp/` (`https://preview.tealstreet.io/api/mcp`). The
CLI's own stdio MCP command was removed as a direct cutover: two registries
meant two tool vocabularies, two scope models and two renderers of the same
reads, kept in step only by parity tests. Do not add an MCP server back to the
CLI; extend the hosted connector instead.

## `--json` mode: stdout is one document

`--json` anywhere in argv (`jsonMode.ts`) is detected right after
`interceptConsole()`, before the update check. It calls
`reserveStdoutForJson()`, which makes the console interceptor send info output
to **stderr**. Patching `process.stdout.write` does NOT work: Bun's native
console bypasses it, which is why the switch lives in `logger.ts`. Results go out
through `emitJsonAndExit`, never `console.log`, whose dedupe and rate limit would
eat repeated documents. Exiting after the flush is deliberate: `fireCheckin`'s
fetch has no timeout and would otherwise hold an agent's process open.
`account list --json` uses an ALLOWLIST of fields; configs also hold secondary
keys, passphrases, seeds and bot tokens. The REPL half of `tealstreet commands`
comes from `cli-core`'s `buildCommandCatalog`, the same one the hosted MCP serves.

**`exec --json` is `runSingleCommandJson` in `repl.ts`**, a sibling of
`runSingleCommand` that must keep the same steps. Every adapter print is captured
through an ADAPTER CONTEXT `printSink`, and exchange code (which reports through
console, not the adapter) through `setConsoleTap`. That tap is load-bearing:
Bybit answers a rejected key with HTTP 200 and only LOGS it, so without it the
run printed a zeroed balance and reported `OK`. `connectToAccount` reports a
failed connect by printing, never throwing, so its code comes from the captured
line (`connectFailureCode`). Text mode uses the same tap and `summarizeOneShot` for its exit code
(TEAL-1172). `createExchange` sets `confirmPlacements`, so a venue that decides after its answer
(list in `placementConfirmation.ts`) is waited for. Codes live in `oneShotResult.ts`; the docs table in
`reference/commands.md#json` must list every one.

## Startup checkin (web mount gate)

Every CLI process fires a single best-effort `POST /api/cli/checkin`
right after `interceptConsole()` in `src/index.ts`. The server keeps it
in its own `cli_checkins` table, and the web reads it back with
`GET /api/cli/checkin` to decide whether to mount its
`CliListenerWorker` — without that gate, every user's web app was
hitting `ws://127.0.0.1:53219/ws` on every page load and logging 3+
connection errors regardless of whether they actually run the CLI.

Contract:

- `src/checkin.ts:fireCheckin()` — module-level latch (at most one
  POST per CLI process). It never throws and never prints: it runs for
  every subcommand. `checkinOutcome()` resolves to `ok`,
  `not-logged-in`, `rejected-login` (HTTP 401, an expired token, or 403, a
  token the CLI's own `login` did not mint; a restart would only resend it,
  so the warning says to run `login`), `too-many-installs` (HTTP 409: the
  account already pairs the most installs allowed on this platform in 30
  days), `unsupported-platform` or `failed` (any other non-2xx status or
  network error, with the reason).
- **A bad outcome is printed by the REPL listener** (`listener/index.ts`,
  via `describeCheckinProblem`) as a warning naming the cause and the way
  out. It used to be swallowed, and the server answered 500 to every
  check-in for months, so no unpaired browser could ever start account
  sync and nothing said why (TEAL-54). Do not make it silent again.
- Sends the stored proxy token as `Authorization: Bearer <token>`;
  the web route verifies it with the `privateProxyKey` public
  counterpart via `apps/web/src/app/api/utils/verifyProxyToken.ts`
  (NOT Auth0 `/userinfo` — the CLI's token is RS256-signed by us,
  not an Auth0 access token).
- **The body carries `pairingSecret` (`listener/state.ts:getPairingSecret()`)
  as well as `platform`.** Every browser `hello` carries a random
  `challenge`, and `welcome` answers with `pairingProof`
  (`listener/pairing.ts:computePairingProof`, HMAC-SHA256 under the secret).
  NX's `/api/cli/pairing/verify` checks it, and the web trusts the listener
  (even an already-pinned listener id) only if it passes. The secret never goes over the socket. Older CLIs wrote
  `listener.json` and `trusted-clients.json` world-readable (and profile
  migration keeps legacy copies), so anything sent to a "trusted" client
  could be fetched by replaying a copied client id. An HMAC answer to one
  challenge is useless for the next. The proof formula is pinned by a shared
  test vector on both sides; change both or neither.

If you rename either side: update both `apps/cli/src/checkin.ts` and
`apps/web/src/app/api/cli/checkin/route.ts` and
update the `/api/cli/checkin` reference in this paragraph. The
co-located web doc is `apps/web/src/components/cliListener/CLAUDE.md`
→ "Mount gate — don't remove it". The user-facing half is
`operations/listener.md#web-auto-connect-gate` and the troubleshooting
entry it links.

## Remote Signing

Remote signing lives in `services/exchange-server/`. The CLI no longer
participates in that trust model directly, but the flow is documented here
because adjacent CLI work (auth/login) interacts with the same server:

The client **always** strips API secrets before sending init messages to the
exchange server. The server never holds keys — all request signing is
delegated to the client over WebSocket.

**How it works:**

1. Client strips secret fields from the init payload — only the allowlisted
   public fields (see `INIT_FIELDS` in `ExchangeServerWorker.ts`) are sent.
2. Server detects the missing secret → creates a `WebSocketRemoteSigner` for
   that account.
3. When the exchange adapter needs a signature, it calls `remoteSigner.sign()`
   which sends a `{ t: 'sign-req' }` frame back to the browser over the same
   WebSocket.
4. Browser signs with the real key → returns `{ t: 'sign-res' }`.
5. Server fires the signed request to the exchange.

**Security model:**

- The client decides whether to sign — the server cannot request keys.
- Write operations (place order, cancel, set leverage) are placed directly
  from the client path when using hosted/serve mode; the server only handles
  read-only request signing for state fetches.
- Even a compromised server cannot trick the client into signing write
  operations.

**Key files:**

- `services/exchange-server/src/remote-signer.ts` — `WebSocketRemoteSigner`
  class (sign request/response transport, failure tracking, 5s timeout).
- `packages/safe-cex/src/remoteSigningAdapter.ts` — Axios adapter (server-side)
  that routes through the remote signer.
- `apps/web/src/utils/shim/worker/ExchangeServerWorker.ts` — Browser-side
  WebWorker: owns the single shared WS, multiplexes accounts over
  MessagePort, holds the `INIT_FIELDS` allowlist that gates what is sent to
  the server, and handles incoming `sign-req` by routing to the correct
  account port.
- `apps/web/src/controllers/exchangeController/exchangeAccountController.ts` —
  Account lifecycle logic that decides when the server worker is used.

## Logging

All paths resolve through `storage-context.ts` for the active authenticated
subject and profile. Do not cache a path at module import. `cli.log` appends
across starts, and `logs --clear` only clears the active user's log. Login
changes must discard old in-memory state and fence pending work by session
epoch; never copy accounts or credentials from the previous user's config.
Exchange output listeners capture that epoch when attached and drop old-session
events before classification, logging, auditing or watch delivery.
Every command-producing queue in `repl.ts` uses `enqueueSessionWork` at enqueue
time, including initial/recreated readline and armed triggers.
Do not rely on starting a scope only when a pending command is dispatched.
Use `captureStorageSession` for callbacks invoked outside ALS (timers, watchers,
exchange events); check it on execution and after awaits before publishing results.
Multi-account daemon startup binds each enable to that captured session and
propagates owner cancellation instead of continuing the saved account list.
Stale output and captures must not reach the new login. Footer runs enter their starting session, and every script host binding checks
the epoch captured at construction. Local-only state uses a stable separate
profile. Shared legacy-file claims belong to the physical source directory,
not individual `CONFIG_FILE` profiles; competing owners require re-entry.
The storage inventory below is relative to the user directory described in
`apps/documentation/cli/operations/config-files.md`.

**User-facing mirror: [`cli/reference/output.md`](../documentation/cli/reference/output.md) → "Output kinds".** Changing any row here means updating that doc + `README.md` in the same commit (see the doc-sync table above).

| Method                             | Terminal                                                              | Log file (`~/.tealstreet/cli.log`) |
| ---------------------------------- | --------------------------------------------------------------------- | ---------------------------------- |
| `logger.info/warn/error/debug()`   | No                                                                    | Yes                                |
| `console.log/info()`               | Above prompt, **unless operational** (then file-only)¹ — rate-limited | Yes                                |
| `console.warn/error()`             | Above prompt + mirrored on the top status bar²                        | Yes                                |
| `console.debug()`                  | No                                                                    | Only when `DEBUG=1`/`true`³        |
| `print()` / `originalConsoleLog()` | Yes (no rate limit, no suppression)                                   | No                                 |
| `printOutput()` (subcommands)      | Above prompt (no rate limit, no dedup, no suppression)                | Yes                                |

¹ Lines matching **operational** patterns (`[trackLastReceived]`, `[BaseReconnectingWebSocket]`, `[ReconnectingWebSocket]`, `RWS>`, `[HOWWebSocket]`, `[HOW] Latency`, ping/keepalive noise, balance dumps) are suppressed from the terminal (file only) — they were corrupting the readline prompt. The pattern list + the shared severity taxonomy (`operational`/`info`/`warn`/`error`/`critical`) live in `src/log-classify.ts` (`OPERATIONAL_PATTERNS`, `classifyLog`); `logger.ts:shouldSuppressLog` delegates to `isOperational()`. Add new noisy prefixes there, not in `logger.ts`. **Rust engine notices reach the CLI as `console.log(message, severity)`** (`BaseExchange.log`), so a venue `Level::Warn` notice is an INFO line here and its engine code is not visible; routine `ws.disconnected` reconnects and the optional `Bybit fee rates:` read are matched by text for that reason. Keep auth-failure and exhausted-route variants off the list.

² Non-`print` terminal output goes through `writeAbovePrompt` (readline-aware redraw) so async lines don't shred the input buffer; while a REPL watch shows the alternate screen (`altScreenWatchShowing`) it becomes a watch message (`keepWatchMessage`), because a raw write onto the alternate screen is lost on exit (TEAL-53); `console.warn`/`console.error` (and lines the taxonomy classifies `critical`) additionally call `setStatus` to mirror the latest notable event on the pinned **alert bar** (`src/status-line.ts`). The always-on **bottom footer** (`src/footer.ts`) is the other pinned surface — both over one shared scroll region (`src/scroll-region.ts`). See the "Output surfaces" row of the doc-sync table.

**Glyphs: never print a raw `✗ ⚠ ✓ ℹ`, emoji or `Σ`.** `src/console-glyphs.ts` decides ASCII for a human terminal only: stdout must be a TTY, and then the legacy Windows console (no `WT_SESSION`, or a non-UTF-8 code page) or `TEALSTREET_ASCII=1` selects it. Terminal renderers (logger terminal lines, status bar, footer, spinner, watch screens, direct `console.log` UI) use `G`. Content that can reach capture or listener sinks (anything through the platform adapter, e.g. `record list`) uses the canonical `U`, and the terminal sinks (`platform-adapter.ts` terminal branch, the logger's terminal writes, `watch-mode.ts`) apply `terminalText`, a length-preserving transliteration that leaves user data alone. JSON (`emitJson`), redirected output and capture/listener payloads are never rewritten. `console-glyphs.test.ts` fails on any printed glyph outside `G`/`U` or the transliteration table; `console-glyphs.sinks.test.ts` pins JSON, redirect and capture-sink bytes. User doc: [Windows console glyphs](../documentation/cli/reference/output.md#windows-console-glyphs).

**No bare error prefixes.** `console.error/warn` terminal text comes from `terminalErrorText` (`src/error-cause.ts`): every non-string argument contributes `describeCause(arg)` — message fields (including inside `raw_response`, `cause`, `data`, `response`), else code/kind/status, else a 300-character serialization — so `console.error('bybitdemo error', body)` can never print only the prefix.

³ `console.debug` routes to `logger.debug`, which is gated by `MIN_LOG_LEVEL` (`logger.ts`) — default `info`, so debug lines are **dropped entirely** unless `DEBUG=1`/`DEBUG=true` is set. Don't rely on debug output being in `cli.log` by default.

Bybit timestamp refusals use the Rust engine's per-account clock correction and
one bounded re-signed retry. A detected system-clock skew prints one warning per
CLI session, including the measured fast/slow offset and Windows time-sync steps.

HoW/tradetunnel request diagnostics use this same existing console/logging
path in the CLI: with `DEBUG=1`/`DEBUG=true`, the shared
`@tealstreet/http-over-websocket` adapter writes sanitized `[TradeTunnel]`
request/response summaries through `console.log`, and `log-classify.ts` marks
that prefix operational so it lands in `~/.tealstreet/cli.log` without printing
above the prompt. There is no separate network-debug file. Headers are omitted,
sensitive keys are redacted, URLs keep query-key names but not query values,
and large payloads are truncated.

Routine HOW closes and transport errors use info diagnostics; repeated failures
are reported once per retry streak and exhausted retries remain errors. URL
providers are resolved only by the dial attempt; reconnect logs never stringify
functions, queries, credentials, protocols or outgoing frames. Node/Bun relay
keepalive is native ping/pong at 15 s with a 45 s receive silence bound, separate
from Bybit's 10 s JSON ping/20 s silence and HOW's 5 s RPC ping/25 s silence.

**Convention:** Use `logger.*` for operational details (file only). Use `print()` for user-facing status lines (terminal only).

**Watch messages** (`src/watch-messages.ts`) stay in the scrollable view for the
whole watch, without a count cap or TTL. After the alternate screen closes,
`recreateReadline()` drains them to stdout before opening the prompt. Clear
them BEFORE `stopMonitorFn` on owner changes so the new login cannot replay
the old user's output. `viewportFrame` scrolls wrapped terminal rows, including
oversized single lines, and limits the hint to one terminal row.
Wrapping preserves grapheme clusters (including joined emoji); strip formatter
clear/home sequences before measuring or emitting a frame. Empty chart views
still render watch messages while waiting for their first candle.

**Exchange events (`✓ Fill:`, command output, `Exchange error:` / `warning:`) are wired by `setupExchangeListeners`, once per emitter** — `use` on an already enabled account returns the same exchange, and re-wiring it printed every fill once per switch. Add handlers there; never call `exchange.emitter.on(...)` at a call site.

**One account, one connection.** `ExchangeManager.enable` shares a connect that is still running, and
`account <name>` goes through it (`CLIPlatformAdapter.connectAccount`). It used to open its own, so typing it while
the startup connect ran left two engines: every fill printed twice, was counted twice by enforced risk, and put Auto
SL's stop too close. **The manager's `onConnected` attaches the listeners** (`repl.ts`), for every way in: an override run
(a web tab's `cmd:exec`, a scoped `when`) skips the session update, so wiring there left its fills uncounted. The
connect runs outside the command's adapter context, or later fills would print to a finished web command. Never pair `createExchange` with `startExchange` outside the manager in the REPL.

**`logger.ts` must add no module-level timers at all.** `src/index.ts` imports
it at the top, so every subcommand pays for it: a ref'd `setInterval` here meant
`account add`, `exec` and friends printed their output, finished, and then hung
until the user hit Ctrl+C. Users read that as "the CLI never exits". The dedup
map is now evicted inside `isDuplicateMessage`, which already runs per line and
already reads the clock. `logger.event-loop.test.ts` is the gate — it counts
`process.getActiveResourcesInfo()` timers across the import and fails if the
count moves. See the root CLAUDE.md rule on `setInterval`.

## Commands

```bash
yarn dev           # Run with bun
yarn build         # Build cross-platform binaries (scripts/build.sh)
yarn release       # Bump + tag + push; tag fires .github/workflows/cli-release.yml (binaries, npm, homebrew).
                   # BRAND=disrupt yarn release:patch tags disrupt-cli-vX.Y.Z → DisruptTrade/cli, binaries only.
                   # Variants: yarn release:patch | :minor | :major.
                   # NO-ARG DOES NOT BUMP — release.sh only runs `yarn version` when
                   # given an argument, so a bare `yarn release` re-tags the current
                   # version and dies on "Tag already exists". Use :patch.
                   # Recovery if package.json was bumped without tagging:
                   #   git tag cli-v$(node -p "require('./package.json').version") master && git push origin --tags
yarn test          # Vitest
yarn logs          # Tail ~/.tealstreet/cli.log
```

## Key Documentation

- `README.md` — **dev-focused** (runtime, local dev, architecture pointers, terminal/watch-mode patterns, build & release). User-facing command/usage docs are NOT here — they live in `apps/documentation/cli/` → `docs.tealstreet.io/cli`.
- `ROADMAP.md` — Feature priorities

## Gotchas

- **Builder Fee Opt Out (TEAL-571).** `platform-adapter.ts:createExchange` passes
  `builderFeeExempt` from `src/builder-fee-policy.ts`, which reads NX's
  `GET /api/cli/builder-fee-policy` with the login's proxy token (30 s reuse, one
  read in flight). Signed out, expired, a non-2xx (404 from an older server
  included), a bad body or a network error all answer `false`: the engine keeps
  the builder fee, as web does for an unknown answer. A running engine keeps the
  value it was built with; reconnect or restart picks up a change.
- Uses **Bun** runtime, not Node.js — `bun-types` in tsconfig
- Watch mode terminal takeover: must recreate readline after raw mode (corrupts state)
- **TWAP duration crosses one seam, `twapTaskParamsToOptions`**: task ms → `TwapOptions` minutes. Merge #6595 (2026-08-10) silently dropped it and every CLI TWAP stalled after slice 1 until TEAL-193; `twap-seam.test.ts` now fails if `repl.ts` stops using it.
- **`margin` is the balance command; margin MODE is `marginmode`** (TEAL-191). It calls
  the same `changeMarginType(isolated, symbol)` as the web selector. Only metadata
  `marginTypes` is checked locally. Whether an open position or order blocks the switch
  is the venue's rule, surfaced from the engine error, so don't restate per-venue lists in
  cli-core. BloFin is the exception that accepts and then leaves open-position symbols on
  their old mode, so it alone gets a warning. The account-wide label is a local set
  (Bybit, BloFin), because metadata `marginTypeIsGlobal` is also true for per-market Lighter.
  There is no Rust `exec` handler, so the web CLI cannot run it yet (`web-cli.md`).
- **One scroll region, two surfaces, both at the BOTTOM.** A terminal has a
  single DECSTBM scroll region. The alert bar (`status-line.ts`) and the
  footer (`footer.ts`) MUST NOT each call `ESC[...r` directly — they'd
  clobber each other. Both go through `scroll-region.ts`
  (`reserveAlert`/`reserveBottom`), which computes the one combined region
  `[1, rows - footer - alert]` and owns the single resize +
  `process 'exit'` reset (a leaked region breaks the user's shell).
  **The region's top must stay row 1** (TEAL-53): xterm, VTE, Konsole and
  xterm.js save a scrolled-off line to scrollback only then, and the alert
  bar's old rows 1-2 made every Linux REPL lose its scrollback and the top of
  long output. tmux/screen save history only for a FULL-screen region, so
  `pinnedSurfacesEnabled` applies no region there (override:
  `TEALSTREET_PINNED_SURFACES`), and surfaces draw only while `regionActive()`.
  readline's `_refreshLine` wipes both bottom surfaces; `hookFooterRepaint`
  repaints both. `scrollback-guard.test.ts` fails if any other module emits a
  scroll region or an alt-screen switch. Watch views scroll a frame taller than
  the terminal (`viewportFrame`) and never use the alt screen on a non-TTY.
  Surfaces keep drawing their own CONTENT and register an
  `addResizeListener` callback (fired after the region is re-applied).
  Watch-mode alt-screen calls `suspend*`/`resume*` on BOTH surfaces; the
  coordinator's suspend is a shared flag, so order doesn't matter. **Every region
  reset is wrapped in cursor save/restore** (TEAL-1241): `ESC[r` homes the
  cursor, and a bare one before `ESC[?1049h` made the terminal save row 1, so
  closing a view overwrote the last screen of output. `releaseRegion` also erases
  the pinned rows, so none are stranded in the output by a resize or an exit.
  Terminals that may ignore `?1049` (`mayLackAltScreen`: Linux console,
  screen, tmux) get the screen scrolled up by its height before the first frame. Draw a
  view's first frame through `watch.enter(render)`, which closes the view if it
  throws. `utils/watch-mode.bytes.test.ts` pins the bytes. The
  footer is **on by default** — it runs unless `config.footer.enabled` is
  explicitly `false` (the gate is `enabled !== false`, set via `footer
off`). `footer-segments.ts` is pure and unit-tested,
  the impure live snapshot (`buildFooterState`) lives in `repl.ts` and is
  injected via `setFooterRenderer`. A null/nonfinite position notional renders
  `—` for PnL percentage while preserving known currency PnL; it is never zero.
- **Footer `script` segments are hard read-only.** A `{type:'script',
name}` footer segment auto-runs the named script ~1×/sec
  (`runFooterScript` in `repl.ts`). Because of that cadence it runs with
  `FOOTER_READONLY_CAPS` (`writes: []`, no `runCommand`, no storage), so
  `capabilityCheck.ts` throws on any write/`runCommand` regardless of the
  script's own declared capabilities — a footer can **never** place or
  cancel orders. It also runs with a **silenced `CoreAdapter.print`** (only
  the return value is rendered, never terminal spam) and a **timeout +
  per-script in-flight guard** (a slow/hung script shows `!name` and never
  blocks the redraw or stacks runs). Don't loosen any of those three — an
  auto-running render surface is only safe because of them.
- **Feature-flag values from `/api/feature-flags` are mixed-type.** A flag value is now `boolean`
  OR a residual rule object (the server partial-evaluates flag rules; client-only-context leaves
  arrive unresolved). The CLI doesn't run the rule engine, so read a flag with a strict
  `flags?.FOO === true` (NOT `Boolean(flags?.FOO)` — a residual object is truthy).
  Engine: `@tealstreet/feature-flags-core/src/rules.ts`.
- Logger rate-limits to 5 msg/sec with 10s dedup window. Subcommand output in `src/index.ts` uses `printOutput()`, never `console.log`: the limit silently dropped every venue past the second from `account exchanges` and the second task from `tasks list` (AGT-172)
- Exchange integration delegates to `@tealstreet/safe-cex`
- Build inlines env vars via `--define` (`TEALSTREET_CLI_VERSION`, `TEALSTREET_BRAND`, `TEALSTREET_API`)
- **The CLI has no exchange-server client.** It never opens `connect.tealstreet.io` or
  `connect-tyo`; trades go direct or through the proxy/tunnel. The
  `TEALSTREET_EXCHANGE_RELAY_*` defines, and the `serve` supervisor examples
  that used them, outlived `serve` and were removed 2026-11-30 (AGT-409). Do
  not add a connect URL back to `build.sh` without a reader in `src/`.
- **Preprocess pipeline.** `processCommand` in `repl.ts` runs every input
  through `preprocessCommand` from `cli-core` first: expands repeat blocks,
  splits the result on `;` and `&`, expands leading aliases, substitutes
  `@vars` and `$constants` (`$size`, `$entry`, …). `;` is **sequential**
  — the runner drains in-flight fire-and-forget steps before a
  `;`-separated step (its `awaitPrior` flag), so `close all; buy $1000`
  waits for the close — while `&` is **parallel**; `sleep`/`wait` always
  block (`block: true`). See the in-flight barrier in `processCommand`
  /`runStep` (TSBUG-106).
  The legacy `@cmd` parallel prefix is still accepted for backwards
  compat — stripped + warned at preprocess time.
- **Runner failure handling.** `cli-core.executeCommand` returns
  `success: false` / `error` for handled command failures (most
  commands return `this.error(...)` rather than throwing). `runStep`
  relies on `processSingleCommand` throwing on that shape so `retry`,
  `set ec`, blocking waits, and capture writeback all see failures.
  Do not collapse returned failures back into plain `{ handled: true }`.
  `command-outcome.ts` restores allowlisted `errorDetails` (including client IDs,
  unknown outcomes and partial accepted IDs) before the REPL throws. `retry` repeats a
  command only when it is proven `notSent` with no effects. A rejection, an unknown
  outcome or a missing one is never repeated. `retry N script:<name>` follows the same
  rule over every write the run made, even ones the script caught (`script-runner.ts`
  `trackWrites`), on top of the idempotent gate.
- **`FilePreprocessStore` (`src/preprocess-store.ts`).** Subclasses
  `MemoryPreprocessStore` from `cli-core` to persist vars/aliases to
  `~/.tealstreet/vars.json` + `~/.tealstreet/aliases.json` after every
  mutation (synchronous writes — a mid-session crash doesn't lose
  state). Constructor load paths must call `super` mutators via callbacks;
  going through overridden methods rewrites the persisted files on startup.
- **`export` / `import` REPL commands** live in
  `src/commands/export-import/` because they touch the filesystem.
  Distinct from `tealstreet account export/import` (top-level
  Commander route, dumps account credentials). Registered alongside
  the record commands at REPL start and at the top of
  `executeCommandWithCapture` so serve-mode invocations also see
  them.
- **REPL `tasks` / `kill` vs top-level `tealstreet tasks`.** REPL
  `tasks` (from cli-core) lists in-process chasers + TWAPs; top-level
  `tealstreet tasks list` reads `~/.tealstreet/tasks.json` via
  `apps/cli/src/tasks-store.ts`. Both intentional; do not collapse.
- **Write-op audit log (`src/audit-log.ts`, TSBUG-107).** Off by
  default; the `audit on/off/status/tail` REPL command is handled
  inline in `processSingleCommand` (not a cli-core command — it's
  CLI-only, no FS on web). `processSingleCommand` calls
  `recordWriteOp(command, account, result)` right after
  `cliExecuteCommand`, BEFORE the failure throw so failed writes are
  logged too. `recordWriteOp` (in `audit-log.ts`, where it's unit-
  tested) owns the gating: no-op unless audit on + `result.handled` +
  head in `AUDIT_WRITE_HEADS` (which includes aliases like `mv`/`lev`
  so the same op can't slip the audit). `marginmode`/`mmode` is the one
  head whose read form is filtered out there: only `marginmode cross|isolated`
  is a write. The log is strictly
  **append-only** — never rotate/rewrite it from the CLI; `readAuditTail`
  reads the whole file (fine for now; bounded read + rotation deferred).
  **Script-driven writes are also captured** (slice 2): `script:<name>`
  steps bypass `processSingleCommand`, so every write op is audited via
  the `onWrite` binding the CLI hands
  `@tealstreet/script-api-core`'s `createCoreAdapter`. That covers all
  nine writes — `placeOrder`/`placeOrders`/`cancelOrder`/`cancelOrders`/
  `updateOrder`/`closePosition`/`setLeverage`/`setPositionMode`/
  `setMarginType`; the last two were NOT audited while the adapter was
  hand-rolled. The observer fires from inside the shared body's own catch
  (success AND failure), which is what lets `closePosition` still report
  the ids that went live when a later leg throws. `runScriptStep` records the named
  invocation (against the override-resolved account) — all tagged
  `[script]`. **Command lineage (slice 3):** every entry carries a
  `runId` shared by all writes from one top-level invocation.
  `processCommand` wraps the whole chain loop in
  `runWithAuditRunId(newRunId(), …)`; the id is an `AsyncLocalStorage`
  value (dedicated store in `audit-log.ts`, separate from the
  adapter-context ALS), and `appendAuditEntry` defaults each entry's
  `runId` from `currentAuditRunId()`. Because it's ALS, the id flows into
  fire-and-forget `&`/default steps that settle _after_ `processCommand`
  returns, into a `repeat`'s expanded steps, and into a script's internal
  order writes (run inside the same scope) — no id is threaded through
  the adapter signatures. `audit tail` renders it as `run=<id>`.
  **Fill attribution (slice 4):** write ops that return order ids feed a
  bounded in-memory `orderId → {runId, command, account}` map
  (`rememberOrderLineage`, gated on audit-on so it can't grow unbounded,
  oldest evicted past `MAX_LINEAGE`). The exchange `fill` handler in
  `setupExchangeListeners` (`src/exchange-listeners.ts`) calls
  `recordFill(fill.orderId ?? fill.id, …)`;
  on a hit it appends a `[fill]` entry stamped with the lineage's `runId`
  (set explicitly — fills arrive async, outside the run scope) and a
  `← <originating command>` pointer. Unattributable fills (placed before
  audit was on / in a prior process) are skipped.
  **Rotation + bounded read (slice 5, closes TSBUG-107):** the live
  `audit.log` is size-capped (`maxLogBytes`, 5 MB) — tracked via an
  in-memory `logBytes` counter (lazily seeded from `statSync`, so no
  `stat` per write) and rolled to `audit.log.1` (single backup, replaced
  each time) once it's exceeded, so disk use is bounded at ~2× the cap.
  `readAuditTail` scans backwards from the end (`readTailLines`, 16 KB
  chunks, decoded once to avoid splitting a multi-byte char) and dips
  into `audit.log.1` only when a recent rotation left the live log short
  — it never slurps the whole file. Test hooks:
  `__setMaxLogBytesForTest`, and `__resetAuditCacheForTest` also clears
  `logBytes`.
- **ALS adapter context (`src/listener/adapter-context.ts`).**
  Thread-locals a `printSink` via `node:async_hooks`. The five
  `printX` methods on the standalone adapter consult `als.getStore()`
  first; when set, output routes to the sink (WS frame emit). Outside
  an ALS scope they fall through to terminal+log. **This is what lets
  `cmd:exec` and webhook fires stream without touching every
  `adapter.printX` call site in `repl.ts`** (~50+ of them). Late
  frames from fire-and-forget `;`/`&` steps propagate through `.catch`
  handlers attached during the scope — `cmd:done success:true` can be
  followed by additional `cmd:output kind:'error'` frames, by design.
  The same context **also carries `accountOverride` / `symbolOverride`**:
  when set (`cmd:exec` from a web tab with `account`/`symbol` fields),
  `processCommand` and `processSingleCommand` resolve `effectiveAccount`
  / `effectiveSymbol` / `effectiveExchange` from the override (looking
  up the exchange via `exchangeManager.getExchange`) instead of the
  long-lived REPL session. The `result.sessionChanged` writeback is
  also skipped on override runs so a web tab's `account <name>`
  doesn't hijack the REPL's current account. Webhook fires don't set
  overrides — they still run against the REPL session (see
  `apps/documentation/cli/operations/listener.md` → wire frames table for `mutate:account`).
- **`removeAccount` tombstones, doesn't physically drop.**
  `apps/cli/src/config.ts:removeAccount` sets `deletedAt + updatedAt`
  on the row rather than splicing it. `listAccounts()` and
  `getActiveAccounts()` filter `!deletedAt` so local UX is unchanged;
  the full snapshot path uses `listAllAccounts()`. Tombstones GC at
  listener startup if >30 days old (`gcTombstonedAccounts()`).
  **Don't add a code path that physically drops accounts** — the
  web side treats missing-from-snapshot as "ignore" (not "deleted"),
  so a physical drop would not propagate the delete and could
  silently desync.
- **There is no hosted webhook relay in the CLI** (removed with TEAL-565).
  TradingView alerts no longer reach a CLI or browser listener and are unavailable
  until hosted webhooks run on the user's DELEGATED session (TEAL-566).
  `packages/cli-core/src/webhook/webhookGuard.ts` (`webhookRefusal`) stays in
  cli-core as the trust boundary for that front door, but the CLI itself no
  longer applies it: local hooks (`POST /hook/<id>`) run a command the user
  saved, not text from whoever holds a URL. Do not reintroduce an outbound
  webhook socket from the REPL.
- **`X-Hook-Token` length-guard.**
  `apps/cli/src/listener/hooks-store.ts:verifyHookToken`
  short-circuits on `token.length !== hook.secret.length` BEFORE
  `crypto.timingSafeEqual`. Don't remove the guard —
  `timingSafeEqual` throws `RangeError` on unequal-length buffers,
  which would surface as HTTP 500 on an empty-token POST instead of
  a clean 401.
- **Phase 6 types bundle — now in `packages/script-authoring/src/`.**
  `script-types-bundle.ts`, its drift test, and `scripts-templates.ts` moved
  out of `apps/cli/src/` because `apps/cli` and `@tealstreet/script-authoring`
  had become a turbo dependency CYCLE, which broke `yarn build` for the entire
  repo. A package may not depend on an app; the shared constants had to live in
  the package. `apps/cli` imports them via
  `@tealstreet/script-authoring/src/...`. Generated
  artifact, committed. In this mirror, run `corepack yarn generate:script-types`
  at the repo root. The mirrored writer in
  `packages/script-authoring/scripts/generate-script-types-bundle.ts` uses
  `render-script-types-bundle.ts` to call the core/web package generators,
  wrap their declarations, and render the banner and complete bundle layout.
  NX's broader `yarn generate:types` orchestrator must import that same helper.
  The bundle is imported by `scripts-templates.ts` to build `TYPES_TEMPLATE`,
  which `scripts-store.ts:ensureScriptsDir` writes to
  `~/.tealstreet/scripts/types.d.ts` on every launch. The drift test compares
  the entire committed file against the shared generator's in-memory result.
  Regenerate and commit alongside any input change. **Never hand-edit
  `script-types-bundle.ts`** — fix the generators or the source packages.
  The core generator uses a
  dedicated `packages/script-api-core/scripts/bundle.tsconfig.json`
  that carries the workspace `paths` + DOM lib inline so
  `dts-bundle-generator` can resolve `@tealstreet/*` and safe-cex's
  DOM-touching utils (CompressionFormat, BufferSource) without
  per-package include scopes.
- **Phase 6 v1.1 entry-point split (`packages/script-api-core/src/script.ts`).**
  The Phase 6 generator now walks `src/script.ts` (user-facing
  surface only), NOT `src/index.ts`. The package's `main` is still
  `index.ts` so every host consumer (CLI's `script-runner.ts`,
  `scripts-store.ts`, the web worker shim, all tests) keeps
  importing the full surface from `@tealstreet/script-api-core`
  unchanged — only the bundle target changed. The seeded
  `types.d.ts` no longer contains `InProcessProxy`, `runScript`,
  `buildApi`, capability validators, transpile helpers, etc.
  **Leak guard**: `packages/script-authoring/src/script-types-bundle.test.ts` runs 32 regex
  assertions against `CORE_TYPES_DTS` to fail CI if any host symbol
  re-appears as an actual TS declaration (textual mentions inside
  JSDoc comments are allowed — they aren't load-bearing). When
  adding a new host symbol to `index.ts`, add it to
  `HOST_ONLY_SYMBOLS` in the same PR.
- **Script-types drift runs in the OSS mirror and never skips missing tooling.**
  `corepack yarn check:script-types` imports the mirrored shared renderer and
  core/web generators directly. CI invokes it outside Turbo caching before
  general checks. It compares the complete bundle, including banner and layout,
  without writing output. Fix drift with `corepack yarn generate:script-types`
  and commit the generated bundle in the same PR; NX's excluded root
  orchestrator is not needed. The host-symbol leak guard also runs in both.
- **Script `runCommand` intentionally fails unhandled commands.**
  `src/script-adapter.ts:createStandaloneCoreAdapter().runCommand`
  calls `cli-core.executeCommand` directly, not `processCommand` /
  `runStep`. That means it does not run the preprocess pipeline, does
  not see CLI-only commands handled in `repl.ts` (`script reload`,
  `script:<name>`, hooks, logs, watch modes, record/export/import
  registration side effects), and does not process REPL-only
  `taskAction` follow-ups like TWAP startup. Because this is a narrower
  surface than the REPL, `{ handled: false }` from `executeCommand`
  must map to `RunCommandResult.ok === false` (`Unknown command: ...`),
  never silent success. If you later widen `runCommand` to route
  through `processCommand`, keep an explicit deny story for management
  commands (`script reload`, `hook create`, `clients revoke`, watch
  modes, etc.).
- **Script `getOrderbook` is subscription-backed, not best-effort.**
  `src/script-orderbook-cache.ts` subscribes through the connected
  exchange's real `listenOrderBook`, waits briefly for a snapshot, and
  rebuilds if reconnect swaps the account exchange object. The engine's books
  carry the exchange's own sizes (contracts where `market.contractSize` is not
  1), so this cache and the `record` recorder pass each book through
  safe-cex's `toScriptBook` exactly once: coins on OKX, MEXC and Bitrue,
  unchanged elsewhere (TEAL-1400). Never convert its result again. Each
  recorded snapshot stores its unit in `size_unit`; NULL means a row from
  before that column, which is scaled wrongly on many OKX markets. A script
  that shows a size on any other exchange uses `amountBase` / `amountQuote`. Keep
  `api.getHistoricalPosition` out of the CLI target descriptor: web/mobile
  read an app position-history store, while CLI has no equivalent store.
  An on-demand `fetchHistoricalFills` call would be a thinner,
  venue-limited contract, not parity.
- **Script retry idempotency is checked before the first attempt.**
  `retry N script:<name>` must refuse a non-idempotent script before
  user code runs at all. `runScriptStep` performs this preflight; the
  lower-level `script-runner.ts` gate still protects direct host calls
  where `retry: { isRetry: true }` is supplied.
