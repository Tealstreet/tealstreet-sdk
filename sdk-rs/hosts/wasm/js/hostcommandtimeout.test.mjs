import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { CommandTimeoutError, DEFAULT_COMMAND_TIMEOUT_MS, EngineHost, commandWaitMs, commandTimeoutEvidenceFromError, commandTimeoutEvidenceOf } from './host.mjs';

// What a timed command reached when the host's caller deadline fired (TEALSTREET-NEXT-ES4).
// The evidence is diagnostic only: the outcome stays exactly what it was. Managed requests
// are owned by the command the engine names (httpCommandOwner), never the running one.
const tick = async () => { for (let i = 0; i < 30; i++) await Promise.resolve(); };
const token = (id, n = 1) => `p2:1:${id}:18446744073709551615:${n}`;
const permit = (id) => `r2:1:${id}:18446744073709551615:1:1`;
const packet = (id) => ({ request: id, method: 'POST', url: `https://venue.test/orders?id=${id}`, headers: [], timeoutMs: 1000, body: '{"secret":1}' });
const prepare = (id, n = 1) => ({ op: 'managedHttp', phase: 'prepare', preparation: token(id, n), intent: 'primary', packet: packet(id) });
const legacy = (id) => ({ op: 'http', request: id, method: 'POST', url: `https://venue.test/legacy?id=${id}`, headers: [], body: '' });
const requestOf = (preparation) => Number(preparation.split(':')[2]);
const NONE = { stage: 'accepted', ownedSent: false, unattributedSend: false, socketSend: false };
const UNKNOWN = 'This action timed out after 1000 ms. This action wasn’t confirmed. Check your open orders before trying again.';

// Like the engine, a request belongs to the command that first prepared it, through any re-preparation.
function rig({ onCommand = () => [], prepareHttp, owners = true } = {}) {
  const timers = new Map();
  const owner = new Map();
  let now = 0, next = 0, ownerQueries = 0;
  const engine = {
    command: (json) => {
      const id = JSON.parse(json).command;
      const actions = onCommand(id);
      for (const action of actions) if (action.phase === 'prepare' && !owner.has(action.packet.request)) owner.set(action.packet.request, id);
      return JSON.stringify(actions);
    },
    ...(owners ? { httpCommandOwner: (request) => { ownerQueries++; return owner.get(request); } } : {}),
    httpPreparationPending: () => true,
    httpPrepared: (value) => JSON.stringify([{ op: 'managedHttp', phase: 'bind', preparation: value, permit: permit(requestOf(value)), packet: packet(requestOf(value)) }]),
    httpPreparationFailed: () => '',
    httpClaim: () => JSON.stringify({ status: 'released' }),
    prepareDispatch: () => '',
    httpStart: () => '', httpChunk: () => '', httpEnd: () => '', httpFailed: () => '',
    wsOpen: () => '', wsClose: () => '', wsMessage: () => '',
  };
  const transport = {
    now: () => now,
    setTimeout(fn, ms) { const id = ++next; timers.set(id, { fn, at: now + ms }); return id; },
    clearTimeout(id) { timers.delete(id); },
    request: () => new Promise(() => {}),
    connect: () => ({ send() {}, close() {} }),
    ...(prepareHttp ? { prepareHttp } : {}),
  };
  const host = new EngineHost(engine, transport, {}, { commandTimeoutMs: 1000 });
  const advance = (ms) => {
    now += ms;
    for (;;) {
      const due = [...timers].find(([, timer]) => timer.at <= now);
      if (!due) return;
      timers.delete(due[0]);
      due[1].fn();
    }
  };
  return { host, engine, advance, owner, queries: () => ownerQueries };
}

const stages = () => {
  const seen = [];
  return { seen, onStage: (stage) => seen.push(stage) };
};
const pendingSend = () => ({ bind: () => ({ ready: () => true, dispatch: () => new Promise(() => {}) }) });

async function timedOut(r, command, options) {
  const result = r.host.command(command, options).catch((error) => error);
  await tick();
  r.advance(1000);
  const error = await result;
  assert.ok(error instanceof CommandTimeoutError, String(error));
  return error;
}

test('a timed write that never reached the transport says so, and stays unknown', async () => {
  const r = rig();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, stages());
  assert.deepEqual(error.timeoutEvidence, NONE);
  assert.equal(error.outcome, 'unknown');
  assert.equal(error.message, UNKNOWN);
  assert.equal(Object.isFrozen(error.timeoutEvidence), true);
  r.host.dispose();
});

test('a managed preparation that never completes is not a send', async () => {
  const r = rig({ onCommand: () => [prepare(7)], prepareHttp: () => new Promise(() => {}) });
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, stages());
  assert.deepEqual(error.timeoutEvidence, NONE);
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('a managed request the command owns that was handed to the transport is an owned send', async () => {
  let dispatched = 0;
  const r = rig({
    onCommand: () => [prepare(7)],
    prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: () => { dispatched++; return new Promise(() => {}); } }) }),
  });
  const { seen, onStage } = stages();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, { onStage });
  assert.equal(dispatched, 1);
  assert.deepEqual(seen, ['accepted', 'sent']);
  assert.deepEqual(error.timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('an answered request the command owns reaches the response stage', async () => {
  const r = rig({
    onCommand: () => [prepare(7)],
    prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: () => Promise.resolve({ status: 200, headers: '', body: new Uint8Array() }) }) }),
  });
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, stages());
  assert.deepEqual(error.timeoutEvidence, { ...NONE, stage: 'response', ownedSent: true });
  r.host.dispose();
});

// TEALSTREET-NEXT-F87: `response` means the engine was handed the answer, not that a
// fetch the engine had already cancelled resolved anyway (a queued fetch on thaw).
test('a response to a request the engine already cancelled is not the response stage', async () => {
  let answer;
  const r = rig({
    onCommand: () => [prepare(7)],
    prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: () => new Promise((resolve) => { answer = resolve; }) }) }),
  });
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }, stages()).catch((error) => error);
  await tick();
  r.host.run(JSON.stringify([{ op: 'managedHttp', phase: 'cancel', preparation: token(7) }]));
  answer({ status: 200, headers: '', body: new Uint8Array() });
  await tick();
  r.advance(1000);
  const error = await result;
  assert.ok(error instanceof CommandTimeoutError, String(error));
  assert.deepEqual(error.timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
  r.host.dispose();
});

test('a legacy request names no owner, so it is only an unattributed send', async () => {
  const r = rig({ onCommand: () => [legacy(5)] });
  const { seen, onStage } = stages();
  const error = await timedOut(r, { op: 'placeOrders', orders: [] }, { onStage });
  assert.deepEqual(seen, ['accepted', 'sent']);
  assert.deepEqual(error.timeoutEvidence, { ...NONE, unattributedSend: true });
  r.host.dispose();
});

test('a send no command owns, and a socket send, while pending are recorded without claiming ownership', async () => {
  const r = rig({ prepareHttp: pendingSend });
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }, stages()).catch((error) => error);
  r.host.run(JSON.stringify([{ op: 'wsConnect', socket: 3, url: 'wss://venue.test/private' }]));
  r.host.run(JSON.stringify([prepare(9), { op: 'wsSend', socket: 3, text: '{"op":"ping"}' }]));
  await tick();
  r.advance(1000);
  const error = await result;
  assert.deepEqual(error.timeoutEvidence, { ...NONE, unattributedSend: true, socketSend: true });
  r.host.dispose();
});

test('another timed command’s send is neither owned nor unattributed', async () => {
  const r = rig({ onCommand: (id) => (id === 2 ? [prepare(5)] : []), prepareHttp: pendingSend });
  const first = r.host.command({ op: 'cancelOrders', ids: ['1'] }, stages()).catch((error) => error);
  const second = r.host.command({ op: 'placeOrders', orders: [] }, stages()).catch((error) => error);
  await tick();
  r.advance(1000);
  assert.deepEqual((await first).timeoutEvidence, NONE);
  assert.deepEqual((await second).timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
  r.host.dispose();
});

test('sends before the command or after its settlement are not its evidence', async () => {
  const r = rig({ prepareHttp: pendingSend });
  r.host.run(JSON.stringify([legacy(4), prepare(6)]));
  await tick();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, stages());
  assert.deepEqual(error.timeoutEvidence, NONE);
  r.host.run(JSON.stringify([legacy(8)]));
  assert.deepEqual(error.timeoutEvidence, NONE);
  r.host.dispose();
});

test('an untimed command carries no evidence, records no attribution and asks no owner', async () => {
  const r = rig({ onCommand: () => [legacy(5), prepare(7)], prepareHttp: pendingSend });
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }).catch((error) => error);
  await tick();
  assert.equal(r.host.stageCauses.size, 0);
  assert.equal(r.queries(), 0);
  r.advance(1000);
  const error = await result;
  assert.ok(error instanceof CommandTimeoutError);
  assert.equal(Object.hasOwn(error, 'timeoutEvidence'), false);
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('an engine without httpCommandOwner makes every managed send unattributed', async () => {
  const r = rig({ onCommand: () => [prepare(7)], prepareHttp: pendingSend, owners: false });
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, stages());
  assert.deepEqual(error.timeoutEvidence, { ...NONE, unattributedSend: true });
  r.host.dispose();
});

test('the evidence record is closed: no URL, body or identifier survives validation', () => {
  const valid = { stage: 'sent', ownedSent: true, unattributedSend: false, socketSend: false };
  assert.deepEqual(commandTimeoutEvidenceOf(valid), valid);
  for (const invalid of [
    undefined, null, 'sent', [], { ...valid, stage: 'reply' }, { ...valid, stage: 'signed' },
    { ...valid, stage: 'https://venue.test/x?key=1' }, { ...valid, ownedSent: 'true' },
    { ...valid, url: 'https://venue.test/x?key=1' }, { ...valid, body: '{}' },
    { stage: 'sent', ownedSent: true, unattributedSend: false },
  ]) assert.equal(commandTimeoutEvidenceOf(invalid), undefined, JSON.stringify(invalid));
  const hostile = { get stage() { throw new Error('getter'); } };
  assert.equal(commandTimeoutEvidenceOf(hostile), undefined);
  assert.deepEqual(commandTimeoutEvidenceFromError({ code: 'COMMAND_TIMEOUT', timeoutEvidence: valid }), valid);
  assert.equal(commandTimeoutEvidenceFromError({ code: 'ENGINE_DISPOSED', timeoutEvidence: valid }), undefined);
  assert.equal(commandTimeoutEvidenceFromError(null), undefined);
});

function groupRig({ dispatch = () => new Promise(() => {}), claim } = {}) {
  const groupTokens = [7, 8].map((id) => `p1:${id}:1:1`);
  const groupPermit = 'g1;r1:7:1:1:1;r1:8:1:2:1';
  const binding = (members) => ({ op: 'managedHttp', phase: 'bindGroup', permit: groupPermit, members });
  const member = (preparation, id, withPacket = true) => ({ preparation, ...(withPacket ? { packet: packet(id) } : {}) });
  let prepared = 0, sends = 0;
  const r = rig({
    onCommand: () => groupTokens.map((preparation, i) => ({ op: 'managedHttp', phase: 'prepare', preparation, intent: 'primary', packet: packet(7 + i) })),
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { sends++; return dispatch(); } }) }),
  });
  Object.assign(r.engine, {
    httpPreparationPending: () => true,
    httpGroupPending: (value) => value === groupPermit,
    httpPrepared: (value) => (++prepared === 2 ? JSON.stringify([binding([member(groupTokens[0], 7), member(groupTokens[1], 8)])])
      : value === 'p1:8:1:2' ? JSON.stringify([binding([member(groupTokens[0], 7, false), member(value, 8)])]) : ''),
    httpClaimGroup: claim ?? ((_, __, bounds) => { bounds.fill(1000); return 1; }),
  });
  return { r, sends: () => sends };
}

test('a grouped claim the command owns is an owned send', async () => {
  const { r, sends } = groupRig();
  const error = await timedOut(r, { op: 'placeOrders', orders: [] }, stages());
  assert.equal(sends(), 2);
  assert.deepEqual(error.timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('a request re-prepared after a budget wait and denial stays the command’s own send', async () => {
  const claims = ['wait', 'denied', 'released'];
  let dispatched = 0;
  const r = rig({
    onCommand: () => [prepare(7)],
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { dispatched++; return new Promise(() => {}); } }) }),
  });
  Object.assign(r.engine, {
    httpClaim: () => {
      const status = claims.shift();
      return JSON.stringify(status === 'wait' ? { status, until: 10 } : { status });
    },
    // The denial re-prepares the same request under a new token, outside any command.
    prepareDispatch: () => (claims.length === 1 ? JSON.stringify([prepare(7, 2)]) : ''),
  });
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }, stages()).catch((error) => error);
  await tick();
  r.advance(10);
  await tick();
  r.advance(990);
  const error = await result;
  assert.equal(dispatched, 1);
  assert.deepEqual(error.timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
  r.host.dispose();
});

test('a stale group member re-prepared outside the command stays the command’s own send', async () => {
  let claims = 0;
  const { r, sends } = groupRig({
    // Wait first, so the stale claim runs from the wake timer with no command running.
    claim: (_, __, bounds) => { claims++; bounds.fill(claims === 1 ? 10 : 1000); return claims === 1 ? 2 : claims === 2 ? 0 : 1; },
  });
  r.engine.prepareDispatch = () => (claims === 2 ? JSON.stringify([{ op: 'managedHttp', phase: 'prepare', preparation: 'p1:8:1:2', intent: 'primary', packet: packet(8) }]) : '');
  const result = r.host.command({ op: 'placeOrders', orders: [] }, stages()).catch((error) => error);
  await tick();
  r.advance(10);
  await tick();
  r.advance(990);
  const error = await result;
  assert.equal(claims, 3);
  assert.equal(sends(), 2);
  assert.deepEqual(error.timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
  r.host.dispose();
});

// Review B2 on #4023: the engine drains global work inside any command's run, so B's run
// may re-prepare A's request. Ownership stays with A, pending or settled.
for (const settledFirst of [false, true]) {
  test(`a request re-prepared inside another command’s run stays its owner’s${settledFirst ? ', after the owner settled' : ''}`, async () => {
    let dispatched = 0;
    const claims = ['wait', 'released'];
    const r = rig({
      onCommand: (id) => (id === 1 ? [prepare(7)] : [{ op: 'managedHttp', phase: 'cancel', preparation: token(7) }, prepare(7, 2)]),
      prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { dispatched++; return new Promise(() => {}); } }) }),
    });
    r.engine.httpClaim = () => {
      const status = claims.shift();
      return JSON.stringify(status === 'wait' ? { status, until: 500 } : { status });
    };
    const a = r.host.command({ op: 'cancelOrders', ids: ['1'] }, stages()).catch((error) => error);
    await tick();
    if (settledFirst) r.host.execute({ op: 'done', command: 1, result: '[]' });
    const b = r.host.command({ op: 'placeOrders', orders: [] }, stages()).catch((error) => error);
    await tick();
    r.advance(1000);
    assert.equal(dispatched, 1);
    assert.equal(r.owner.get(7), 1);
    if (settledFirst) assert.deepEqual(await a, []);
    else assert.deepEqual((await a).timeoutEvidence, { ...NONE, stage: 'sent', ownedSent: true });
    assert.deepEqual((await b).timeoutEvidence, NONE);
    r.host.dispose();
  });
}

test('a dispatch that throws after handing the request off still counts as an owned send', async () => {
  const r = rig({
    onCommand: () => [prepare(7)],
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { throw new Error('instrumentation after handoff'); } }) }),
  });
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, stages());
  assert.equal(error.timeoutEvidence.ownedSent, true);
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('a group member whose dispatch throws after handoff still counts as an owned send', async () => {
  const { r } = groupRig({ dispatch: () => { throw new Error('instrumentation after handoff'); } });
  const error = await timedOut(r, { op: 'placeOrders', orders: [] }, stages());
  assert.equal(error.timeoutEvidence.ownedSent, true);
  r.host.dispose();
});

test('a placement waits longer for each order past the 32 its default covers (TEAL-1219)', async () => {
  const seen = [];
  const r = rig();
  const run = r.engine.command;
  r.engine.command = (json) => { seen.push(JSON.parse(json).timeoutMs); return run(json); };
  const orders = (length) => Array.from({ length }, () => ({ symbol: 'BTCUSDT' }));
  const ladder = r.host.command({ op: 'placeOrders', orders: orders(341) }).catch((error) => error);
  const small = r.host.command({ op: 'placeOrders', orders: orders(32) }).catch((error) => error);
  const exact = r.host.command({ op: 'placeOrders', orders: orders(341) }, { timeoutMs: 500 }).catch((error) => error);
  // The engine is told the same wait the host's own timer uses.
  assert.deepEqual(seen, [1000 + 309 * 2000, 1000, 500]);
  r.advance(500);
  assert.equal((await exact).timeoutMs, 500);
  r.advance(500);
  assert.equal((await small).timeoutMs, 1000);
  r.advance(308 * 2000);
  assert.equal(await Promise.race([ladder, tick().then(() => 'waiting')]), 'waiting');
  r.advance(2000);
  assert.equal((await ladder).timeoutMs, 619_000);
});

test('the engine and the host size a placement\'s default wait by one rule', () => {
  const engine = readFileSync(new URL('../../../engine/src/request_context_entry.rs', import.meta.url), 'utf8');
  const constant = (name) => Number(new RegExp(`pub const ${name}: u32 = ([\\d_]+);`).exec(engine)[1].replaceAll('_', ''));
  const base = constant('DEFAULT_COMMAND_WAIT_MS');
  const covered = constant('COMMAND_WAIT_ORDERS');
  assert.equal(base, DEFAULT_COMMAND_TIMEOUT_MS);
  assert.equal(commandWaitMs(base, covered), base);
  assert.equal(commandWaitMs(base, covered + 1), base + constant('COMMAND_WAIT_PER_ORDER_MS'));
  assert.equal(commandWaitMs(2_147_483_647, 1000), constant('MAX_COMMAND_WAIT_MS'));
});
