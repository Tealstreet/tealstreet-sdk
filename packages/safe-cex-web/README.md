# @tealstreet/safe-cex-web

Browser pieces for `@tealstreet/safe-cex`:

- `src/candleCache/IndexedDBCandleCacheBackend`: keeps chart candles in IndexedDB.
- `src/cosigned/cosignedClient`: runs accounts COSIGNED from any web page.

## COSIGNED

The hosted exchange server runs an account's streams and algos. The page keeps the API secret,
answers the server's signing requests, and signs and sends manual orders itself.

```ts
import { createCosignedClient } from '@tealstreet/safe-cex-web/src/cosigned/cosignedClient';

const client = createCosignedClient({
  url: 'wss://host/account',
  getToken: () => fetchAccessToken(), // asked for on every connection attempt
});
const { exchange, ready, dispose } = await client.addAccount({
  accountName: 'Main',
  exchangeName: 'bybit',
  options: { key, secret },
});
await ready; // the server's first snapshot is in exchange.store
await exchange.placeOrder(order);
```

- `exchange` is an ordinary safe-cex exchange. Read `exchange.store`, call its order methods, and
  listen to its events. Never call `start()`: the server owns the streams.
- For a Hyperliquid account, `applicationId` is the wallet that holds the funds, `key` is the API
  wallet's address and `secret` is its private key, which stays in the page. For a sub-account or vault,
  `vault` is its address and `applicationId` its master's or leader's wallet. The client works out
  `hyperliquidSignerAddress`, which the server requires, from `secret`.
- `ready` rejects if the server refuses the account. The same message arrives as an `error` event.
- `getToken` is asked on every connection, and from 2 minutes before a token runs out, so that the client
  can change to a new connection without a gap. For a Flowstack session it is also asked when the order
  route signs in or renews. Always return a current token.
- `onConnection(false, problem)` says why the client can't connect: `unavailable` (it retries) or
  `tokenRefused` (only another token helps, and a pending `ready` rejects with `TokenRefusedError`).
- `current` on the added account, and the `onCurrent` option of `addAccount`, say whether the store holds
  the positions and orders as read on this connection. It is false from the drop until both have come
  again complete, and after the account is removed. It can also be false while connected: before the first
  complete read, after a missed or refused frame, or while the server reports positions incomplete or
  orders stale.
- `addAccount` refuses a Hyperliquid key that Hyperliquid says is not an API wallet approved for the
  account that orders act for: `vault` if set, else `applicationId`. If it can't find out, it adds the
  account and says so in `keyUnchecked`.
- One client per page. Add every account to it; `close()` ends their sessions on the server.
- A dropped connection resumes the same session if it returns within 60 seconds of the server
  noticing the drop, which can itself take about 30 seconds. After that the server disposes of the
  account and stops its algos; the client registers it again on reconnect.
- An account removed while disconnected is stopped on the server as soon as the session resumes. An
  account another device or tab still runs keeps running. `close()` while disconnected cannot reach
  the server, which then stops the accounts itself when those 60 seconds run out.
- An account removed while the server runs a chaser or TWAP for it keeps its signer in the page for
  up to 10 seconds, only to sign the cancels of those algos' own orders. Pass `onRemovedAlgos` to
  hear the result, and tell the user about every order in `open`: it may still rest on the exchange.
  Algos keep running while another tab or device holds the account.
- Removed while disconnected, an account loses its signer at once and `onRemovedAlgos` reports
  `unknown`. The server stops the algos on reconnect, but nobody signs their cancels, so their
  orders may still rest.
- The newest client to register an account signs for it. An unanswered signing request fails on
  the server after 15 seconds.
- A command for the server made while disconnected is reported as not sent, never queued.

Not included: orderbook and candle subscriptions over the hosted socket, and restoring TWAPs
saved by an earlier page.

## Outside this repo

[`npm/`](npm) packs the COSIGNED client with released wasm as `@tealstreet/cosigned-client`, one
installable package under the MIT licence. Releasing it is one tag, `cosigned-client-vX.Y.Z`:
[`CLAUDE.md`](CLAUDE.md#releasing-to-npm).

The committed manifest stays `"private": true`, so `npm publish` refuses anything built without
`--release`, which only the release job passes.

## Example

[`examples/cosigned-vite`](examples/cosigned-vite) is a plain Vite page that connects a Bybit
account and places a limit order. It places real orders with the key you enter.

```bash
yarn install
cd packages/safe-cex-web
node examples/cosigned-vite/fetch-wasm.mjs <release-tag> # a `rust-beta-wasm-*` GitHub release
yarn example
```

To use locally built wasm instead of a release, run `yarn rust:build-wasm --families` at the root.
You need the URL of an exchange server and an access token it accepts.
