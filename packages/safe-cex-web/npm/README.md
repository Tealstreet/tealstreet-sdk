# @tealstreet/cosigned-client

Trade from any web page while a hosted Tealstreet exchange server runs the account's streams and
algos. The page keeps the key: it answers the server's signing requests, and signs and sends manual
orders itself.

Everything is in the package. It has no dependencies, and ships as ES modules with types.

```bash
npm install @tealstreet/cosigned-client
```

You also need the address of an exchange server and an access token it accepts.

## Example

Connect a Hyperliquid account and place a limit order:

```ts
import { type BaseExchange, createCosignedClient, OrderSide, OrderType } from '@tealstreet/cosigned-client';
import { hyperliquid } from '@tealstreet/cosigned-client/hyperliquid';

export async function connect(server: {
  url: string; // wss://host/account
  getToken: () => Promise<string>; // asked for on every connection attempt
  wallet: string; // the 0x address that holds the funds
  apiWallet: string; // the address of an API wallet approved for it
  apiWalletKey: string; // that API wallet's private key; it stays in the page
}) {
  const client = createCosignedClient({
    url: server.url,
    getToken: server.getToken,
    venues: [hyperliquid],
    onConnection: (connected) => console.log(connected ? 'connected' : 'reconnecting'),
    onSignIssue: ({ reason }) => console.warn('signing problem:', reason),
  });
  const { exchange, ready } = await client.addAccount({
    accountName: 'Main',
    exchangeName: 'hyperliquid',
    options: { applicationId: server.wallet, key: server.apiWallet, secret: server.apiWalletKey },
  });
  exchange.on('error', (message: string) => console.error(message));
  await ready; // the server's first snapshot is in exchange.store
  return { client, exchange };
}

export async function buyLimit(exchange: BaseExchange, symbol: string, amount: number, price: number) {
  return exchange.placeOrder({
    symbol,
    side: OrderSide.Buy,
    type: OrderType.Limit,
    amount,
    price,
    reduceOnly: false,
  });
}
```

- `exchange.store` holds `markets`, `tickers`, `balance`, `positions` and `orders`. Call
  `exchange.store.subscribe(listener)` to hear about changes. Never call `exchange.start()`: the
  server owns the streams.
- `ready` rejects if the server refuses the account. The same message arrives as an `error` event.
- One client per page. Add every account to it; `close()` ends their sessions on the server.
- A dropped connection resumes the same session if it returns within 60 seconds of the server
  noticing the drop, which can itself take about 30 seconds. After that the server disposes of the
  account and stops its algos; the client registers it again on reconnect.
- `addAccount` also returns `dispose()`, which removes that account. If the server was running a
  chaser or TWAP for it, pass `onRemovedAlgos` to `createCosignedClient` and tell the user about
  every order in the report's `open`: it may still rest on the exchange. Removed while disconnected,
  the report says `unknown`, and those orders may still rest too.
- The newest client to register an account signs for it.

## Hyperliquid keys

| Option          | Value                                                               |
| --------------- | ------------------------------------------------------------------- |
| `applicationId` | the address of the wallet that holds the funds                      |
| `key`           | the address of an API wallet (also called an agent) approved for it |
| `secret`        | that API wallet's private key                                       |

Use an API wallet, not the wallet's own key: an API wallet cannot withdraw. `addAccount` refuses a
Hyperliquid account without `applicationId`, because its balance, orders and positions would stay
empty while its orders still went out.

The server also requires `hyperliquidSignerAddress`, the public address of the key that signs. The
client works it out from `secret` and sends it, so **you don't set it**, and any value you pass is
replaced. If `secret` isn't a 32-byte hex key there is no address to send, and the server refuses the
account. The key itself never leaves the page.

To trade a vault or sub-account through the same API wallet, add its address as `vault`.

## Venues

Each venue is a separate import with its own WebAssembly engine, so your build contains only the
ones you import. This package has:

| Import                                    | `exchangeName`                   |
| ----------------------------------------- | -------------------------------- |
| `@tealstreet/cosigned-client/hyperliquid` | `hyperliquid`, `hyperliquidspot` |

The engine is fetched when the first account is added. A Content Security Policy needs
`'wasm-unsafe-eval'` in `script-src`, plus the exchange server and `https://api.hyperliquid.xyz` in
`connect-src`.

## Bundlers

The engine loads its `.wasm` with `new URL('…', import.meta.url)`, which Vite, webpack 5 and
Rollup-based tools understand. Vite 8 and webpack 5 need no configuration. If an older Vite's dev
server can't find the `.wasm`, keep the package out of dependency pre-bundling:

```js
// vite.config.js
export default { optimizeDeps: { exclude: ['@tealstreet/cosigned-client'] } };
```

It runs in the browser only. Import it from client code when you render on a server.

## Not included

Orderbook and candle subscriptions over the hosted socket, and restoring TWAPs saved by an earlier
page.

## Licence

MIT, in `LICENSE`. The bundled third-party packages keep their own licences, which are in
`THIRD_PARTY_LICENSES.md`.
