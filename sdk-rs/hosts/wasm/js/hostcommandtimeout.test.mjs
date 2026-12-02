import assert from 'node:assert/strict';
import test from 'node:test';
import { CommandTimeoutError, EngineHost, commandTimeoutEvidenceFromError, commandTimeoutEvidenceOf } from './host.mjs';

// What a timed command reached when the host's caller deadline fired (TEALSTREET-NEXT-ES4).
// The evidence is diagnostic only: the outcome stays exactly what it was.
const tick = async () => { for (let i = 0; i < 30; i++) await Promise.resolve(); };
const token = (id) => `p2:1:${id}:18446744073709551615:1`;
const permit = (id) => `r2:1:${id}:18446744073709551615:1:1`;
const packet = (id) => ({ request: id, method: 'POST', url: `https://venue.test/orders?id=${id}`, headers: [], timeoutMs: 1000, body: '{"secret":1}' });
const prepare = (id) => ({ op: 'managedHttp', phase: 'prepare', preparation: token(id), intent: 'primary', packet: packet(id) });
const legacy = (id) => ({ op: 'http', request: id, method: 'POST', url: `https://venue.test/legacy?id=${id}`, headers: [], body: '' });
const UNKNOWN = 'This action timed out after 1000 ms. This action wasn’t confirmed. Check your open orders before trying again.';

function rig({ onCommand = () => [], prepareHttp } = {}) {
  const timers = new Map();
  let now = 0, next = 0;
  const engine = {
    command: (json) => JSON.stringify(onCommand(JSON.parse(json).command)),
    httpPreparationPending: () => true,
    httpPrepared: (value) => JSON.stringify([{ op: 'managedHttp', phase: 'bind', preparation: value, permit: permit(Number(value.split(':')[2])), packet: packet(Number(value.split(':')[2])) }]),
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
  return { host, engine, advance };
}

const stages = () => {
  const seen = [];
  return { seen, onStage: (stage) => seen.push(stage) };
};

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
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, { onStage });
  assert.deepEqual(error.timeoutEvidence, { stage: 'accepted', ownedSent: false, unattributedSend: false, socketSend: false });
  assert.equal(error.outcome, 'unknown');
  assert.equal(error.message, UNKNOWN);
  assert.equal(Object.isFrozen(error.timeoutEvidence), true);
  r.host.dispose();
});

test('a managed preparation that never completes is not a send', async () => {
  const r = rig({ onCommand: () => [prepare(7)], prepareHttp: () => new Promise(() => {}) });
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, { onStage });
  assert.deepEqual(error.timeoutEvidence, { stage: 'accepted', ownedSent: false, unattributedSend: false, socketSend: false });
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
  assert.deepEqual(error.timeoutEvidence, { stage: 'sent', ownedSent: true, unattributedSend: false, socketSend: false });
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('a legacy request the command started is an owned send', async () => {
  const r = rig({ onCommand: () => [legacy(5)] });
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'placeOrders', orders: [] }, { onStage });
  assert.deepEqual(error.timeoutEvidence, { stage: 'sent', ownedSent: true, unattributedSend: false, socketSend: false });
  r.host.dispose();
});

test('a send no command started, and a socket send, while pending are recorded without claiming ownership', async () => {
  const r = rig();
  const { onStage } = stages();
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }, { onStage }).catch((error) => error);
  r.host.run(JSON.stringify([{ op: 'wsConnect', socket: 3, url: 'wss://venue.test/private' }]));
  r.host.run(JSON.stringify([legacy(9), { op: 'wsSend', socket: 3, text: '{"op":"ping"}' }]));
  r.advance(1000);
  const error = await result;
  assert.deepEqual(error.timeoutEvidence, { stage: 'accepted', ownedSent: false, unattributedSend: true, socketSend: true });
  r.host.dispose();
});

test('another timed command’s send is neither owned nor unattributed', async () => {
  let next = 5;
  const r = rig({ onCommand: (id) => (id === 2 ? [legacy(next++)] : []) });
  const first = r.host.command({ op: 'cancelOrders', ids: ['1'] }, stages()).catch((error) => error);
  const second = r.host.command({ op: 'placeOrders', orders: [] }, stages()).catch((error) => error);
  r.advance(1000);
  assert.deepEqual((await first).timeoutEvidence, { stage: 'accepted', ownedSent: false, unattributedSend: false, socketSend: false });
  assert.deepEqual((await second).timeoutEvidence, { stage: 'sent', ownedSent: true, unattributedSend: false, socketSend: false });
  r.host.dispose();
});

test('sends before the command or after its settlement are not its evidence', async () => {
  const r = rig();
  r.host.run(JSON.stringify([legacy(4)]));
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, { onStage });
  assert.equal(error.timeoutEvidence.unattributedSend, false);
  r.host.run(JSON.stringify([legacy(6)]));
  assert.equal(error.timeoutEvidence.unattributedSend, false);
  r.host.dispose();
});

test('an untimed command carries no evidence and records no attribution', async () => {
  const r = rig({ onCommand: () => [legacy(5)] });
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }).catch((error) => error);
  assert.equal(r.host.stageCauses.size, 0);
  r.advance(1000);
  const error = await result;
  assert.ok(error instanceof CommandTimeoutError);
  assert.equal(Object.hasOwn(error, 'timeoutEvidence'), false);
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('the evidence record is closed: no URL, body or identifier survives validation', () => {
  const valid = { stage: 'sent', ownedSent: true, unattributedSend: false, socketSend: false };
  assert.deepEqual(commandTimeoutEvidenceOf(valid), valid);
  for (const invalid of [
    undefined, null, 'sent', [], { ...valid, stage: 'reply' }, { ...valid, stage: 'https://venue.test/x?key=1' },
    { ...valid, ownedSent: 'true' }, { ...valid, url: 'https://venue.test/x?key=1' }, { ...valid, body: '{}' },
    { stage: 'sent', ownedSent: true, unattributedSend: false },
  ]) assert.equal(commandTimeoutEvidenceOf(invalid), undefined, JSON.stringify(invalid));
  const hostile = { get stage() { throw new Error('getter'); } };
  assert.equal(commandTimeoutEvidenceOf(hostile), undefined);
  assert.deepEqual(commandTimeoutEvidenceFromError({ code: 'COMMAND_TIMEOUT', timeoutEvidence: valid }), valid);
  assert.equal(commandTimeoutEvidenceFromError({ code: 'ENGINE_DISPOSED', timeoutEvidence: valid }), undefined);
  assert.equal(commandTimeoutEvidenceFromError(null), undefined);
});

test('a grouped claim the command owns is an owned send', async () => {
  const groupTokens = [7, 8].map((id) => `p1:${id}:1:1`);
  const groupPermit = 'g1;r1:7:1:1:1;r1:8:1:2:1';
  const binding = { op: 'managedHttp', phase: 'bindGroup', permit: groupPermit, members: groupTokens.map((preparation, i) => ({ preparation, packet: packet(7 + i) })) };
  let prepared = 0, sends = 0;
  const r = rig({
    onCommand: () => groupTokens.map((preparation, i) => ({ op: 'managedHttp', phase: 'prepare', preparation, intent: 'primary', packet: packet(7 + i) })),
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { sends++; return new Promise(() => {}); } }) }),
  });
  Object.assign(r.engine, {
    httpPreparationPending: (value) => groupTokens.includes(value),
    httpGroupPending: (value) => value === groupPermit,
    httpPrepared: () => (++prepared === 2 ? JSON.stringify([binding]) : ''),
    httpClaimGroup: (_, __, bounds) => { bounds.fill(1000); return 1; },
  });
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'placeOrders', orders: [] }, { onStage });
  assert.equal(sends, 2);
  assert.equal(error.timeoutEvidence.ownedSent, true);
  assert.equal(error.timeoutEvidence.unattributedSend, false);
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
  const second = `p2:1:7:18446744073709551615:2`;
  Object.assign(r.engine, {
    httpPreparationPending: () => true,
    httpClaim: () => {
      const status = claims.shift();
      return JSON.stringify(status === 'wait' ? { status, until: 10 } : { status });
    },
    // The denial re-prepares the same request under a new token, outside any command.
    prepareDispatch: () => (claims.length === 1 ? JSON.stringify([{ ...prepare(7), preparation: second }]) : ''),
    httpPrepared: (value) => JSON.stringify([{ op: 'managedHttp', phase: 'bind', preparation: value, permit: permit(7), packet: packet(7) }]),
  });
  const { seen, onStage } = stages();
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }, { onStage }).catch((error) => error);
  await tick();
  r.advance(10);
  await tick();
  r.advance(990);
  const error = await result;
  assert.equal(dispatched, 1);
  assert.deepEqual(seen, ['accepted', 'sent']);
  assert.deepEqual(error.timeoutEvidence, { stage: 'sent', ownedSent: true, unattributedSend: false, socketSend: false });
  r.host.dispose();
});

test('a stale group member re-prepared outside the command stays the command’s own send', async () => {
  const groupTokens = [7, 8].map((id) => `p1:${id}:1:1`);
  const fresh = 'p1:8:1:2';
  const groupPermit = 'g1;r1:7:1:1:1;r1:8:1:2:1';
  const member = (preparation, id, withPacket = true) => ({ preparation, ...(withPacket ? { packet: packet(id) } : {}) });
  const first = { op: 'managedHttp', phase: 'bindGroup', permit: groupPermit, members: [member(groupTokens[0], 7), member(groupTokens[1], 8)] };
  const retry = { op: 'managedHttp', phase: 'bindGroup', permit: groupPermit, members: [member(groupTokens[0], 7, false), member(fresh, 8)] };
  let prepared = 0, claims = 0, sends = 0;
  const r = rig({
    onCommand: () => groupTokens.map((preparation, i) => ({ op: 'managedHttp', phase: 'prepare', preparation, intent: 'primary', packet: packet(7 + i) })),
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { sends++; return new Promise(() => {}); } }) }),
  });
  Object.assign(r.engine, {
    httpPreparationPending: (value) => [...groupTokens, fresh].includes(value),
    httpGroupPending: (value) => value === groupPermit,
    httpPrepared: (value) => { prepared++; return prepared === 2 ? JSON.stringify([first]) : value === fresh ? JSON.stringify([retry]) : ''; },
    // Wait first, so the stale claim runs from the wake timer with no command running.
    httpClaimGroup: (_, __, bounds) => { claims++; bounds.fill(claims === 1 ? 10 : 1000); return claims === 1 ? 2 : claims === 2 ? 0 : 1; },
    prepareDispatch: () => (claims === 2 ? JSON.stringify([{ op: 'managedHttp', phase: 'prepare', preparation: fresh, intent: 'primary', packet: packet(8) }]) : ''),
  });
  const { onStage } = stages();
  const result = r.host.command({ op: 'placeOrders', orders: [] }, { onStage }).catch((error) => error);
  await tick();
  r.advance(10);
  await tick();
  r.advance(990);
  const error = await result;
  assert.equal(claims, 3);
  assert.equal(sends, 2);
  assert.deepEqual(error.timeoutEvidence, { stage: 'accepted', ownedSent: true, unattributedSend: false, socketSend: false });
  r.host.dispose();
});

test('a dispatch that throws after handing the request off still counts as an owned send', async () => {
  const r = rig({
    onCommand: () => [prepare(7)],
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { throw new Error('instrumentation after handoff'); } }) }),
  });
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'cancelOrders', ids: ['1'] }, { onStage });
  assert.equal(error.timeoutEvidence.ownedSent, true);
  assert.equal(error.outcome, 'unknown');
  r.host.dispose();
});

test('a group member whose dispatch throws after handoff still counts as an owned send', async () => {
  const groupTokens = [7, 8].map((id) => `p1:${id}:1:1`);
  const groupPermit = 'g1;r1:7:1:1:1;r1:8:1:2:1';
  const binding = { op: 'managedHttp', phase: 'bindGroup', permit: groupPermit, members: groupTokens.map((preparation, i) => ({ preparation, packet: packet(7 + i) })) };
  let prepared = 0;
  const r = rig({
    onCommand: () => groupTokens.map((preparation, i) => ({ op: 'managedHttp', phase: 'prepare', preparation, intent: 'primary', packet: packet(7 + i) })),
    prepareHttp: async () => ({ bind: () => ({ ready: () => true, dispatch: () => { throw new Error('instrumentation after handoff'); } }) }),
  });
  Object.assign(r.engine, {
    httpPreparationPending: (value) => groupTokens.includes(value),
    httpGroupPending: (value) => value === groupPermit,
    httpPrepared: () => (++prepared === 2 ? JSON.stringify([binding]) : ''),
    httpClaimGroup: (_, __, bounds) => { bounds.fill(1000); return 1; },
  });
  const { onStage } = stages();
  const error = await timedOut(r, { op: 'placeOrders', orders: [] }, { onStage });
  assert.equal(error.timeoutEvidence.ownedSent, true);
  r.host.dispose();
});
