// The real Wasm engine against the scripted venue: signing, the wire it sends, a lost reply
// and cleanup. No network primitive is used. The key is the public official SDK test vector.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { prepareFetch } from '../hosts/wasm/js/managed-http.mjs';
import { loadEngine } from './engine.mjs';
import { fencedTransport } from './live-smoke.mjs';
import { liveSmokeProfile } from './live-smoke-venues.mjs';
import { CASES, MARKER, createEnginePort, createReads, runGridProof, scrubber } from './grid-proof-hyperliquid.mjs';
import { PROOF_USER, fakeHyperliquid } from './grid-proof-venue.mjs';

const KEY = '0x0123456789012345678901234567890123456789012345678901234567890123';
const ACCOUNT = '0x5e9ee1089755c3435139848e47e6635505d5a13a';
const { WasmEngine } = await loadEngine();
const profile = liveSmokeProfile('hyperliquid', 'testnet', {}, { credentials: { SIGNER_ADDRESS: PROOF_USER, PRIVATE_KEY: KEY, ACCOUNT_ADDRESS: ACCOUNT } });

function scripted(options) {
  const venue = fakeHyperliquid(options), writes = [];
  let sockets = 0;
  const request = async ({ url, body }) => {
    const { pathname } = new URL(url), payload = JSON.parse(body);
    if (pathname === '/exchange') writes.push(payload);
    return { status: 200, headers: '', body: new TextEncoder().encode(JSON.stringify(venue.answer(pathname, payload))) };
  };
  const transport = { now: () => Date.now(), setTimeout, clearTimeout, webSocketHeaders: false, request,
    prepareHttp: (prepared) => prepareFetch(prepared, async (url, init) => {
      const answer = await request({ url, body: init.body });
      return new Response(answer.body, { status: answer.status });
    }),
    connect(url, handlers) {
      sockets++;
      let open = true;
      const say = (channel, data) => setImmediate(() => { if (open) handlers.onMessage(JSON.stringify({ channel, data })); });
      setImmediate(() => { if (open) handlers.onOpen(); });
      return { close() { if (open) { open = false; sockets--; } }, send(text) {
        const message = JSON.parse(text);
        if (message.method === 'ping') return say('pong');
        if (message.method !== 'subscribe') return;
        say('subscriptionResponse', message);
        const { type, dex = '' } = message.subscription;
        if (type === 'allMids') say('allMids', { dex, mids: { [venue.market.coin]: String(venue.market.mark) } });
        if (type === 'clearinghouseState') say('clearinghouseState', { user: ACCOUNT, dex, clearinghouseState: venue.answer('/info', { type, dex }) });
        if (type === 'openOrders') say('openOrders', { user: ACCOUNT, dex, orders: venue.answer('/info', { type: 'frontendOpenOrders', dex }) });
        if (type === 'orderUpdates') {
          const told = new Map();
          const push = () => {
            if (!open) return;
            for (const update of venue.updates()) {
              const key = `${update.status}:${update.order.sz}`;
              if (told.get(update.order.oid) === key) continue;
              told.set(update.order.oid, key);
              say('orderUpdates', [update]);
            }
            setTimeout(push, 20);
          };
          push();
        }
        if (type === 'userFills') say('userFills', { user: ACCOUNT, isSnapshot: true, fills: [] });
      } };
    } };
  return { venue, writes, transport: fencedTransport(transport, profile), get sockets() { return sockets; } };
}
async function prove(options, cases) {
  const fake = scripted(options), rows = [];
  const reads = createReads({ request: (request) => fake.transport.request(request), origin: 'https://api.hyperliquid-testnet.xyz', user: ACCOUNT });
  const port = createEnginePort({ transport: fake.transport, options: profile.options, WasmEngine, timeoutMs: 15_000 });
  const scrub = scrubber(profile.secretValues);
  // Real timers drive the engine; the probe's own pauses are shortened.
  const result = await runGridProof({ port, reads, cases, attempts: 4, waitMs: 20_000, write: (row) => rows.push(scrub(JSON.stringify(row))),
    sleep: (ms) => new Promise((done) => { setTimeout(done, ms / 20); }) });
  assert.equal(result.reason, undefined, rows.slice(-6).join('\n'));
  assert.equal(result.cleaned, true);
  assert.equal(fake.venue.position, 0);
  assert.deepEqual(fake.venue.live(), []);
  assert.equal(fake.sockets, 0);
  for (const secret of [KEY.slice(2), ACCOUNT.slice(2)]) assert.ok(!rows.join('\n').toLowerCase().includes(secret));
  assert.ok(!rows.join('\n').includes('signature'));
  return { ...fake, result, rows, by: Object.fromEntries(result.checks.map((row) => [row.id, row])) };
}
const shown = (run, ids) => { for (const id of ids) assert.equal(run.by[id].status, 'shown', `${id}: ${run.by[id].answer}\n${run.rows.join('\n')}`); };

test('the engine finds each order by our ID, and never resends one whose reply was lost', async () => {
  const run = await prove({ fillLevels: false }, ['lookup']);
  shown(run, CASES.lookup);
  const ids = run.writes.filter(({ action }) => action.type === 'order').flatMap(({ action }) => action.orders.map((order) => order.c));
  assert.equal(new Set(ids).size, ids.length);
  assert.ok(ids.every((id) => id.startsWith(MARKER)));
  assert.equal(run.by['limit-found-dropped'].evidence[0].reply, 'unknown');
});

test('a level goes out post-only with its stop, and the stop inherits the marker', async () => {
  const run = await prove({ fillLevels: false }, ['waiting', 'ladder']);
  shown(run, ['cancel-unfilled', 'several-levels']);
  // The SDK lookup does not recognise `waitingForFill`. Until it does, this is a failure that
  // names the SDK, not the venue; the grid can still confirm the stop from its level's children.
  assert.equal(run.by['attached-waiting'].status, 'failed');
  assert.match(run.by['attached-waiting'].answer, /the venue finds it \(waitingForFill\), the SDK lookup does not/);
  assert.equal(run.by['attached-waiting'].evidence[0].listedUnderLevel, true);
  const grouped = run.writes.map(({ action }) => action).filter((action) => action.grouping === 'normalTpsl');
  assert.equal(grouped.length, 4);
  for (const { orders: [level, stop] } of grouped) {
    assert.deepEqual(level.t, { limit: { tif: 'Alo' } });
    assert.equal(stop.r, true);
    assert.equal(stop.s, level.s);
    assert.equal(stop.c.slice(0, 10), MARKER);
    assert.notEqual(stop.c, level.c);
  }
});

test('fills are watched with no engine socket open, then the live stop is cancelled', async () => {
  const run = await prove({}, ['fills']);
  shown(run, CASES.fills);
});

const thin = { bid: 1999, ask: 2000, askSize: 0.01, mark: 1999.5, fillLevels: false };
test('the forced cases reach their verdicts through the engine', async () => {
  shown(await prove(thin, ['partial-cancel']), CASES['partial-cancel']);
  shown(await prove(thin, ['stop-fires']), CASES['stop-fires']);
  shown(await prove({ bid: 1990, ask: 2010, mark: 2000, partial: false, lateMark: 1995 }, ['late-fill']), CASES['late-fill']);
});
