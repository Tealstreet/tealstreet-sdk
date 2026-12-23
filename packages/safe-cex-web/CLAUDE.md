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
