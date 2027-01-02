// Checks what the packed client says of an account: whether its data is current, and whether its key
// is approved. Every connection is a stub:
//   node --import tsx test-accounts.mts
import assert from 'node:assert/strict';
import { ethers } from 'ethers';

import {
  actions,
  approvals,
  approvedAccount,
  limitBuy,
  openClient,
  restingOrder,
  server,
  ticker,
  venue,
} from './test-page.mjs';

const timer = setTimeout(() => {
  console.error('Timed out');
  process.exit(1);
}, 60_000);
const settle = () => new Promise((resolve) => setTimeout(resolve, 50));
const COMPLETE = server.loaded;

const client = openClient(() => 'token');
const changes: boolean[] = [];
const add = (options: object, accountName = 'Main') =>
  client.addAccount({
    accountName,
    exchangeName: 'hyperliquid',
    options,
    onCurrent: (now: boolean) => changes.push(now),
  });

// A key that is not approved for the account is refused before the server hears of it.
const { applicationId, key, secret } = approvedAccount();
const own = ethers.Wallet.createRandom();
const stranger = ethers.Wallet.createRandom();
const other = approvedAccount();
for (const [options, message] of [
  [{ applicationId, key, secret: stranger.privateKey }, `belongs to ${stranger.address}, which is not an API wallet`],
  [{ applicationId, key, secret: other.secret }, `belongs to ${other.key}, an API wallet approved for `],
  [
    { applicationId: own.address, key: own.address, secret: own.privateKey },
    `${own.address}, the account's own wallet`,
  ],
] as const)
  await assert.rejects(add(options), (error: Error) => error.message.includes(message));
// With `vault`, that is the account orders act for: another wallet's sub-account is refused, though the
// key is approved for `applicationId`.
const vault = ethers.Wallet.createRandom().address;
const { userRole } = venue;
const vaultOf = (master: string) => {
  venue.userRole = (user) => (user === vault ? { role: 'subAccount', data: { master } } : userRole(user));
};
vaultOf(own.address);
await assert.rejects(add({ applicationId, key, secret, vault }), (error: Error) =>
  error.message.endsWith(`, not for ${vault}`),
);
assert.equal(server.inits.length, 0);
vaultOf(applicationId);
const sub = await add({ applicationId, key, secret, vault }, 'Sub');
assert.equal(sub.keyUnchecked, undefined);
sub.dispose();

// If Hyperliquid can't be asked, the account is added and says so.
venue.userRole = () => {
  throw new Error('Failed to fetch');
};
const unchecked = await add({ applicationId, key, secret }, 'Unchecked');
assert.match(unchecked.keyUnchecked, /^Could not check that the signing key 0x\w{40} is approved for 0x\w{40}: Failed/);
await unchecked.ready;
unchecked.dispose();
venue.userRole = userRole;
assert(approvals.has(key.toLowerCase()));
changes.length = 0;

// The data is current once positions and orders were both read.
server.loaded = { ...COMPLETE, positionsComplete: false };
const account = await add({ applicationId, key, secret });
assert.equal(account.keyUnchecked, undefined);
await account.ready;
assert.equal(account.current, false);
server.frame(COMPLETE);
await settle();
assert.equal(account.current, true);

// A drop makes it stale at once. The old rows stay, still marked complete, and prove nothing.
server.answers = false;
const { socket } = server.inits.at(-1)!;
socket.close(1006);
await settle();
assert.deepEqual(changes, [true, false]);
while (server.inits.at(-1)!.socket === socket) await settle();
await settle();
const { store } = account.exchange;
assert.deepEqual([store.orders.length, store.loaded.positionsComplete, account.current], [1, true, false]);

// Reading only one of the two again is not enough, in either order.
for (const [part, whole] of [
  [{ ...COMPLETE, positionsComplete: false }, false],
  [{ ...COMPLETE, ordersStale: true }, false],
  [{ ...COMPLETE, orders: false }, false],
  [COMPLETE, true],
] as const) {
  server.frame(part, { snapshot: part !== COMPLETE });
  await settle();
  assert.equal(account.current, whole, JSON.stringify(part));
}

// A missed frame makes it stale until the next snapshot.
server.frame(COMPLETE, { skip: 1 });
await settle();
assert.equal(account.current, false);
server.frame(COMPLETE, { snapshot: true });
await settle();
assert.equal(account.current, true);
assert.deepEqual(changes, [true, false, true, false, true]);

// The phone sleeps for a minute while the price falls: the connection still looks open. A market order
// must not be made from the old price, while a cancel and a limit with its own price go out.
assert.deepEqual(actions, []);
const { exchange } = account;
const sent = (): any => actions.pop();
const hasSent = () => actions.length > 0;
const marketBuy = { ...limitBuy, type: 'market', price: undefined };
const { socket: silent } = server.inits.at(-1)!;
server.answers = false;
// Both `Date.now()` and `new Date()` move, as they do when a device wakes.
const RealDate = Date;
let sleptFor = 0;
globalThis.Date = class extends RealDate {
  constructor(...at: any[]) {
    super(...((at.length ? at : [RealDate.now() + sleptFor]) as [number]));
  }
  static now = () => RealDate.now() + sleptFor;
} as DateConstructor;
// One was on its way through the engine when the phone fell asleep.
const caught = exchange.placeOrder(marketBuy);
sleptFor = 60_000;
await assert.rejects(caught, { outcome: 'notSent' });
await assert.rejects(exchange.placeOrder(marketBuy), { message: /may be old/, outcome: 'notSent' });
assert.deepEqual(actions, []);
await exchange.cancelOrders([restingOrder]);
assert.match(sent().type, /cancel/);
await exchange.placeOrder(limitBuy);
assert.equal(sent().orders[0].p, '50000');
assert.equal(account.current, false);
while (server.inits.at(-1)!.socket === silent) await settle();
await assert.rejects(exchange.placeOrder(marketBuy), { outcome: 'notSent' });
Object.assign(ticker, { bid: 40_000, ask: 40_001, last: 40_000, mark: 40_000, index: 40_000 });
server.frame(COMPLETE, { snapshot: true });
await settle();
assert.equal(account.current, true);
await exchange.placeOrder(marketBuy);
assert.equal(actions.length, 1);
assert(Number(sent().orders[0].p) <= 42_001, 'a market order used the price from before the sleep');
assert.deepEqual(changes.splice(-2), [false, true]);

// An answer that comes back after a sleep counts: only an order nobody answered is unknown.
server.answers = true;
server.loaded = COMPLETE;
for (const [what, send] of [
  ['a market order', () => exchange.placeOrder(marketBuy)],
  ['an edit', () => exchange.updateOrder({ order: restingOrder, update: { price: 39_000 } })],
  ['a cancel', () => exchange.cancelOrders([restingOrder])],
] as const) {
  while (!account.current) await settle();
  let answer = () => {};
  venue.answers = new Promise((resolve) => (answer = resolve));
  const registered: number = server.inits.length;
  const result = send();
  while (!hasSent()) await settle();
  sleptFor += 60_000;
  // The page has noticed the sleep, and has a new connection, by the time the answer is read.
  server.inits.at(-1)!.socket.receive({ t: 'echo', d: { id: 1 } });
  while (server.inits.length === registered) await settle();
  answer();
  await assert.doesNotReject(result, `${what} that was answered`);
  sent();
  assert.equal(hasSent(), false, `${what} was sent twice`);
}
while (!account.current) await settle();
venue.answers = undefined;
changes.splice(5);

// A lookup the server never answers fails with its connection, and does not read as a missing order.
const asked = () => server.frames.filter(({ t, d }) => t === 'msg' && d.data?.method === 'findOrderByClientOrderId');
const lookup = exchange.findOrderByClientOrderId('BTC-PERP', '0x00000000000000000000000000000001');
while (!asked().length) await settle();
const cut = server.inits.at(-1)!.socket;
cut.close(1006);
await assert.rejects(
  lookup,
  (error: any) =>
    error.code === 'CONNECTION_LOST' && error.message.includes('does not mean that the order was not found'),
);
while (server.inits.at(-1)!.socket === cut || !account.current) await settle();
assert.equal(asked().length, 1, 'the lookup was sent again');
changes.splice(-2);

// Removing it says so once.
account.dispose();
assert.equal(account.current, false);
account.dispose();
await settle();
assert.deepEqual(changes, [true, false, true, false, true, false]);
assert.deepEqual(actions, [], 'something was sent to the exchange');
clearTimeout(timer);
client.close();
console.log(
  'An account says when its data is current, trades on nothing old after a sleep, and a key that is not approved is refused',
);
process.exit(0);
