// Checks that the packed client changes to a new connection before its access token runs out, and that
// nothing using it notices. Every connection is a stub:
//   node --import tsx test-renewal.mts
import assert from 'node:assert/strict';

import { actions, approvedAccount, limitBuy, openClient, server } from './test-page.mjs';

const timer = setTimeout(() => {
  console.error('Timed out');
  process.exit(1);
}, 60_000);
const settle = () => new Promise((resolve) => setTimeout(resolve, 50));
const LIFE_MS = 24_000;
const jwt = (lifeMs: number) => `h.${btoa(JSON.stringify({ exp: (Date.now() + lifeMs) / 1000 }))}.s`;
const tokens = [jwt(LIFE_MS)];
const connections: boolean[] = [];
const changes: boolean[] = [];

const client = openClient(() => tokens.at(-1)!, { onConnection: (up: boolean) => connections.push(up) });
const { exchange, ready } = await client.addAccount({
  accountName: 'Main',
  exchangeName: 'hyperliquid',
  options: approvedAccount(),
  onCurrent: (now: boolean) => changes.push(now),
});
await ready;
const { socket: old } = server.inits.at(-1)!;
old.receive({ t: 'session', d: { resumeId: 'r1', resumeProof: 'p1' } });

// The server takes its time with the snapshot, so a command can fall into the change.
server.answers = false;
tokens.push(jwt(10 * 60_000));
while (server.inits.at(-1)!.socket === old) await settle();
const { socket: fresh } = server.inits.at(-1)!;
const { searchParams } = new URL(fresh.url);
assert.deepEqual([searchParams.get('proxyToken'), searchParams.get('resume')], [tokens[1], 'r1']);
const sentOn = (socket: object) => server.frames.filter((frame) => frame.socket === socket);
assert.deepEqual(sentOn(fresh)[0], { socket: fresh, t: 'resume', d: { resumeProof: 'p1' } });
assert.equal(old.readyState, 1, 'the old connection was closed before the new one served');

exchange.emitter.emit('chaser:start', { symbol: 'BTC-PERP', side: 'buy' });
await exchange.placeOrder(limitBuy);
assert.equal(actions.length, 1, 'an order waited for the change, or was sent twice');
fresh.receive({ t: 'session', d: { resumeId: 'r2', resumeProof: 'p2' } });
server.frame(server.loaded, { snapshot: true });
while (old.readyState === 1) await settle();
await settle();
const started = server.frames.filter(({ d }) => d.op === 'chaser:start');
assert.deepEqual(
  started.map(({ socket }) => socket === fresh),
  [true],
  'the chaser was not started exactly once, on the new connection',
);
assert.deepEqual([connections, changes], [[true], [true]], 'the change was seen as a drop');
assert.equal(server.inits.length, 2);

clearTimeout(timer);
client.close();
console.log('The client changes to a new connection before its token runs out, and nothing using it notices');
process.exit(0);
