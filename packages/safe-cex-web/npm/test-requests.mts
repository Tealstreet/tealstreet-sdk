// Checks the order requests the packed client really sends, against recorded answers:
//   node --import tsx test-requests.mts
import assert from 'node:assert/strict';

import {
  actions,
  DEFAULT_BUILDER,
  hosts,
  limitBuy,
  openClient,
  restingOrder,
  trader,
  tunnel,
  VENUE,
} from './test-page.mjs';

const timer = setTimeout(() => {
  console.error('Timed out');
  process.exit(1);
}, 90_000);
const takeAction = (list: any[]) => {
  assert.equal(list.length, 1);
  return list.pop();
};

// Any other session: straight to the venue.
const routes: boolean[] = [];
const onOrderRoute = (open: boolean) => routes.push(open);
let client = openClient(() => 'token', { onOrderRoute });
for (const [exchangeName, why] of [
  ['hyperliquidspot', /enableSpotMarkets: true/],
  ['bybit', /does not offer bybit/],
] as const) {
  const refused = client.addAccount({ accountName: 'Other', exchangeName, options: { key: '', secret: '' } });
  await assert.rejects(refused, { message: why, outcome: 'notSent' });
}
const choices = {
  plain: {},
  exempt: { builderFeeExempt: true },
  builder: { hyperliquidBuilder: { address: `0x${'2'.repeat(40)}`, feeTenthsBps: 1 } },
};
for (const [name, choice] of Object.entries(choices)) {
  await (await trader(client, name, choice)).placeOrder(limitBuy);
  const action = takeAction(actions);
  assert.equal(action.type, 'order');
  assert.equal(action.orders[0].b, true);
  assert.deepEqual(action.builder, DEFAULT_BUILDER, `${name} changed the builder`);
}
assert.deepEqual(tunnel.tokens, [], 'the page opened the tunnel for another session');
assert.equal(client.orderRouteOpen, undefined);
assert.deepEqual(routes, []);
client.close();

// A Flowstack session: every order request goes through the tunnel, and nothing else does.
let issued = 0;
const flowstackToken = () => {
  const exp = Math.floor(Date.now() / 1000) + 3600 + ++issued;
  const part = (value: object) => Buffer.from(JSON.stringify(value)).toString('base64url');
  return `${part({ alg: 'RS256' })}.${part({ iss: 'https://api.flowstack.build', exp })}.signature`;
};
client = openClient(flowstackToken, { onOrderRoute });
const exchange = await trader(client, 'Flowstack');
const outcome = (sent: Promise<unknown>) =>
  sent.then(
    () => 'accepted',
    (error) => error.outcome,
  );
const sentAction = () => {
  const { url, action } = takeAction(tunnel.requests);
  assert.equal(url, `${VENUE}/exchange`);
  assert.deepEqual(actions, [], 'an order went straight to the venue');
  return action;
};

await exchange.placeOrder(limitBuy);
const placed = sentAction();
assert.equal(placed.type, 'order');
assert.deepEqual(placed.builder, DEFAULT_BUILDER);
await exchange.updateOrder({ order: restingOrder, update: { price: 49_000 } });
assert.match(sentAction().type, /modify/i);
await exchange.cancelOrders([restingOrder]);
assert.match(sentAction().type, /cancel/);
assert.equal(tunnel.tokens.length, 1);
assert.equal(client.orderRouteOpen, true);

// Asked to renew, it signs in again with a new token on the same socket, before any order needs it.
const { socket } = tunnel;
socket!.receive({ type: 'rpc.auth', error: 'ExpiredSignature' });
await new Promise((resolve) => setTimeout(resolve, 50));
assert.equal(new Set(tunnel.tokens).size, 2, 'the renewal waited for an order');
assert.deepEqual(tunnel.requests, []);
assert.deepEqual(routes, [true], 'the renewal changed what the page is told');
await exchange.placeOrder({ ...limitBuy, price: 50_001 });
sentAction();
assert.equal(tunnel.socket, socket);
assert.equal(new Set(tunnel.tokens).size, 2);

// Closed for its token, it connects again with a new one.
socket!.close(1008);
await exchange.placeOrder({ ...limitBuy, price: 50_002 });
sentAction();
assert.notEqual(tunnel.socket, socket);
assert.equal(new Set(tunnel.tokens).size, 3);

// Refused by the tunnel, it fails and is not sent again.
tunnel.handle = (to, nonce) =>
  tunnel.reply(to, nonce, { status: 403, headers: {}, data_raw: '{"code":"TT_BROKER_MISMATCH"}' });
assert.notEqual(await outcome(exchange.placeOrder({ ...limitBuy, price: 50_003 })), 'accepted');
sentAction();

// Cut off after it was sent, an order may exist: unknown, and never sent again.
const second = await trader(client, 'Cut off');
tunnel.handle = (to) => to.close(1008);
assert.equal(await outcome(second.placeOrder(limitBuy)), 'unknown');
await new Promise((resolve) => setTimeout(resolve, 5000));
sentAction();

// Out of reach, it fails unsent, and no order goes round the tunnel.
tunnel.handle = undefined;
const [third, fourth] = await Promise.all(['Early', 'Late'].map((name) => trader(client, name)));
// The connection cut off above comes back after a random delay, and has sent nothing until the next order.
while (tunnel.open.size === 0) await new Promise((resolve) => setTimeout(resolve, 100));
assert.equal(tunnel.open.size, 1, 'the accounts do not share one connection');
tunnel.unreachable = true;
for (const connection of tunnel.open) connection.close(1006);
const early = outcome(third.placeOrder(limitBuy));
while (tunnel.failed.length < 4) await new Promise((resolve) => setTimeout(resolve, 100));
assert.deepEqual(tunnel.failed, ['8443', '8443', '', '']);
assert.equal(client.orderRouteOpen, false);
// Known to be out of reach by now, the tunnel is still the only way out.
assert.deepEqual(await Promise.all([early, outcome(fourth.placeOrder(limitBuy))]), ['notSent', 'notSent']);
assert.deepEqual(tunnel.requests, []);
assert.deepEqual(actions, []);

assert.deepEqual([...hosts], [VENUE]);
clearTimeout(timer);
client.close();
console.log('Every order carries the default builder and fee, and a Flowstack session orders only through the tunnel');
process.exit(0);
