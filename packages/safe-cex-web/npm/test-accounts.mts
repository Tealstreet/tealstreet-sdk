// Checks what the packed client says of an account: whether its data is current, and whether its key
// is approved. Every connection is a stub:
//   node --import tsx test-accounts.mts
import assert from 'node:assert/strict';
import { ethers } from 'ethers';

import { actions, approvals, approvedAccount, openClient, server, venue } from './test-page.mjs';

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

// Removing it says so once.
account.dispose();
assert.equal(account.current, false);
account.dispose();
await settle();
assert.deepEqual(changes, [true, false, true, false, true, false]);
assert.deepEqual(actions, [], 'something was sent to the exchange');
clearTimeout(timer);
client.close();
console.log('An account says when its data is current, and a key that is not approved is refused');
process.exit(0);
