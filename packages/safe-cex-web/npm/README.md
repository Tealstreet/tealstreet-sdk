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
import {
  type BaseExchange,
  createCosignedClient,
  OrderSide,
  OrderType,
  type PartialFill,
} from '@tealstreet/cosigned-client';
import { hyperliquid } from '@tealstreet/cosigned-client/hyperliquid';

export async function connect(server: {
  url: string; // wss://host/account
  getToken: () => Promise<string>; // asked for on every connection attempt and before a token runs out
  wallet: string; // the 0x address that holds the funds
  apiWallet: string; // the address of an API wallet approved for it
  apiWalletKey: string; // that API wallet's private key; it stays in the page
}) {
  const client = createCosignedClient({
    url: server.url,
    getToken: server.getToken,
    venues: [hyperliquid],
    onConnection: (connected, problem) => console.log(connected ? 'connected' : (problem?.message ?? 'reconnecting')),
    onOrderRoute: (open) => console.log(open ? 'orders can get through' : 'orders are blocked'),
    onSignIssue: ({ reason }) => console.warn('signing problem:', reason),
  });
  const { exchange, ready, keyUnchecked } = await client.addAccount({
    accountName: 'Main',
    exchangeName: 'hyperliquid',
    options: { applicationId: server.wallet, key: server.apiWallet, secret: server.apiWalletKey },
    onCurrent: (current) => console.log(current ? 'up to date' : 'positions and orders may be old'),
  });
  if (keyUnchecked) console.warn(keyUnchecked);
  exchange.on('error', (message: string) => console.error(message));
  exchange.on('warning', (message: string, partialFill?: PartialFill) => {
    if (partialFill) console.warn(`${partialFill.symbol}: ${partialFill.filled} of ${partialFill.amount} filled`);
    else console.warn(message);
  });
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
- `side`, `type` and the other enum fields of an order also take their plain strings: `'buy'`, `'limit'`.
- `ready` rejects if the server refuses the account. The same message arrives as an `error` event.
- Orders always carry Tealstreet's builder code and its default fee. The account options have no
  setting for a builder, broker or fee, and one passed anyway is dropped.
- With a Flowstack token, orders, edits and cancels go to Hyperliquid through Tealstreet's trade
  tunnel; reads go direct. If the tunnel can't be reached, the order fails after 20 seconds with
  `outcome: 'notSent'`. An order interrupted after it was sent fails with `outcome: 'unknown'` and is
  never sent again: check the open orders first.
- After an `unknown` order, new orders and edits on that coin fail at once with `outcome: 'notSent'` and
  `causeCode: 'ORDER_FENCED'` until the account's orders have been read again. This also holds after a
  page reload, or when the account is removed and added again.
- Pass `accountId` in an account's `options`: your own id for it, different for every account and the same
  each time. It stays in the page. It tells the client which account an `unknown` order belongs to.
  Without it, a Hyperliquid account is known by its `vault`, or else by its `applicationId`.
- `getToken` is asked for each connection and renewal, of the server and of the tunnel. Always return
  a current token.
- From 2 minutes before a token runs out, the client asks for the next one and changes to a new
  connection without a gap: `onConnection` and `current` stay true, and chasers and TWAPs keep running.
  It asks again every 5 to 20 seconds until `getToken` returns a token that ends later, so return a new
  one while the old one still has a minute left. A token that isn't a JWT with an `exp` is used until
  the server closes the connection; the client then reconnects.
- A call that asks the exchange server, such as `findOrderByClientOrderId` or a history read, fails with
  `code: 'CONNECTION_LOST'` as soon as its connection is replaced: ask again once connected. A lookup also
  fails after about 30 seconds without an answer, with `code: 'COMMAND_TIMEOUT'`. Neither means that the
  order was not found: only a lookup that returns says anything about the order. `nuke`, `nukePositions`
  and `nukeOrders` are the exception: they keep waiting when the client renews its connection, and nearly
  always return their real result. If that result is lost, they fail with `outcome: 'unknown'` after about
  10 minutes: check positions and orders before you try again.
- One client per page. Add every account to it; `close()` ends their sessions on the server.
- A dropped connection resumes the same session if it returns within 60 seconds of the server
  noticing the drop, which can itself take about 30 seconds. After that the server disposes of the
  account and stops its algos; the client registers it again on reconnect.
- `addAccount` also returns `dispose()`, which removes that account. If the server was running a
  chaser or TWAP for it, pass `onRemovedAlgos` to `createCosignedClient` and tell the user about
  every order in the report's `open`: it may still rest on the exchange. Removed while disconnected,
  the report says `unknown`, and those orders may still rest too.
- The newest client to register an account signs for it.

## When an order fills only partly

A market order fills what it can within 5% of the current price, and Hyperliquid cancels the rest. The
`warning` event then has a second argument, `partialFill`, beside its message:

| Field     | Value                                |
| --------- | ------------------------------------ |
| `orderId` | the order's id, as in `placeOrder`   |
| `symbol`  | the market                           |
| `side`    | `'buy'` or `'sell'`                  |
| `amount`  | the size asked for                   |
| `filled`  | the part of `amount` that was filled |

- Read these instead of the message, whose wording may change.
- Every other warning is its message alone, so `partialFill` is absent. Show the message then.
- The warning comes before `placeOrder` resolves, so its `orderId` can be one your code hasn't been
  given yet.
- Orders of an algo that the server runs are reported the same way.

## When it can't connect

`onConnection(false, problem)` says why, with a `message` to show. The client keeps trying in both
cases, at most 10 seconds apart:

| `problem.reason` | Meaning                                                         | `ready`                            |
| ---------------- | --------------------------------------------------------------- | ---------------------------------- |
| `unavailable`    | `getToken` failed, or the server can't be reached               | stays pending                      |
| `tokenRefused`   | the token was refused or has run out, so only another one helps | rejects with a `TokenRefusedError` |

- `problem` is absent when a working connection has only just dropped.
- After `tokenRefused` the client asks `getToken` again, but never sends the refused token twice. Once
  another token works, the accounts connect without being added again, and `onConnection(true)` says so.
- Throw a `TokenRefusedError` from `getToken` when no token will come, e.g. because the user signed
  out. Any other error counts as `unavailable`.
- A browser can't see why a server turned a connection away. If the server only answers it with HTTP
  401, a token that hasn't run out yet is reported as `unavailable`, and the message names both causes.
- An account that was ready keeps its data while disconnected, and its `ready` stays resolved. Its
  `current` says that the data may be old.

## After a phone sleeps

A phone that wakes can hold a connection that looks open and is dead, with prices from before. When the
page hasn't run for more than 10 seconds, the client drops its server connection and opens a new one at
once. A Flowstack session's order connection is replaced too. Other sessions send orders straight to the
exchange, with no connection to replace.
`current` turns `false`, and `onConnection` reports a drop and then the new connection.

Until the server has sent the account's prices, positions and orders again:

| Call                                                                                 | Result                               |
| ------------------------------------------------------------------------------------ | ------------------------------------ |
| a market, stop or take-profit order, and a limit with a stop or take-profit attached | refused with `outcome: 'notSent'`    |
| an edit, `nuke`, `nukePositions`, and changes of leverage or margin                  | refused with `outcome: 'notSent'`    |
| starting a chaser or TWAP                                                            | refused with `outcome: 'notSent'`    |
| a limit order with its own `price` and `amount`                                      | sent: it can't fill at a worse price |
| `cancelOrders` and `cancelSymbolOrders`                                              | sent: a cancel only removes risk     |

- **The client can't see how you worked out an `amount`.** If a limit order's size comes from the balance or
  the position, check `current` first.
- An order that was about to go out when the page slept is refused too, even if the data is fresh again.
- What has begun finishes. If the page slept after an entry was sent, its stop still goes out; if it slept
  during `nuke` or `nukePositions`, the remaining positions are still closed.
- An order already sent is never sent again. An answer that comes back after the sleep still counts, and
  the order ends as the exchange said. With no answer within the order's time limit it fails with
  `outcome: 'unknown'`: check the open orders. Some devices count the sleep toward that limit.
- Chasers and TWAPs run on the server, but the browser signs their orders. A TWAP part that falls due while
  the browser sleeps is skipped and not made up later; the TWAP goes on with its next part.
- A chaser that needs a new price while the browser sleeps is ended by the server. Its last order may still
  be open and can fill: the server keeps trying to cancel it for a while, but the browser must be awake to
  sign that. Check the open orders after a sleep.
- A clock set forward by more than 10 seconds looks the same and costs one reconnect.

## When the data is current

`addAccount` returns `current`, and calls the account's `onCurrent(current)` each time it changes.
While it is `true`, `exchange.store` holds the positions and orders as read on this connection.

- It turns `false` as soon as the connection drops, before `onConnection(false)`. The old rows stay in
  the store.
- It also shows whether the prices are up to date. While the connection is down they stay as they were. A
  market order still goes out then, so that a position can be closed during an outage, with a limit 5% from
  the last known price. It fills within that limit or not at all. Only after a sleep is it refused.
- It turns `true` only when the server has sent both the positions and the orders again, complete.
  `onConnection(true)` alone doesn't mean that, and neither does a change in the store.
- It can also be `false` while connected: when the server is still reading the account, has itself
  lost part of the exchange's data, or a message to the page was missed or could not be used. Right
  after `ready` it may therefore still be `false` for a moment.
- Removing the account, with its `dispose()` or the client's `close()`, turns it `false` for good.
- A connection that dies silently is noticed only after up to about 30 seconds; `current` can't
  change before that.

## Whether orders can get through

With a Flowstack token, orders have a connection of their own, to the trade tunnel. The client opens it
and signs it in as soon as it connects, before any order. `client.orderRouteOpen` says how it is, and
`onOrderRoute(open)` is called each time that changes:

| `orderRouteOpen` | Meaning                                                                                                   |
| ---------------- | --------------------------------------------------------------------------------------------------------- |
| `undefined`      | the first attempt to connect hasn't ended, or orders go straight to Hyperliquid (no token of Flowstack's) |
| `true`           | open and signed in; renewing the token doesn't change it                                                  |
| `false`          | it couldn't open, was lost, or its token was refused                                                      |

- It informs only. An order is tried either way, and fails with `outcome: 'notSent'` after 20 seconds if
  the connection doesn't come back.
- A lost connection is opened and signed in again without an order, and the callback says when it is back.
- It is separate from `onConnection`, which is about the exchange server: either can be down alone.
- `true` is no promise that Hyperliquid accepts an order. A connection that dies silently is noticed only
  after up to about 30 seconds.
- `close()` turns a `true` to `false`, once. Nothing is reported after it.

## Hyperliquid keys

| Option          | Value                                                               |
| --------------- | ------------------------------------------------------------------- |
| `applicationId` | the address of the wallet that holds the funds                      |
| `key`           | the address of an API wallet (also called an agent) approved for it |
| `secret`        | that API wallet's private key                                       |

Use an API wallet, not the wallet's own key: an API wallet cannot withdraw. `addAccount` refuses a
Hyperliquid account without `applicationId`, because its balance, orders and positions would stay
empty while its orders still went out.

`addAccount` asks Hyperliquid whose key `secret` is, before anything is sent to the server or signed:

| Hyperliquid's answer                                  | `addAccount`                                                            |
| ----------------------------------------------------- | ----------------------------------------------------------------------- |
| an API wallet approved for the account                | adds the account                                                        |
| not an API wallet, or one approved for another wallet | fails; the message names the address the key belongs to                 |
| none within 6 seconds, or one that settles nothing    | adds the account, with a message to show in the result's `keyUnchecked` |

The wallet's own key is refused too. After `keyUnchecked` the key may be fine: don't call it wrong.

The server also requires `hyperliquidSignerAddress`, the public address of the key that signs. The
client works it out from `secret` and sends it, so **you don't set it**, and any value you pass is
replaced. If `secret` isn't a 32-byte hex key there is no address to send, and the server refuses the
account. The key itself never leaves the page.

To trade a vault or sub-account through the same API wallet, add its address as `vault` and keep its
master's or leader's wallet in `applicationId`. Orders then act for `vault`, so that is the account
`addAccount` checks:

- For a sub-account, the API wallet must be approved for its master.
- For a vault, Hyperliquid doesn't say who may trade it, so an API wallet is added with `keyUnchecked`.
- An address that is neither is refused.

## Approve an API wallet in the page

Nobody has to make an API wallet by hand and paste its key. The page makes one, and the visitor's own
wallet signs two messages: the approval of that API wallet, and that of the builder fee which every order
carries. Signing costs nothing.

```ts
import { prepareHyperliquidApprovals } from '@tealstreet/cosigned-client/hyperliquid';

const [account] = await wallet.request({ method: 'eth_requestAccounts' });
const prepared = await prepareHyperliquidApprovals({
  account,
  chainId: Number(await wallet.request({ method: 'eth_chainId' })),
  apiWallet: { name: 'My app', validUntil: Date.now() + 30 * 86_400_000 },
});
const signatures: { fee?: string; apiWallet?: string } = {};
for (const { kind, typedData } of prepared.requests) {
  signatures[kind] = await wallet.request({
    method: 'eth_signTypedData_v4',
    params: [account, JSON.stringify(typedData)],
  });
}
const { options } = await prepared.submit(signatures);
// options is { applicationId, key, secret }, for addAccount.
```

`wallet` is any EIP-1193 provider. Connecting it and storing the key are the app's part.

- **The page holds the new key and can trade with the whole account until the key expires, but cannot withdraw.** Say
  so before the visitor signs, and that the app's own code can read the key. While an account is connected, the page
  also signs the server's trading requests for it without asking again.
- **The wallet may stay on any chain.** Pass the one it is on; nobody has to switch.
- `requests` holds only what isn't approved yet, so it can be empty. Leave out `apiWallet` to have only
  the fee approved, for somebody who has an API wallet already.
- `submit` sends nothing until every request is signed by `account`. It resolves once Hyperliquid shows
  that all of it works.
- The fee and the address it goes to are fixed. The visitor's text can read the rate from
  `typedData.message.maxFeeRate`.
- After `validUntil`, at most 180 days ahead, Hyperliquid refuses the key.
- `readHyperliquidApprovals(account)` says what is approved now, without a wallet. `feeApproved` means at least
  the fee that this client's orders carry.
- None of this loads the engine: that still comes with the first account.

If the visitor declines, that is the wallet's own error (`code` 4001), and nothing was sent. The two
functions fail with a `HyperliquidApprovalError`, whose `code` says why:

| `code`                | Meaning                                                                                     |
| --------------------- | ------------------------------------------------------------------------------------------- |
| `noDeposit`           | the account has no money at Hyperliquid yet, which refuses every approval until then        |
| `multisig`            | the account is a multisig at Hyperliquid, so one signature is not enough                    |
| `notAWallet`          | the address is an API wallet, a sub-account or a vault                                      |
| `nameTaken`           | another API wallet has this name; pass it as `apiWallet.replaces` to go on                  |
| `noFreeApiWallet`     | Hyperliquid allows this account no more; pass one of the error's `apiWallets` as `replaces` |
| `signatureMissing`    | not every request was signed; nothing was sent                                              |
| `unreadableSignature` | Hyperliquid can't read this signature, for example a smart wallet's; nothing was sent       |
| `wrongSigner`         | another account signed; nothing was sent                                                    |
| `refused`             | Hyperliquid said no, and the message has its words                                          |
| `unclear`             | it isn't known whether an approval arrived; call `submit` again with the same signatures    |
| `unreachable`         | Hyperliquid did not answer; nothing was sent                                                |

After `noDeposit`, `refused` or `noFreeApiWallet`, prepare again: a signature counts only once, so this client never
sends a refused one a second time.

How many API wallets with a name an account may have depends on how much it has traded, and only Hyperliquid knows. So
`noFreeApiWallet` comes from `submit`, after the visitor signed. **Tell them that a second signature follows**, and why:
the first one is used up. An approved fee stays approved, so it is only that one.

An API wallet whose time is over still counts until Hyperliquid drops it from its list, which can take about an hour.
In `apiWallets` it has `hasEnded: true` and comes first. Mark it so, for example "ended": replacing it costs nobody a
working key. To replace one is always the visitor's choice, this one too.

After `noFreeApiWallet` or `nameTaken`, show the names in the error's `apiWallets` and let the visitor choose the one to
replace, and pass that entry as `replaces`. If its key still works, that stops at once, and the new one takes over its
name. Ask first: another app or device may use it. `nameTaken` comes before any signature, or from `submit`, which reads
the names again right before it sends the API wallet: another device may have connected meanwhile. The fee goes first, so
the message says if that is approved already. This client never touches the API wallet without a name.

## Venues

Each venue is a separate import with its own WebAssembly engine, so your build contains only the
ones you import. This package has:

| Import                                    | `exchangeName` |
| ----------------------------------------- | -------------- |
| `@tealstreet/cosigned-client/hyperliquid` | `hyperliquid`  |

One `hyperliquid` account trades perpetuals and spot. To get the spot markets too, add
`enableSpotMarkets: true` to its `options`; there is no separate spot exchange.

The engine is fetched when the first account is added. A Content Security Policy needs
`'wasm-unsafe-eval'` in `script-src`, and in `connect-src` the exchange server,
`https://api.hyperliquid.xyz`, and for Flowstack sessions `wss://fsjnpy143pbz-tyo.tealstreet.io` and
`wss://fsjnpy143pbz-tyo.tealstreet.io:8443`. The page contacts nothing else. Hyperliquid also supplies
the time, once every 15 minutes, because orders and edits need an exact clock and a device's own can be
wrong.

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
