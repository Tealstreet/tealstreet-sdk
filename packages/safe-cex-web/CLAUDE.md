# CLAUDE.md — @tealstreet/safe-cex-web

Browser adapters for `@tealstreet/safe-cex`. Browser-only: no Node or Redis deps, no SSR usage.
Usage is in [`README.md`](README.md).

- **`src/candleCache/IndexedDBCandleCacheBackend.ts`** persists chart data to IndexedDB. It matches
  the cache contract of the React Native and Redis backends, so safe-cex stays storage-agnostic.
- **`src/cosigned/`** is the browser half of COSIGNED: frame decode, sign-request responder, init
  payload and wire helpers, plus `cosignedClient.ts`, which composes them for a plain page. The
  Tealstreet web app composes the same modules inside its own worker host. **There is one
  implementation:** change it here, never in a host.
- **`src/index.ts` does not export the client.** Hosts import the candle cache from the root entry,
  and re-exporting the client would pull the exchange engine into that chunk.

## COSIGNED rules

- `signRequestResponder.ts` owns reply routing. The server counts a refusal toward disposing the
  account but reads silence as a slow page, so a slow sign is **reported at 10 s, never refused**.
  A signature is dropped 15 s after its request arrived.
- An answer goes only to the connection, registration and request copy that asked. Call
  `connectionChanged()` on every open and close. Admission proofs have their own single-use route
  and never fall back to ordinary signing.
- A plain page sets the responder's `isPage`: it signs for every account it holds, so a request that
  names no account or an unknown kind is refused at once, touching no request that shares its id. A
  worker host forwards those instead.
- Only a registered account signs. Signing state left without its registration is refused.
- `registerSigningExchange` makes the engine that sends manual orders also answer the server, so
  one engine issues every nonce. `registerSigningAccount` builds a separate engine from options.
- A host's own admission rule goes through `registerSigningAccount`'s `admit`: it runs after the
  previous credentials are dropped, so a refusal never leaves an old key signing.
- `buildHostedInitPayload` is an allowlist. The secret never leaves the page, and
  `refusesCosignedInit` is asked before anything is sent because an init carries the API key.
- A removed account's `dispose` is owed until the server is known to have read it (a later pong, or
  the re-added account's own snapshot). It goes again on each resume, before any `init`. Never close
  the socket instead: that parks the account, and its algos, for 60 seconds. `owedRemovals.ts` keeps
  this for every host; pass its `has` to the responder as `removalOwed`, and drop frames for an owed
  name that carry no `instanceId`.
- **An account removed while an algo runs keeps its signer for up to 10 s** (`signingStops.ts`,
  TEAL-1102). The removal says `signStop`, and the page signs only requests the server marks
  `stopCancel`, looked up by `instanceId`, so the same account added again is never affected. The
  server's `account:stopped`, a lost connection or the time limit wipes it. A removal repeated on
  a later socket never says `signStop`, so an account removed while disconnected is wiped at once,
  reported `unknown`, and nobody signs its algos' cancels. A start counts as running until an
  account frame arrives 10 s or more after it (`createSentAlgoStarts`): before that the server may
  not have listed it. Never stop the algos from the page instead: another tab or
  device may hold the account, and only the server knows.
- On a resumed socket the `resume` proof is the first frame. A `4100` close released the session,
  so the next connection starts a new one.
- **`onConnection` is the only connection status**; its `problem` tells a refused token from a server
  out of reach (`accessTokens.ts`). A refused token is never dialed again, but `getToken` is still
  asked with backoff, so a new one brings the same accounts back. Only a pending `ready` rejects.
- **The connection is replaced 2 minutes before its token runs out** (`tokenRenewal.ts`; `renewIfDue`,
  `moveWhenQuiet`, `move` in `cosignedClient.ts`, TEAL-1302). Waiting for it to run out would cost
  signatures, and with them a running chaser. The new socket opens beside the old one and stays
  silent for 2 s, because a refused token closes it at once. Its `resume` proof then makes the server end
  the old socket and hand the accounts over, so before it is sent, no call may be unanswered, no removed
  account may still be signing, and a last ping must be answered. Commands given from then on wait, and are
  sent once or refused as not sent. The server ends the old socket as soon as it reads the proof, normally
  long before the new one's `session` frame and snapshots, so nothing feeds the accounts in between: usually a
  fraction of a second, but up to 12 s if the old socket is stuck in a send. An account unfed for 5 s is not
  `current`, while its commands go on waiting; only after 15 s without a `session` frame is the change given up.
  `checkMove` judges these limits by the clock at every message, command, tick and wake-up, never by a timer alone.
  A new socket that cannot take over is dropped, and the old one stays in use (`giveUpNext`, `moveBack`).
  Every signature goes back on the socket that asked: the server asks again for what it had not read.
  Incoming messages drive this as well as timers, which a hidden page may run only once a minute.
- **Every call the server owes an answer ends** (`unansweredCalls.ts`, TEAL-1324). An answer comes back only on
  the connection that carried the call: the server drops what it still owes when a socket ends, also when the next
  one resumes the session (`Session::close`, `sdk-rs/hosts/server/src/session.rs`). So all calls of a connection
  fail once it is replaced, dropped, silent or slept through; one that changes something fails as `unknown`.
  The exception is `nuke`, `nukePositions`, `nukeOrders` and `stopAccountAlgos`: the server answers those on
  whichever connection holds the account (`Account::notify`), so a renewal hands them to the new connection with
  the time they have left. Two of their answers don't follow it: a refusal while the account is still loading, which
  goes to the connection that asked, and one given while no connection holds the account, which is lost. Such a
  call ends as `unknown` at the engine's limit: 2 minutes for `stopAccountAlgos`, 10 for the nukes. A drop still
  fails them. Nothing is sent again. Only `findOrderByClientOrderId` has a limit of its own here (30 s), because a
  bot waits for it with an open question; other calls keep the engine's limit (2 minutes for most), as a long
  history may need it. Never turn a failed lookup into a miss.
- **`current` is the only word on whether an account's data is fresh** (`updateCurrent`, TEAL-1245): the
  store's own `positionsComplete` and `ordersStale`, on a snapshot of this connection with no frame
  missed or refused since. Removing the account turns it false for good, and `onCurrent` hears that too.
  Never add a second definition: after a drop the store still calls its old rows complete.
- **A page that slept trusts nothing old** (`pulse.ts`, `noticeSleep`). A phone wakes with a socket that
  still looks open. A gap is more than 10 s in which neither the client's 5 s tick nor a message ran, on
  either clock; messages count, because a browser may run a hidden page's timers once a minute. Every
  entry point asks first: tick, message, visibility, a call to the server, an order. The server socket is then
  replaced, and a Flowstack session's order tunnel with it (up to 2 s later, for answers on their way).
  `slept` stays until a frame of the new connection has prices, positions and orders. That is less than
  `current` on purpose: a list the server can't complete must not keep a position from being closed.
- **`RustEngineExchange.setAccountDataSource` refuses writes priced or sized from old data**
  (`accountDataGate.ts` in safe-cex): only cancels and plain limits pass. It is asked again as the request
  goes out, with a number that changes at each sleep, so an order prepared before one never follows it.
  **Never ask it when an answer arrives** (the host's `beforeSend`, not `assertCurrent`): the order may rest
  or have filled, and dropping the answer reports it `unknown`.
  **A write that has begun must finish.** The host stops asking once a command's first write is out, because
  some venues send an entry's stop, or an edit's new order, as a later request. Close-all and `setAllLeverage`
  send their later parts through `finishWrite`; a host that places an entry's stop itself must too.
  The source must not reconnect or call the host itself there. New order fields count as not plain.
- **A Hyperliquid key is checked with `userRole` before the engine is built** (`hyperliquidKeyCheck.ts`).
  The account checked is the one orders act for, `vault` before `applicationId`, as the engine picks it.
  Refuse only on an answer that settles it; anything else adds the account with `keyUnchecked`. The
  account's own wallet key is refused, because it can withdraw. Each read (two with `vault`) weighs 60 of
  the 1200 a minute that Hyperliquid allows an address, outside the engine's own count.
- **The approvals are the only messages for a visitor's main wallet** (`hyperliquidApprovals.ts`; the messages and
  the sending are safe-cex's `hyperliquid.approvals.ts`, which our own web app's functions use too). This client never
  holds that wallet: the app asks it. Never add a message that moves funds. No option takes a builder or a rate.
  `submit` checks every signature before it sends the first, and after a lost answer it asks what is approved before
  it sends one again. Hyperliquid replaces an API wallet by name, so a used name needs the visitor's word (`replaces`, with
  the address that they saw). The names are read again right before the API wallet is sent: another device may have taken one.
  **Never count the API wallets** (TEAL-1499): the limit grows with what the account has traded, so only Hyperliquid's
  refusal of a signed one means `noFreeApiWallet`. It is known by its first words, never by the number. A refused
  signature is used up ("duplicate nonce") and is never sent again; a lost answer stays `unclear`.
  Hyperliquid counts an ended API wallet until it drops it from `extraAgents`, so never filter those out: they are
  offered first, with `hasEnded` by Hyperliquid's time, and replaced only when the visitor chose them.
- **`orderRouteOpen` / `onOrderRoute` report the trade tunnel's own connection** (`orderRoute.ts`): open and
  signed in. They inform the page and must never gate an order. Only a request signs that connection in,
  so the route signs in again by itself whenever it reopens. It is `undefined`, not `false`, until a first
  attempt ends and for sessions that have no tunnel.
- A browser sees an HTTP 401 on a WebSocket as a plain failure to open. Refused is therefore known only
  from a 1008 close, a failed dial with a JWT past its own expiry, or `getToken` throwing
  `TokenRefusedError`. A 1008 on a connection the server had answered is a token running out: it
  renews quietly. Never guess refused from failed dials: a rate limit or a full server looks the same.
- **A Flowstack session's orders go through the trade tunnel** (`orderRoute.ts`), known by the token's
  `iss`. The engine picks the route before it writes the request, so edits and cancels take it too;
  only `/info` goes direct. A tunnel out of reach fails the order `notSent` after 20 s: never add a
  fallback to direct or to the HTTP proxy. An order cut off after it was sent is `unknown` and is
  never sent again. Sign-in and renewal ask `getToken` each time, never a kept token: the tunnel
  asks for a new one once, 30 s before the old one ends, so the route tries again itself (`retryRenewal`) if
  there was none yet, whatever the server connection is doing. Other sessions never open the tunnel.
- A Hyperliquid account needs `applicationId`, the wallet holding the funds. With only the API wallet
  the join succeeds and orders go out, but the balance, orders and positions never arrive.

## The npm package (`npm/`)

`npm/` packs the COSIGNED client for apps outside this repo. It holds packaging only: client changes
go in `src/cosigned/`. It sits inside this package because Copybara carries listed package
directories, and a new `packages/*` one would be outside the slice.

```bash
GH_TOKEN=$(gh auth token) node npm/build.mjs [--newest-wasm]  # dist/*.tgz, with its file list
node --import tsx npm/test-consumer.mts [--chrome <path>]     # installs it outside the repo
node --import tsx npm/test-requests.mts                       # the orders it really sends, no browser
node --import tsx npm/test-renewal.mts                        # a new connection before its token ends
node --import tsx npm/test-accounts.mts                       # whether its data is current and its key approved
node --import tsx npm/test-sleep.mts                          # an order whose answer is read only after a sleep
```

- **Released wasm, never a local build.** The build takes the `rust-beta-wasm-*` release whose inputs
  match this checkout and verifies each file against its pin. `--newest-wasm` is for tests only.
- **The published client always uses our own builder and broker codes** (`npm/src/ownBuilder.ts`): the
  options that choose another are missing from its types and dropped at run time. A new option of that
  kind in `ExchangeOptions` must be added there. `src/cosigned/` keeps them all, for our own web app.
- **It takes the time from Hyperliquid** (`npm/src/hyperliquidTime.ts`), not from Bybit, safe-cex's
  default. The engine needs it: it edits a limit in place only against a quote at most 5 s old. A
  package without Hyperliquid needs another source.
- **It offers `hyperliquid` only**, one account for perps and spot (`enableSpotMarkets: true`). `hyperliquidspot`
  is not in its `ExchangeName` and is refused at run time (`requireOffered` in `npm/src/index.ts`).
- **What only one venue has goes into its own subpath:** `npm/src/hyperliquid.ts` is part of `/hyperliquid`, and
  `build.mjs` adds the venue itself. The build fails if that subpath loads the engine at once.
- **Adding a venue:** add its names to `ExchangeName` in `npm/src/index.ts`, its wasm family to `VENUES`
  in `npm/build.mjs`, a row to the README's venue table, and a live test. Each is its own import, so an
  app's build holds only the venues it uses; every packaged venue is still downloaded by `npm install`.
- **Node built-ins are empty stubs**, which Hyperliquid never reaches. Check a new venue's signing in
  a real browser: neither the type check nor the build notices a stub that is called.
- `check-pack.mjs` refuses unexpected files, source maps, credentials, private hosts and any
  dependency.
- **`"private": true` stays in `npm/package.json`,** and the pack check requires it. Only
  `build.mjs --release <x.y.z>` drops it, in the built manifest.

### Releasing to npm

**Publishing is a public act that can't be undone: npm never lets a version be reused. It needs
an explicit yes from the owner each time.** `cosigned-client-release.yml` runs when a
`cosigned-client-vX.Y.Z` tag is pushed. It builds that version, tests the tarball outside the repo,
then publishes that same file with provenance through npm trusted publishing. There is no npm token.

1. Pick a commit on `master` that has a `rust-beta-wasm-*` release for its engine sources. This
   prints the release, or fails: `GH_TOKEN=$(gh auth token) node npm/build.mjs --release X.Y.Z`.
   Delete `npm/dist` afterwards: that tarball is publishable.
2. `git tag cosigned-client-vX.Y.Z <commit> && git push origin cosigned-client-vX.Y.Z`

A run that failed before publishing can be re-run. If its commit was wrong, use the next version.

**First release only:** npm accepts a trusted publisher only for a package that already exists, and
`exchange-mcp`'s publisher covers only that package. So publish an empty `0.0.1` to reserve the name,
then add the publisher. Do it once `cosigned-client-release.yml` is on `master`: npm drops a new
publisher that has not published within 2 days. It needs npm 11.15 or later, which the dry run checks
first, and an account with 2FA that may publish in the `@tealstreet` scope:

```bash
cd "$(mktemp -d)" && export NPM_CONFIG_USERCONFIG="$PWD/npmrc"
trust() { npm trust github @tealstreet/cosigned-client --repo Tealstreet/tealstreet-sdk --file cosigned-client-release.yml --allow-publish --yes "$@"; }
echo '{"name":"@tealstreet/cosigned-client","version":"0.0.1","description":"Reserves the name. Use 0.1.0 or later.","repository":{"type":"git","url":"git+https://github.com/Tealstreet/tealstreet-sdk.git"},"license":"MIT"}' > package.json
trust --dry-run && npm login && npm publish --access public && trust && npm logout
```

npm prints one link to sign in, then one to approve the publish. On the second, tick the box that
skips 2FA for 5 minutes, or `npm trust` prints a third. An agent can run this in a terminal (npm
only waits for a link inside a TTY) and pass the links on. The sign-in stays in the temporary
directory. `latest` moves to the first real version when that is published.
