import { test } from 'node:test';
import assert from 'node:assert/strict';
import { CASES, CHECKS, MARKER, MAX_ORDER_NOTIONAL, createReads, flattenOrders, mintCloid, priceDecimals, priceDown, priceUp, proofArgs, quietBids,
  readStatus, report, runGridProof, scrubber, sizeFor, tapWrites, thinAsk, tickOf, wideSpread } from './grid-proof-hyperliquid.mjs';
import { PROOF_USER, fakeHyperliquid } from './grid-proof-venue.mjs';

/** Runs the cases with a virtual clock and a port that speaks the venue's wire directly. */
async function prove(options, { cases, signal, attempts = 3, onPlace } = {}) {
  const venue = fakeHyperliquid(options), rows = [];
  let clock = 0, connected = false, dropped = false, held = false;
  const sent = new Map(), connectedAtFill = [];
  const reads = createReads({ origin: 'https://venue.invalid', user: PROOF_USER, sleep: async () => {},
    request: async ({ url, body }) => ({ status: 200, body: JSON.stringify(venue.answer(new URL(url).pathname, JSON.parse(body))) }) });
  const kinds = { market: (o) => ({ limit: { tif: 'Ioc' } }), limit: (o) => ({ limit: { tif: o.timeInForce === 'PostOnly' ? 'Alo' : 'Gtc' } }),
    stop_market: (o) => ({ trigger: { isMarket: true, triggerPx: String(o.price), tpsl: 'sl' } }) };
  const port = {
    sent, dropNext() { dropped = true; }, get connected() { return connected; },
    async start() { connected = true; }, async stop() { connected = held = false; },
    async place(order) {
      assert.ok(connected);
      // The engine's own rule after a lost reply: nothing new until it reads the account afresh.
      if (held) throw Object.assign(new Error('An earlier order has not been confirmed'), { outcome: 'notSent' });
      onPlace?.(order);
      const buy = order.side === 'buy', price = order.type === 'market' ? venue.market.mark * (buy ? 1.05 : 0.95) : order.price;
      const wires = [{ a: 0, b: buy, p: String(price), s: String(order.amount), r: Boolean(order.reduceOnly), t: kinds[order.type](order), c: order.clientOrderId }];
      if (order.stopLoss) wires.push({ a: 0, b: !buy, p: String(price), s: String(order.amount), r: true,
        t: { trigger: { isMarket: true, triggerPx: String(order.stopLoss), tpsl: 'sl' } }, c: mintCloid() });
      for (const wire of wires) sent.set(wire.c, { cloid: wire.c, sends: 1, parent: wire === wires[0] ? undefined : wires[0].c });
      const { statuses } = venue.answer('/exchange', { action: { type: 'order', orders: wires, grouping: wires.length > 1 ? 'normalTpsl' : 'na' } }).response.data;
      if (dropped) { dropped = false; held = true; throw Object.assign(new Error('lost'), { outcome: 'unknown' }); }
      if (statuses[0].error) throw Object.assign(new Error(statuses[0].error), { outcome: 'rejected' });
    },
    async cancel(orders) { venue.answer('/exchange', { action: { type: 'cancel', cancels: orders.map(({ oid }) => ({ o: oid })) } }); },
    async lookup(coin, cloid) { const row = await reads.status(cloid); return row.found ? { found: true, order: { status: row.state } } : { found: false }; },
  };
  const result = await runGridProof({ port, reads, cases, attempts, signal, write: (row) => { rows.push(row);
    if (row.id === 'stop-after-full' || row.id === 'stop-after-partial') connectedAtFill.push(row.evidence.connected); },
  now: () => clock, sleep: async (ms) => { clock += ms; } });
  const by = Object.fromEntries(result.checks.map((row) => [row.id, row]));
  return { venue, rows, result, by, connectedAtFill };
}
const clean = ({ venue, result }) => {
  assert.equal(result.cleaned, true);
  assert.equal(venue.position, 0);
  assert.deepEqual(venue.live(), []);
};

test('every contract check belongs to exactly one case', () => {
  assert.deepEqual(Object.values(CASES).flat().sort(), Object.keys(CHECKS).sort());
});

test('prices follow five significant figures and the decimal limit', () => {
  assert.equal(priceDecimals(2000, 4), 1);
  assert.equal(priceDecimals(100000, 5), 0);
  assert.equal(priceDecimals(0.022485, 0), 6);
  assert.equal(tickOf(0.15166, 0), 0.00001);
  assert.equal(priceDown(2000.19, 4), 2000.1);
  assert.equal(priceUp(2000.11, 4), 2000.2);
  // An exact tick stays put although 0.15161 / 0.00001 is not whole in binary.
  for (const price of [0.15161, 0.022485, 1472.7, 66001]) for (const round of [priceDown, priceUp]) assert.equal(round(price, 0), price);
  assert.throws(() => priceDecimals(0, 4), /invalid-price/);
});

test('sizes round up to the lot and cover the notional', () => {
  assert.equal(sizeFor(12, 2000, 4), 0.006);
  const size = sizeFor(12, 1472.7, 4);
  assert.ok(size * 1472.7 >= 12 && (size - 0.0001) * 1472.7 < 12);
});

test('market choice needs a small best ask, and a stop that is not yet past', () => {
  const row = { coin: 'A', szDecimals: 0, mark: 0.156812, volume: 1, bid: { price: 0.15695, size: 158 }, ask: { price: 0.15718, size: 101 } };
  assert.equal(thinAsk([row], { stopBelowAsk: true }).coin, 'A');
  assert.equal(thinAsk([{ ...row, mark: 0.1572 }], { stopBelowAsk: true }), undefined);
  assert.equal(thinAsk([{ ...row, ask: { price: 0.15718, size: 5000 } }]), undefined);
  const wide = wideSpread([{ ...row, mark: 0.157 }]);
  assert.ok(wide.stop < 0.157 && wide.stop < wide.level && wide.level < row.ask.price && wide.level > row.bid.price);
  assert.equal(wideSpread([{ ...row, bid: { price: 0.15717, size: 1 } }]), undefined);
});

test('a quiet market leaves room for a level alone at the best bid', () => {
  const row = { coin: 'A', szDecimals: 0, volume: 2, bid: { price: 0.15695, size: 1 }, ask: { price: 0.15718, size: 1 } };
  const picked = quietBids([row, { ...row, coin: 'B', volume: 1 }, { ...row, coin: 'C', ask: { price: 0.15696, size: 1 } }]);
  assert.deepEqual(picked.map(({ coin, level }) => [coin, level]), [['B', 0.15696], ['A', 0.15696]]);
});

test('a venue answer is read without inventing an order', () => {
  assert.deepEqual(readStatus({ status: 'unknownOid' }), { found: false, state: 'unknownOid' });
  assert.equal(readStatus(undefined).found, false);
  const row = { oid: 1, cloid: null, origSz: '2', sz: '0.5', reduceOnly: false, isTrigger: false, triggerPx: '0', children: [{ cloid: 'c' }] };
  const read = readStatus({ status: 'order', order: { order: row, status: 'open' } });
  assert.equal(read.filled, 1.5);
  assert.deepEqual(read.children, ['c']);
  assert.equal(read.cloid, undefined);
});

test('a child listed twice counts once and keeps its own row', () => {
  const child = { oid: 2, cloid: 'c', coin: 'ETH', isTrigger: true, reduceOnly: true };
  const parent = { oid: 1, cloid: 'p', coin: 'ETH', children: [child] };
  assert.equal(flattenOrders([parent, child]).length, 2);
  assert.deepEqual(flattenOrders([parent]).map((row) => row.parent), [undefined, 'p']);
});

test('the CLI trades only when told to, and only on a named network', () => {
  assert.equal(proofArgs(['--mainnet']).live, false);
  assert.equal(proofArgs(['--mainnet', '--live']).live, true);
  for (const args of [[], ['--live'], ['--mainnet', '--testnet'], ['--mainnet', '--case', 'nope'], ['--mainnet', '--case', 'lookup', '--case', 'lookup'],
    ['--mainnet', '--attempts', '0'], ['--mainnet', '--wait-seconds', '5'], ['--mainnet', '--max-notional', '500']]) assert.throws(() => proofArgs(args));
});

test('written evidence carries no key and no address, with or without 0x', () => {
  const scrub = scrubber(['0xAbCdEf123456', undefined]);
  assert.equal(scrub('{"user":"0xabcdef123456","raw":"ABCDEF123456"}'), '{"user":"[redacted]","raw":"[redacted]"}');
});

test('client IDs carry the marker and never repeat', () => {
  const ids = Array.from({ length: 50 }, mintCloid);
  assert.ok(ids.every((id) => /^0x74736764[0-9a-f]{24}$/.test(id) && id.startsWith(MARKER)));
  assert.equal(new Set(ids).size, 50);
});

test('the write tap loses exactly one reply, after the venue answered', async () => {
  let answered = 0;
  const body = (c) => JSON.stringify({ action: { type: 'order', grouping: 'normalTpsl', orders: [
    { a: 0, b: true, p: '1', s: '1', r: false, t: { limit: { tif: 'Alo' } }, c }, { a: 0, b: false, p: '1', s: '1', r: true, t: { trigger: { triggerPx: '0.9' } }, c: `${c}-stop` }] },
  signature: { r: 'secret-signature' }, nonce: 1 });
  const tap = tapWrites({ request: async () => { answered++; return { status: 200, body: (async function* () { yield new TextEncoder().encode('{}'); })() }; } });
  const url = 'https://venue.invalid/exchange';
  tap.dropNext();
  await tap.transport.request({ url: 'https://venue.invalid/info', body: '{}' });
  await assert.rejects(tap.transport.request({ url, body: body('a') }), /dropped/);
  assert.equal((await tap.transport.request({ url, body: body('b') })).status, 200);
  assert.equal(answered, 3);
  assert.equal(tap.sent.get('a-stop').parent, 'a');
  assert.equal(tap.sent.get('a').sends, 1);
  assert.ok(!JSON.stringify([...tap.sent.values()]).includes('secret-signature'));
});

test('lookups, waiting stops and a ladder are shown and leave nothing behind', async () => {
  const run = await prove({ fillLevels: false }, { cases: ['lookup', 'waiting', 'ladder'] });
  for (const id of [...CASES.lookup, ...CASES.waiting, 'several-levels']) assert.equal(run.by[id].status, 'shown', `${id}: ${run.by[id].answer}`);
  assert.equal(run.by['order-limit-count'].status, 'unproven');
  assert.equal(run.result.complete, false);
  assert.equal(run.by['limit-found-dropped'].evidence[0].reply, 'unknown');
  assert.equal(run.by['limit-found-dropped'].evidence[0].sends, 1);
  clean(run);
});

test('fills are watched with no client connected, through a partial and a full fill', async () => {
  const run = await prove({}, { cases: ['fills'], attempts: 6 });
  for (const id of CASES.fills) assert.equal(run.by[id].status, 'shown', `${id}: ${run.by[id].answer}`);
  assert.ok(run.connectedAtFill.length >= 2 && run.connectedAtFill.every((value) => value === false));
  clean(run);
});

test('a level that never fills leaves its checks unproven, not passed', async () => {
  const run = await prove({ fillLevels: false }, { cases: ['fills'] });
  for (const id of CASES.fills) assert.equal(run.by[id].status, 'unproven');
  assert.equal(run.result.complete, false);
  clean(run);
});

test('a full fill without a partial leaves only the partial check unproven', async () => {
  const run = await prove({ partial: false }, { cases: ['fills'], attempts: 6 });
  assert.equal(run.by['stop-after-partial'].status, 'unproven');
  assert.equal(run.by['stop-after-full'].status, 'shown');
  clean(run);
});

test('a stop that never goes live is a failure', async () => {
  const run = await prove({ dropStops: true }, { cases: ['fills'] });
  assert.equal(run.by['stop-after-full'].status, 'failed');
  clean(run);
});

test('a waiting stop the venue will not find, or leaves behind, is a failure', async () => {
  const hidden = await prove({ fillLevels: false, waitingHasCloid: false }, { cases: ['waiting'] });
  assert.equal(hidden.by['attached-waiting'].status, 'failed');
  const orphan = await prove({ fillLevels: false, orphanStops: true }, { cases: ['waiting'] });
  assert.equal(orphan.by['cancel-unfilled'].status, 'failed');
  // No open-order list shows the orphan; cleanup finds it by its ID.
  clean(orphan);
});

const thin = { bid: 1999, ask: 2000, askSize: 0.01, mark: 1999.5 };
test('a cancelled partial reports either fate of its stop', async () => {
  const gone = await prove(thin, { cases: ['partial-cancel'] });
  assert.equal(gone.by['cancel-partial'].status, 'shown');
  assert.match(gone.by['cancel-partial'].answer, /removed.*unprotected/);
  clean(gone);
  const stays = await prove({ ...thin, cancelKeepsStop: true }, { cases: ['partial-cancel'] });
  assert.match(stays.by['cancel-partial'].answer, /stays/);
  clean(stays);
});

test('a fired stop reports either fate of the remainder', async () => {
  const rests = await prove({ ...thin, fillLevels: false }, { cases: ['stop-fires'] });
  assert.match(rests.by['remainder-when-stop-fires'].answer, /keeps resting with no stop/);
  clean(rests);
  const ends = await prove({ ...thin, fillLevels: false, remainderSurvives: false }, { cases: ['stop-fires'] });
  assert.match(ends.by['remainder-when-stop-fires'].answer, /ends the remainder/);
  clean(ends);
});

test('no thin market leaves the forced cases unproven', async () => {
  const run = await prove({}, { cases: ['partial-cancel', 'stop-fires'] });
  assert.equal(run.by['cancel-partial'].status, 'unproven');
  assert.equal(run.by['remainder-when-stop-fires'].status, 'unproven');
});

test('a late fill counts only once mark has passed the stop of an untouched level', async () => {
  const wide = { bid: 1990, ask: 2010, mark: 2000, partial: false };
  const never = await prove(wide, { cases: ['late-fill'] });
  assert.equal(never.by['late-fill-stop'].status, 'unproven');
  clean(never);
  const fires = await prove({ ...wide, lateMark: 1995 }, { cases: ['late-fill'] });
  assert.equal(fires.by['late-fill-stop'].status, 'shown');
  assert.match(fires.by['late-fill-stop'].answer, /fires, \d+ ms after the fill/);
  clean(fires);
  const silent = await prove({ ...wide, lateMark: 1995, stopFires: false }, { cases: ['late-fill'] });
  assert.equal(silent.by['late-fill-stop'].status, 'failed');
  clean(silent);
});

test('an order above the cap is refused before it is sent', async () => {
  // A lot worth more than the cap: the smallest order would exceed it.
  const run = await prove({ bid: 200000, ask: 200001, mark: 200000, szDecimals: 3, fillLevels: false }, { cases: ['waiting'] });
  assert.equal(run.venue.orders.size, 0);
  assert.match(run.by['attached-waiting'].answer, /order-cap-exceeded/);
  assert.ok(MAX_ORDER_NOTIONAL <= 100);
});

test('an account in use is refused before any write', async () => {
  const venueOptions = { fillLevels: false };
  const busy = fakeHyperliquid(venueOptions);
  busy.answer('/exchange', { action: { type: 'order', grouping: 'na', orders: [{ a: 0, b: true, p: '1000', s: '1', r: false, t: { limit: { tif: 'Gtc' } }, c: '0x01' }] } });
  const reads = createReads({ origin: 'https://venue.invalid', user: PROOF_USER,
    request: async ({ url, body }) => ({ status: 200, body: JSON.stringify(busy.answer(new URL(url).pathname, JSON.parse(body))) }) });
  const port = { sent: new Map(), start: () => assert.fail('connected'), place: () => assert.fail('placed'), async stop() {} };
  const result = await runGridProof({ port, reads, cases: ['lookup'] });
  assert.equal(result.reason, 'account-not-empty');
  assert.equal(result.cleaned, true);
  assert.equal(busy.live().length, 1);
});

test('an interrupt still closes the position and cancels our orders', async () => {
  const controller = new AbortController();
  let placed = 0;
  const run = await prove({ fillLevels: false }, { cases: ['ladder'], signal: controller.signal, onPlace: () => { if (++placed === 3) controller.abort(); } });
  assert.equal(run.result.reason, 'interrupted');
  clean(run);
});

test('the report never reads as a pass when cleanup is incomplete', () => {
  const text = report({ checks: [{ requirement: 'a|b', status: 'unproven', answer: 'x' }], cleaned: false, reason: 'cleanup-incomplete' });
  assert.match(text, /INCOMPLETE/);
  assert.match(text, /a\\\|b \| unproven/);
});
