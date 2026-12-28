import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost, nativeTransport } from './host.mjs';
import { HttpPreparationError, prepareFetch } from './managed-http.mjs';

const tick = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
const token = 'p2:1:7:18446744073709551615:1';
const permit = 'r2:1:7:18446744073709551615:1:1';
const packet = { request: 7, method: 'POST', url: 'https://venue.test/read', headers: [], timeoutMs: 1000, body: '{}' };
const prepare = { op: 'managedHttp', phase: 'prepare', preparation: token, intent: 'public', packet };
const bind = { op: 'managedHttp', phase: 'bind', preparation: token, permit, packet };
const cancel = { op: 'managedHttp', phase: 'cancel', preparation: token };
function rig(prepareHttp) {
  const events = [], timers = new Map();
  let now = 0, next = 0, until;
  const engine = {
    httpPreparationPending: (value) => value === token,
    httpPrepared(value, resource) { events.push(['prepared', value, resource]); return JSON.stringify([bind]); },
    httpPreparationFailed(value, code) { events.push(['failed', value, code]); return ''; },
    httpClaim(value, time) { events.push(['claim', value, time]); return JSON.stringify(until === undefined || time >= until ? { status: 'released' } : { status: 'wait', until }); },
    prepareDispatch() { events.push(['drain']); return ''; },
    httpStart() { events.push(['start']); return ''; },
    httpChunk() { events.push(['chunk']); return ''; },
    httpEnd() { events.push(['end']); return JSON.stringify([cancel]); },
    httpFailed() { events.push(['httpFailed']); return JSON.stringify([cancel]); },
  };
  const transport = {
    now: () => now, prepareHttp,
    request() { throw new Error('No legacy fallback'); },
    setTimeout(fn, ms) { const id = ++next; timers.set(id, { fn, at: now + ms }); return id; },
    clearTimeout(id) { timers.delete(id); },
  };
  const host = new EngineHost(engine, transport);
  return { host, events, timers, at(value) { now = value; }, wait(value) { until = value; } };
}

test('a write disconnected before claim is preparation failure; loss after handoff is httpFailed', async () => {
  for (const beforeSend of [true, false]) {
    let sent = 0;
    const disconnect = Object.assign(new Error('TradeTunnel connection lost, reconnecting...'), {
      name: 'TradeTunnelError', originalError: 'TradeTunnel connection lost, reconnecting...',
    });
    const r = rig(() => ({ bind: () => ({
      ready() { if (beforeSend) throw new HttpPreparationError('stale'); return true; },
      dispatch() { sent++; return Promise.reject(disconnect); },
    }) }));
    const losses = [];
    r.host.engine.httpFailed = (_, message) => { losses.push(message); return ''; };
    r.host.execute(prepare); await tick();
    assert.equal(sent, beforeSend ? 0 : 1);
    assert.equal(r.events.filter(([kind]) => kind === 'claim').length, beforeSend ? 0 : 1);
    assert.deepEqual(r.events.filter(([kind]) => kind === 'failed'), beforeSend ? [['failed', token, 'stale']] : []);
    assert.deepEqual(losses, beforeSend ? [] : ['HTTP transport request failed (cause: disconnect)']);
    r.host.dispose();
  }
});

// TEALSTREET-NEXT-EJZ: the SDK engine transport's own deadline aborts a sent request with its
// timed-out preparation error, which has no own `name`; it read as `cause: unknown`.
test('a sent request whose transport deadline expires fails as a timeout, not an unknown cause', async () => {
  const expired = () => Object.assign(new HttpPreparationError('timedOut'), { message: 'HTTP request timed out (class=orderWrite budget=20000ms elapsed=20001ms)' });
  for (const handoff of ['response', 'body']) {
    const r = rig(() => ({ bind: () => ({
      ready: () => true,
      dispatch: () => handoff === 'response' ? Promise.reject(expired())
        : Promise.resolve({ status: 200, body: (async function* () { throw expired(); })() }),
    }) }));
    const losses = [];
    const events = [];
    r.host.engine.httpFailed = (_, message) => { losses.push(message); return ''; };
    r.host.handlers.onEvent = (event) => { if (event.code === 'http.request_failed') events.push(event.fields); };
    r.host.execute(prepare); await tick();
    // A body that fails after the headers keeps its separate, unchanged response-body failure.
    assert.deepEqual(losses, [handoff === 'response' ? 'HTTP transport request failed (cause: timeout)' : 'HTTP response body failed']);
    if (handoff === 'response') assert.deepEqual(events.map(({ kind, phase }) => [kind, phase]), [['network', 'released']]);
    r.host.dispose();
  }
});

test('a reconciliation event reaches the existing event handler after the Unknown command retired', async () => {
  const r = rig(() => { assert.fail('no transport needed'); });
  let command;
  r.host.engine.command = (json) => {
    command = JSON.parse(json).command;
    return JSON.stringify([{ op: 'done', command, error: 'unconfirmed',
      detail: { message: 'unconfirmed', outcome: 'unknown', kind: 'network' } }]);
  };
  const seen = [];
  r.host.handlers.onEvent = (event) => seen.push(event);
  const failure = await r.host.command({ op: 'amendOrder', id: '12', price: 101 }).catch((error) => error);
  assert.equal(failure.outcome, 'unknown');
  assert.equal(failure.commandId, command);
  assert.equal(r.host.commands.has(command), false);
  const event = { level: 'info', code: 'order.amend_reconciled', message: 'confirmed',
    fields: { command, orderId: '12', symbol: 'BTCUSDT', phase: 'reconciliation', outcome: 'applied' } };
  r.host.execute({ op: 'event', ...event });
  assert.deepEqual(seen, [event]);
  assert.equal(failure.outcome, 'unknown');
  r.host.dispose();
});

test('command owner fence follows native ownership without timing attribution, including caller timeout', async () => {
  for (const expired of [false, true]) {
    let owner = 'A', command;
    const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch() { assert.fail('retired owner sent'); } }) }));
    r.host.engine.command = (json) => { command = JSON.parse(json).command; return ''; };
    r.host.engine.httpCommandOwner = () => command;
    const result = r.host.command({ op: 'amendOrder' }, { assertCurrent: () => assert.equal(owner, 'A') }).catch((error) => error);
    assert.equal(r.host.stageCauses.size, 0);
    if (expired) r.host.settleCommand(command, new Error('caller expired'), true);
    assert.equal(r.host.commandAdmissions.size, 1);
    owner = 'B';
    r.host.execute(prepare);
    await tick();
    assert.deepEqual(r.events, [['failed', token, 'invalid']]);
    r.host.execute({ op: 'done', command, result: '[]' });
    assert.equal(r.host.commandAdmissions.size, 0);
    await result;
    r.host.dispose();
  }
});

// No command is pending here. Timeout evidence (#4023) asks the owner only while a timed
// command is pending; hostcommandtimeout.test.mjs pins that an untimed one asks nothing.
test('unguarded HTTP retains its existing path without an extra native owner query', async () => {
  const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch: () => Promise.resolve({ status: 200, body: new Uint8Array() }) }) }));
  r.host.engine.httpCommandOwner = () => { assert.fail('unnecessary owner query'); };
  r.host.execute(prepare);
  await tick();
  assert.equal(r.events.some(([kind]) => kind === 'end'), true);
  assert.equal(r.events.some(([kind]) => kind === 'failed'), false);
  r.host.dispose();
});

test('command owner fence rechecks an asynchronously prepared route', async () => {
  let owner = 'A', command, resolve;
  const r = rig(() => new Promise((done) => { resolve = done; }));
  r.host.engine.command = (json) => { command = JSON.parse(json).command; return ''; };
  r.host.engine.httpCommandOwner = () => command;
  const result = r.host.command({ op: 'amendOrder' }, { assertCurrent: () => assert.equal(owner, 'A') }).catch((error) => error);
  r.host.execute(prepare);
  owner = 'B';
  resolve({ bind() { assert.fail('retired owner bound'); } });
  await tick();
  assert.deepEqual(r.events, [['failed', token, 'invalid']]);
  r.host.dispose();
  await result;
});

test('command owner fence rejects a retired response before native continuation', async () => {
  let owner = 'A', command, resolve;
  const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch: () => new Promise((done) => { resolve = done; }) }) }));
  r.host.engine.command = (json) => { command = JSON.parse(json).command; return ''; };
  r.host.engine.httpCommandOwner = () => command;
  const result = r.host.command({ op: 'amendOrder' }, { assertCurrent: () => assert.equal(owner, 'A') }).catch((error) => error);
  r.host.execute(prepare); await tick();
  owner = 'B';
  resolve({ status: 200, body: new Uint8Array([1]) });
  await tick();
  assert.equal(r.events.some(([kind]) => kind === 'start'), false);
  assert.equal(r.events.some(([kind]) => kind === 'httpFailed'), true);
  r.host.dispose();
  await result;
});

const guarded = (beforeSend, prepareHttp) => {
  let command;
  const r = rig(prepareHttp);
  r.host.engine.command = (json) => { command = JSON.parse(json).command; return ''; };
  r.host.engine.httpCommandOwner = () => command;
  const result = r.host.command({ op: 'placeOrders', orders: [] }, { beforeSend }).catch((error) => error);
  const send = (requestClass = 2) => { r.host.execute({ ...prepare, requestClass }); return tick(); };
  const done = (fields) => { r.host.execute({ op: 'done', command, ...fields }); return result; };
  return { ...r, send, done };
};
const old = () => { throw Object.assign(new Error('prices may be old'), { kind: 'timeout' }); };

test('a send check never throws away an answer that arrived', async () => {
  let stale = false, answer;
  const r = guarded(() => { if (stale) old(); }, () => ({ bind: () => ({ ready: () => true, dispatch: () => new Promise((resolve) => { answer = resolve; }) }) }));
  await r.send();
  stale = true;
  answer({ status: 200, body: new Uint8Array([1]) });
  await tick();
  assert.deepEqual(r.events.map(([kind]) => kind).filter((kind) => /^(start|chunk|end|httpFailed)$/.test(kind)), ['start', 'chunk', 'end']);
  assert.deepEqual(await r.done({ result: '["placed-1"]' }), ['placed-1']);
  r.host.dispose();
});

test('a send check stops a request that waited, and the caller hears its reason', async () => {
  for (const when of ['prepare', 'route', 'claim']) {
    let stale = when === 'prepare';
    const r = guarded(() => { if (stale) old(); }, async () => {
      stale ||= when === 'route';
      return { bind: () => ({ ready() { stale = true; return true; }, dispatch() { assert.fail('sent on old data'); } }) };
    });
    await r.send();
    assert.deepEqual(r.events.filter(([kind]) => /failed/i.test(kind)), [['failed', token, 'invalid']]);
    const error = await r.done({ error: 'preparation failed', detail: { message: 'preparation failed', outcome: 'notSent', kind: 'network' } });
    assert.deepEqual([error.message, error.outcome, error.kind], ['prices may be old', 'notSent', 'timeout']);
    r.host.dispose();
  }
});

test('a send check stands until the first write of its command has gone out: what follows, like the stop of an entry, always goes', async () => {
  for (const [first, sent] of [['a read', 1], ['the entry', 2]]) {
    let stale = false, dispatched = 0;
    const r = guarded(() => { if (stale) old(); }, () => ({ bind: () => ({ ready: () => true, dispatch: () => { dispatched++; return Promise.resolve({ status: 200, body: new Uint8Array() }); } }) }));
    await r.send(first === 'a read' ? 1 : 2);
    assert.equal(dispatched, 1);
    // The page sleeps between the two.
    stale = true;
    await r.send();
    assert.equal(dispatched, sent, first);
    await r.done({ result: '[]' });
    r.host.dispose();
  }
});

/** A transport whose clock leaves sleep out, as the SDK's own does: `asleep` moves only the wall clock. */
const sleeper = (t, r) => {
  const waiting = new Set();
  let wall = 1_000_000;
  t.mock.method(Date, 'now', () => wall);
  r.host.transport.awaitAnswer = () => { const answer = {}; waiting.add(answer); return () => waiting.delete(answer); };
  return { waiting, asleep(ms) { wall += ms; } };
};
const answering = () => ({ bind: () => ({ ready: () => true, dispatch: () => Promise.resolve({ status: 200, body: new Uint8Array() }) }) });

test('an order not yet sent loses the time the clock left out, and is refused when none remains', async (t) => {
  // The packet allows 1000 ms.
  for (const [missed, left] of [[0, 1000], [300, 700], [999, 1], [1000, undefined], [60_000, undefined]]) {
    await t.test(`${missed} ms`, async (t) => {
      const allowed = [];
      const r = rig(({ timeoutMs }) => { allowed.push(timeoutMs); return answering(); });
      const { asleep } = sleeper(t, r);
      let command;
      r.host.engine.command = (json) => { command = JSON.parse(json).command; return ''; };
      r.host.engine.httpCommandOwner = () => command;
      const result = r.host.command({ op: 'placeOrders', orders: [] });
      asleep(missed);
      r.host.execute({ ...prepare, requestClass: 2 });
      await tick();
      assert.deepEqual(allowed, left === undefined ? [] : [left]);
      assert.deepEqual(r.events.filter(([kind]) => kind === 'failed'), left === undefined ? [['failed', token, 'timedOut']] : []);
      // What follows a write already out, like the stop of an entry, keeps all of its time.
      if (left !== undefined) {
        asleep(60_000);
        r.host.execute({ ...prepare, requestClass: 2 });
        await tick();
        assert.deepEqual(allowed, [left, 1000]);
      }
      r.host.execute({ op: 'done', command, result: '[]' });
      await result;
      r.host.dispose();
    });
  }
});

test('the clock is told of a sent write until its answer is in, and never of a read', async (t) => {
  for (const [requestClass, expected] of [[2, 1], [4, 0]]) {
    await t.test(`class ${requestClass}`, async (t) => {
      let answer;
      const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch: () => new Promise((resolve) => { answer = resolve; }) }) }));
      const { waiting } = sleeper(t, r);
      r.host.execute({ ...prepare, requestClass });
      await tick();
      assert.equal(waiting.size, expected);
      answer({ status: 200, body: new Uint8Array() });
      await tick();
      assert.equal(waiting.size, 0);
      r.host.dispose();
    });
  }
});

test('an older-style request is covered the same way, whatever ends it', async (t) => {
  const order = 'https://venue.test/order';
  for (const [method, ending, expected, url] of [
    ['POST', 'answer', 1, order], ['DELETE', 'failure', 1, order], ['GET', 'answer', 0, order],
    ['POST', 'answer', 0, 'https://api.kraken.com/0/private/OpenOrders'], ['POST', 'answer', 1, 'https://api.kraken.com/0/private/AddOrder'],
    ['POST', 'answer', 0, 'https://trades.grvt.io/full/v1/positions'], ['POST', 'answer', 1, 'https://trades.grvt.io/full/v1/create_order'],
    ['POST', 'answer', 1, 'https://trades.grvt.io/full/v1/set_initial_leverage'], ['POST', 'answer', 1, 'https://api-evm.orderly.org/v1/order'],
  ]) {
    await t.test(`${method} ${url} ${ending}`, async (t) => {
      let settle;
      const r = rig(answering);
      const { waiting } = sleeper(t, r);
      let asked;
      r.host.transport.request = (packet) => new Promise((resolve, reject) => {
        asked = packet;
        settle = () => (ending === 'answer' ? resolve({ status: 200, body: new Uint8Array() }) : reject(new Error('cut off')));
      });
      r.host.execute({ op: 'http', request: 9, method, url, headers: [], body: '{}' });
      await tick();
      assert.equal(waiting.size, expected);
      assert.equal(asked.requestClass, method === 'POST' && !expected ? 'read' : undefined);
      settle();
      await tick();
      assert.equal(waiting.size, 0);
      r.host.dispose();
    });
  }
});

test('an engine timer that a sleep made overdue runs when the engine says, not on waking', async (t) => {
  const r = rig(answering);
  sleeper(t, r);
  const fired = [];
  r.host.engine.timer = (id, now) => { fired.push([id, now]); return ''; };
  r.host.execute({ op: 'setTimer', timer: 3, at: 20_000 });
  const run = () => { const [[id, { fn }]] = r.timers; r.timers.delete(id); fn(); };
  r.at(2_000);
  run();
  assert.deepEqual(fired, []);
  assert.equal([...r.timers.values()][0].at, 20_000);
  r.at(20_000);
  run();
  assert.deepEqual(fired, [[3, 20_000]]);
  r.host.dispose();
});

test('an owner-checked command refuses an older engine without native command metadata', async () => {
  const r = rig(() => { assert.fail('older engine prepared'); });
  r.host.engine.command = () => { assert.fail('older engine admitted'); };
  await assert.rejects(r.host.command({ op: 'amendOrder' }, { assertCurrent() {} }), { outcome: 'notSent', kind: 'unsupported' });
  assert.equal(r.host.commandAdmissions.size, 0);
  r.host.dispose();
});

test('owner changes in the final clock or claim callback never reach physical dispatch', async () => {
  for (const phase of ['clock', 'claim']) {
    let owner = 'A', command, armed = false;
    const r = rig(() => ({ bind: () => ({
      ready() { armed = true; return true; },
      dispatch() { assert.fail('retired owner sent'); },
    }) }));
    r.host.engine.command = (json) => { command = JSON.parse(json).command; return ''; };
    r.host.engine.httpCommandOwner = () => command;
    const now = r.host.transport.now;
    r.host.transport.now = () => { if (armed && phase === 'clock') owner = 'B'; return now(); };
    const claim = r.host.engine.httpClaim;
    r.host.engine.httpClaim = (...args) => { owner = 'B'; return claim(...args); };
    const result = r.host.command({ op: 'amendOrder' }, { assertCurrent: () => assert.equal(owner, 'A') }).catch((error) => error);
    r.host.execute(prepare);
    await tick();
    assert.equal(r.events.some(([kind]) => kind === 'claim'), phase === 'claim');
    assert.equal(r.events.some(([kind]) => kind === 'httpFailed'), phase === 'claim');
    assert.equal(r.events.some(([kind, , code]) => kind === 'failed' && code === 'invalid'), phase === 'clock');
    r.host.dispose();
    await result;
  }
});

test('non-synchronous or boolean owner assertions cannot authorize a command', async () => {
  for (const value of [false, true, Promise.resolve()]) {
    const r = rig(() => { assert.fail('invalid owner prepared'); });
    r.host.engine.httpCommandOwner = () => 1;
    r.host.engine.command = () => { assert.fail('invalid owner admitted'); };
    await assert.rejects(r.host.command({ op: 'amendOrder' }, { assertCurrent: () => value }), { outcome: 'notSent', kind: 'invalidInput' });
    r.host.dispose();
  }
});

test('prepared JS handoff follows claim immediately, before drain and response callbacks', async () => {
  let r;
  r = rig(async (request) => {
    assert.equal(request.intent, 'public');
    return { bind(value) {
      assert.equal(value.signal.aborted, false);
      return { ready: () => true, dispatch() { r.events.push(['send']); return Promise.resolve({ status: 200, body: new Uint8Array([1]) }); } };
    } };
  });
  r.host.execute(prepare); await tick();
  assert.deepEqual(r.events, [['prepared', token, '1'], ['claim', permit, 0], ['send'], ['drain'], ['start'], ['chunk'], ['end']]);
  assert.equal(r.host.managedHttp.resources.size, 0);
  r.host.dispose();
});

test('pacing wait retains resource, consumes no send, rechecks readiness at final wake', async () => {
  let ready = true, sends = 0;
  const r = rig(() => ({ bind: () => ({ ready: () => ready, dispatch() { sends++; return new Promise(() => {}); } }) }));
  r.wait(450); r.host.execute(prepare); await tick();
  assert.equal(sends, 0); assert.equal(r.timers.size, 1);
  ready = false; r.at(450); [...r.timers.values()][0].fn();
  assert.equal(sends, 0);
  assert.deepEqual(r.events.at(-1), ['failed', token, 'timedOut']);
  r.host.dispose();
});

test('a dispatch admission wait retains its original algo owner', async () => {
  for (const changed of [false, true]) {
    let owner = 7, resume, sends = 0;
    const r = rig(() => ({ bind: () => ({
      ready: () => true,
      admitDispatch(callback) { return new Promise((resolve) => { resume = () => { callback(); resolve(); }; }); },
      dispatch() { sends++; return new Promise(() => {}); },
    }) }));
    Object.assign(r.host.engine, {
      algoStart() {}, algoStartOwned() {}, algoRunning: () => true, algoDeadline: () => undefined,
    });
    r.host.algoStart('acct', { ownerId: 'A', generation: 7 }, () => owner === 7);
    r.host.execute(prepare);
    await tick();
    assert.equal(typeof resume, 'function');
    assert.equal(sends, 0);
    if (changed) owner = 8;
    resume();
    await tick();
    assert.equal(sends, changed ? 0 : 1);
    assert.equal(r.events.filter(([kind]) => kind === 'claim').length, changed ? 0 : 1);
    assert.equal(r.host.dead, changed);
    if (changed) assert.equal(r.host.managedHttp.resources.size, 0);
    r.host.dispose();
  }
});

test('replacement hosts never route retired preparation or pacing work into the new owner', async () => {
  for (const phase of ['prepare', 'wake']) {
    let finishA, wakeA, sendsA = 0, sendsB = 0, cancelled = 0;
    const preparedA = { bind: () => ({ ready: () => true, dispatch() { sendsA++; return new Promise(() => {}); } }), cancel() { cancelled++; } };
    const a = rig(phase === 'prepare' ? () => new Promise((resolve) => { finishA = resolve; }) : () => preparedA);
    if (phase === 'wake') a.wait(450);
    a.host.execute(prepare);
    await tick();
    if (phase === 'wake') wakeA = [...a.timers.values()][0].fn;
    a.host.dispose();
    const oldEvents = a.events.length;

    // Even equal token strings from separate module namespaces stay host-local.
    const b = rig(() => ({ bind: () => ({ ready: () => true, dispatch() { sendsB++; return new Promise(() => {}); } }) }));
    assert.notEqual(a.host.engine, b.host.engine);
    b.host.execute(prepare);
    await tick();
    assert.equal(sendsB, 1, 'correct-owner dispatch control');
    const currentEvents = b.events.length;
    if (phase === 'prepare') finishA(preparedA);
    else { a.at(450); wakeA(); }
    await tick();
    assert.equal(sendsA, 0);
    assert.equal(sendsB, 1);
    assert.equal(a.events.length, oldEvents);
    assert.equal(b.events.length, currentEvents);
    assert.equal(cancelled, 1);
    assert.equal(a.host.managedHttp.resources.size, 0);
    assert.equal(b.host.managedHttp.resources.size, 1);
    b.host.dispose();
  }
});

test('an always-unready provider settles once without a reprepare microtask loop', async () => {
  let prepared = 0;
  const r = rig(() => { prepared++; return { bind: () => ({ ready: () => false, dispatch() { assert.fail('unready'); } }) }; });
  // Faithful engine policy: only stale signals request another preparation.
  r.host.engine.httpPreparationFailed = (value, code) => {
    r.events.push(['failed', value, code]);
    return code === 'stale' ? JSON.stringify([prepare]) : '';
  };
  r.host.execute(prepare); await tick();
  assert.equal(prepared, 1);
  assert.deepEqual(r.events, [['prepared', token, '1'], ['failed', token, 'timedOut']]);
  assert.equal(r.host.managedHttp.resources.size, 0);
  r.host.dispose();
});

test('unsupported custom transport and bind failures never call legacy request or claim', async () => {
  for (const provider of [undefined, () => ({ bind() { throw new Error('private transport detail'); } })]) {
    const r = rig(provider); r.host.execute(prepare); await tick();
    assert.deepEqual(r.events.at(-1), ['failed', token, provider ? 'invalid' : 'unsupported']);
    assert.equal(r.events.filter(([kind]) => kind === 'claim').length, 0);
    assert.equal(r.host.managedHttp.resources.size, 0);
    r.host.dispose();
  }
});

test('a bind refusal reports its class and redacted message, still as an invalid preparation', async () => {
  const sig = 'ab'.repeat(80);
  const refusal = Object.assign(new Error(`[lighter] refused: signed request to the public proxy (/api/v1/nextNonce?account_index=281474976710655&auth=1700000000:281474976710655:3:${sig}) authorization: 1700000000:12345:3:${sig} nonce=987654321 key=0x${'cd'.repeat(20)}`), { name: 'SignedPublicProxyRefusal', code: 'HTTP_PREPARATION_INVALID' });
  for (const [thrown, expected] of [
    [refusal, /^SignedPublicProxyRefusal: \[lighter\] refused: signed request to the public proxy \(\/api\/v1\/nextNonce\?:query authorization: :redacted /],
    [new TypeError("Failed to execute 'fetch': Invalid header value"), /^TypeError: Failed to execute 'fetch': Invalid header value$/],
    [new HttpPreparationError('invalid'), undefined],
  ]) {
    const r = rig(() => ({ bind() { throw thrown; } }));
    const calls = [];
    r.host.engine.httpPreparationFailed = (...args) => { calls.push(args); return ''; };
    r.host.execute(prepare); await tick();
    assert.equal(calls.length, 1);
    const [value, code, , detail] = calls[0];
    assert.equal(value, token);
    assert.equal(code, 'invalid');
    if (expected === undefined) assert.equal(calls[0].length, 3);
    else {
      assert.match(detail, expected);
      assert.ok(detail.length <= 230);
      assert.doesNotMatch(detail, /abab|cdcd|281474976710655|12345|987654321|1700000000/);
    }
    assert.equal(r.events.filter(([kind]) => kind === 'claim').length, 0);
    r.host.dispose();
  }
});

test('cancelled preparation completion cannot replace live resources or call engine', async () => {
  let finish, closed = 0, signal;
  const r = rig((request) => { signal = request.signal; return new Promise((resolve) => { finish = resolve; }); });
  r.host.execute(prepare); r.host.execute(cancel);
  assert.equal(signal.aborted, true);
  finish({ bind() { throw new Error('must not bind'); }, cancel() { closed++; } });
  await tick();
  assert.deepEqual(r.events, []); assert.equal(closed, 1);
  r.host.dispose();
});

test('cancellation during body delivery stops same response and later callbacks', async () => {
  let r, closed = false, pulledAgain = false;
  r = rig(() => ({ bind: () => ({ ready: () => true, dispatch: () => Promise.resolve({ status: 200, body: (async function* () { try { yield new Uint8Array([1]); pulledAgain = true; await new Promise(() => {}); } finally { closed = true; } })() }) }) }));
  r.host.engine.httpChunk = () => { r.events.push(['chunk']); return JSON.stringify([cancel]); };
  r.host.execute(prepare); await tick();
  assert.equal(r.events.filter(([kind]) => kind === 'chunk').length, 1);
  assert.equal(r.events.filter(([kind]) => kind === 'end').length, 0);
  assert.equal(r.host.managedHttp.resources.size, 0);
  assert.equal(pulledAgain, false, 'retirement must not pull another potentially hung chunk');
  assert.equal(closed, true, 'retirement closes the body iterator');
  r.host.dispose();
});

test('throwing post-handoff diagnostics cannot strand a rejected response or become pre-send failure', async () => {
  const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch() { r.events.push(['send']); return Promise.reject(new Error('private transport failure')); } }) }));
  r.host.engine.prepareDispatch = () => JSON.stringify([{ op: 'event', level: 'warn', code: 'fixture', message: 'diagnostic' }]);
  r.host.handlers.onEvent = () => { throw new Error('consumer failure'); };
  r.host.handlers.onLog = () => { throw new Error('consumer logger failure'); };
  r.host.execute(prepare); await tick();
  assert.deepEqual(r.events, [['prepared', token, '1'], ['claim', permit, 0], ['send'], ['httpFailed']]);
  assert.equal(r.host.managedHttp.resources.size, 0);
  r.host.dispose();
});

test('only the marked proxy refusal settles as unsent, once; anything else stays unconfirmed', async () => {
  const refusal = (code) => Object.assign(new Error('Tealstreet proxy refused our proxy authorization'), code && { code });
  const getter = Object.defineProperty(refusal(), 'code', { get() { throw new Error('hostile'); } });
  for (const [error, exported, settled] of [
    [refusal('PROXY_AUTHORIZATION_REFUSED'), true, 'httpProxyRefused'],
    [refusal('PROXY_AUTHORIZATION_REFUSED'), false, 'httpFailed'],
    [refusal(), true, 'httpFailed'],
    [getter, true, 'httpFailed'],
  ]) {
    const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch() { r.events.push(['send']); return Promise.reject(error); } }) }));
    if (exported) r.host.engine.httpProxyRefused = () => { r.events.push(['httpProxyRefused']); return JSON.stringify([cancel]); };
    r.host.execute(prepare); await tick();
    assert.deepEqual(r.events.map(([kind]) => kind), ['prepared', 'claim', 'send', 'drain', settled]);
    assert.equal(r.host.managedHttp.resources.size, 0);
    r.host.dispose();
  }
});

test('managed retirement aborts the exact primitive provider and ignores its late result', async () => {
  let finish, signal;
  const events = [], timers = new Map();
  const host = new EngineHost({ useExternalSigner() {}, signed() { events.push('signed'); return ''; }, signFailed() { events.push('failed'); return ''; } }, {
    now: () => 0, setTimeout(fn) { timers.set(1, fn); return 1; }, clearTimeout(id) { timers.delete(id); },
  }, {}, { signer: (_, context) => { signal = context.signal; return new Promise((resolve) => { finish = resolve; }); } });
  host.execute({ op: 'sign', attempt: 7, work: { receipt: {}, context: {}, operations: [{ kind: 'present', key: 'fixture' }] }, timeoutMs: 1000 });
  await tick(); assert.equal(signal.aborted, false); assert.equal(host.primitiveSignings.size, 1);
  host.execute({ ...cancel, signing: 7 });
  assert.equal(signal.aborted, true); assert.equal(host.primitiveSignings.size, 0); assert.equal(timers.size, 0);
  finish({ receipt: {}, values: [[1]] }); await tick();
  assert.deepEqual(events, []);
  host.dispose();
});

test('a delayed sign action cannot restart a provider after engine retirement', async () => {
  let calls = 0;
  const host = new EngineHost({ useExternalSigner() {}, signingPending: () => false }, {
    now: () => 0, setTimeout() { assert.fail('no retired timer'); }, clearTimeout() {},
  }, {}, { signer: () => { calls++; return { values: [], receipt: {} }; } });
  host.execute({ op: 'sign', attempt: 7, work: { receipt: {}, operations: [] }, timeoutMs: 1000 });
  await tick(); assert.equal(calls, 0); assert.equal(host.primitiveSignings.size, 0); host.dispose();
});

test('default fetch validates before handoff and invokes fetch synchronously exactly once', async () => {
  const calls = [];
  let handedOff = 0;
  const request = { ...packet, headers: {}, signal: new AbortController().signal, onHttpHandoff() { handedOff++; } };
  const prepared = prepareFetch(request, (value) => { calls.push(value); return Promise.resolve(new Response('ok')); });
  assert.throws(() => prepared.bind({ ...request, url: 'https://other.test/read' }), /mismatch/);
  assert.equal(calls.length, 0);
  const bound = prepared.bind(request);
  assert.equal(bound.ready(), true); assert.equal(calls.length, 0);
  assert.equal(handedOff, 0);
  const response = bound.dispatch(); assert.equal(calls.length, 1); assert.equal(bound.ready(), false);
  assert.equal(handedOff, 1);
  assert.throws(() => bound.dispatch());
  assert.equal((await response).status, 200);
  assert.equal(typeof nativeTransport().prepareHttp, 'function');
});

test('a nonce-stale final Claim sends nothing and drains cancel before fresh preparation', async () => {
  const repairedToken = 'p2:1:7:18446744073709551615:2';
  const repairedPermit = 'r2:1:7:18446744073709551615:2:2';
  const repairedPrepare = { ...prepare, preparation: repairedToken };
  const repairedBind = { ...bind, preparation: repairedToken, permit: repairedPermit };
  const events = [];
  let needsRepair = false;
  const engine = {
    httpPreparationPending: () => true,
    httpPrepared(value) {
      events.push(['prepared', value]);
      return JSON.stringify([value === token ? bind : repairedBind]);
    },
    httpPreparationFailed() { assert.fail('Stale Claim is settled only by the engine repair'); },
    httpClaim(value) {
      events.push(['claim', value]);
      if (value === permit) { needsRepair = true; return JSON.stringify({ status: 'denied' }); }
      assert.equal(value, repairedPermit);
      return JSON.stringify({ status: 'released' });
    },
    prepareDispatch() {
      events.push(['drain']);
      if (!needsRepair) return '';
      needsRepair = false;
      return JSON.stringify([cancel, repairedPrepare]);
    },
  };
  const host = new EngineHost(engine, {
    now: () => 1000,
    request() { assert.fail('no raw fallback'); },
    prepareHttp() {
      events.push(['prepare']);
      return { bind() {
        return { ready: () => true, dispatch() {
          events.push(['send']);
          return new Promise(() => {});
        } };
      } };
    },
    setTimeout() { assert.fail('nonce repair has no transport retry timer'); },
    clearTimeout() {},
  });
  host.execute(prepare); await tick();
  assert.deepEqual(events, [
    ['prepare'], ['prepared', token], ['claim', permit], ['drain'],
    ['prepare'], ['prepared', repairedToken], ['claim', repairedPermit], ['send'], ['drain'],
  ]);
  assert.equal(host.managedHttp.resources.size, 1);
  host.dispose();
  assert.equal(host.managedHttp.resources.size, 0);
});


test('shared admission completes before claim and keeps claim/send synchronous, including pacing wakes', async () => {
  let release;
  let r;
  r = rig(() => ({ bind: () => ({
    ready: () => true,
    admitDispatch(handoff) { r.events.push(['admission']); return new Promise((resolve) => { release = () => { handoff(); resolve(); }; }); },
    dispatch() { r.events.push(['send']); return new Promise(() => {}); },
  }) }));
  r.wait(450);
  r.host.execute(prepare); await tick();
  assert.deepEqual(r.events, [['prepared', token, '1'], ['admission']]);
  release(); await tick();
  assert.equal(r.events.filter(([kind]) => kind === 'send').length, 0);
  r.at(450); [...r.timers.values()][0].fn();
  assert.deepEqual(r.events.at(-1), ['admission']);
  release();
  assert.deepEqual(r.events.slice(-3), [['claim', permit, 450], ['send'], ['drain']]);
  r.host.dispose();
});

test('a shared pause refuses before claim and cancellation prevents late admission from sending', async () => {
  for (const cancelled of [false, true]) {
    let release;
    const r = rig(() => ({ bind: () => ({
      ready: () => true,
      admitDispatch(handoff) { return new Promise((resolve, reject) => { release = () => {
        if (cancelled) { handoff(); resolve(); }
        else reject(new HttpPreparationError('timedOut'));
      }; }); },
      dispatch() { assert.fail('refused or cancelled read sent'); },
    }) }));
    r.host.execute(prepare); await tick();
    if (cancelled) r.host.execute(cancel);
    release(); await tick();
    assert.equal(r.events.filter(([kind]) => kind === 'claim').length, 0);
    if (!cancelled) assert.deepEqual(r.events.at(-1), ['failed', token, 'timedOut']);
    assert.equal(r.host.managedHttp.resources.size, 0);
    r.host.dispose();
  }
});

test('a native deadline cancellation names the exact pending endpoint without signed material', async () => {
  const r = rig(() => new Promise(() => {}));
  const failures = [];
  r.host.handlers.onEvent = (event) => failures.push(event);
  const request = { ...packet, method: 'GET', url: 'https://api.bybit.com/v5/market/instruments-info?apiKey=SECRET&signature=SECRET#SECRET' };
  r.host.execute({ ...prepare, requestClass: 0, packet: request });
  r.at(1000);
  r.host.run(JSON.stringify([
    { op: 'event', level: 'error', code: 'request.failed', message: 'HTTP request timed out', fields: { httpTimeoutRequest: '7' } }, cancel,
  ]));
  r.host.execute(cancel);
  assert.equal(failures.filter((event) => event.code === 'http.request_failed').length, 1);
  // Keep the original exact timeout/endpoint contract, adding only the new closed fields.
  assert.deepEqual(failures[0].fields, { method: 'GET', path: '/v5/market/instruments-info', kind: 'timeout', phase: 'preparing', requestClass: 'discovery', budgetMs: 1000, elapsedMs: 1000,
    preparation_stage: 'route_resolve', error_name: 'other', route_kind: 'unknown', budget_wait_ms: 0, prepare_ms: 1000 });
  assert.match(failures[0].message, /class=discovery budget=1000ms elapsed=1000ms/);
  assert.match(failures[1].message, /class=discovery budget=1000ms elapsed=1000ms/);
  assert.doesNotMatch(JSON.stringify(failures), /SECRET|api\.bybit|signature|apiKey/);
  r.host.dispose();
});

test('released transport failure templates dynamic path segments and preserves ordinary engine failure', async () => {
  const r = rig(() => ({ bind: () => ({ ready: () => true, dispatch: () => Promise.reject(new Error('SECRET')) }) }));
  const failures = [];
  r.host.handlers.onEvent = (event) => failures.push(event);
  const actual = { ...packet, url: 'https://venue.test/api/v1/orders/SECRET?sign=SECRET' };
  r.host.engine.httpPrepared = () => JSON.stringify([{ ...bind, packet: actual }]);
  r.host.execute(prepare);
  await tick();
  assert.equal(failures.length, 1);
  // Retain the original transport-failure and redacted-path assertion plus the closed facts.
  assert.deepEqual(failures[0].fields, { method: 'POST', path: '/api/v1/orders/:segment', kind: 'network', phase: 'released',
    preparation_stage: 'sent', error_name: 'error', route_kind: 'unknown', budget_wait_ms: 0, prepare_ms: 0 });
  assert.equal(r.events.filter(([name]) => name === 'httpFailed').length, 1);
  assert.doesNotMatch(JSON.stringify(failures), /SECRET|venue\.test|sign=/);
  r.host.dispose();
});

test('ordinary cancellation and disposal emit no request-failure diagnostic', async () => {
  const r = rig(() => new Promise(() => {}));
  const failures = [];
  r.host.handlers.onEvent = (event) => failures.push(event);
  r.host.execute(prepare); r.at(999); r.host.execute(cancel);
  r.host.execute(prepare); r.at(5000); r.host.dispose();
  assert.deepEqual(failures, []);
});

test('deadline context precedes a generic failure in the native timer action batch', async () => {
  const r = rig(() => new Promise(() => {}));
  const events = [];
  r.host.handlers.onEvent = (event) => events.push(event);
  r.host.execute(prepare);
  r.at(1000);
  r.host.run(JSON.stringify([
    { op: 'event', level: 'error', code: 'request.failed', message: 'HTTP request timed out', fields: { httpTimeoutRequest: '7' } }, cancel,
  ]));
  assert.deepEqual(events.map((event) => event.code), ['http.request_failed', 'request.failed']);
  r.host.dispose();
});

test('late provider answers and broken diagnostic observers cannot alter cleanup or failure delivery', async () => {
  let complete;
  const r = rig(() => new Promise((resolve) => { complete = resolve; }));
  r.host.handlers.onEvent = (event) => { if (event.code === 'http.request_failed') throw new Error('observer failed'); };
  r.host.execute(prepare);
  r.at(1000); r.host.run(JSON.stringify([{ op: 'event', level: 'debug', code: 'request.failed', fields: { httpTimeoutRequest: '7' } }, cancel]));
  let cleaned = 0;
  complete({ cancel: () => cleaned++ }); await tick();
  assert.equal(cleaned, 1);
  assert.equal(r.host.managedHttp.resources.size, 0);
  assert.equal(r.events.some(([name]) => name === 'claim'), false);
  r.host.dispose();
});

for (const [code, label] of ['discovery', 'orderRead', 'orderWrite', 'history', 'read'].entries()) {
  test(`copies compact class ${code} (${label}) into preparation without changing the signed packet`, async () => {
    let seen, bound;
    const r = rig(async request => {
      seen = request;
      return { bind(packet) { bound = packet; return { ready: () => true, dispatch: () => new Promise(() => {}) }; } };
    });
    r.host.execute({ ...prepare, requestClass: code }); await tick();
    assert.equal(seen.requestClass, label);
    assert.equal(seen.timeoutMs, 1000);
    assert.equal(bound.url, packet.url);
    assert.equal(bound.body, packet.body);
    assert.equal(bound.requestClass, undefined);
    r.host.dispose();
  });
}


for (const [nativeClass, expected] of [[undefined, 'normal'], [0, 'normal'], [1, 'critical'], [2, 'bulk'], [3, 'reconciliation'], [99, 'normal']]) {
  test(`managed preparation carries the closed native read class ${nativeClass}`, async () => {
    const seen = [];
    const r = rig((prepared) => {
      seen.push(prepared.readClass);
      assert.deepEqual(prepared.headers, {});
      assert.equal(prepared.body, '{}');
      return {bind(bound) {
        seen.push(bound.readClass);
        return {ready: () => true, dispatch: () => Promise.resolve({status: 200, body: new Uint8Array()})};
      }};
    });
    if (nativeClass !== undefined) r.host.engine.httpReadClass = (request) => {
      assert.equal(request, 7);
      return nativeClass;
    };
    r.host.execute(prepare);
    await tick();
    assert.deepEqual(seen, [expected, expected]);
    assert.equal(r.events.filter(([kind]) => kind === 'claim').length, 1);
    r.host.dispose();
  });
}

// Pin both complete ABIs together: admission priority never selects a deadline.
for (const [priorityCode, readClass] of ['normal', 'critical', 'bulk', 'reconciliation'].entries()) {
  for (const [budgetCode, requestClass] of ['discovery', 'orderRead', 'orderWrite', 'history', 'read'].entries()) {
    test(`admission ${priorityCode}=${readClass} and deadline ${budgetCode}=${requestClass} retain independent codes`, async () => {
      let seen, bound;
      const r = rig(request => {
        seen = request;
        return { bind(packet) { bound = packet; return { ready: () => true, dispatch: () => new Promise(() => {}) }; } };
      });
      r.host.engine.httpReadClass = id => { assert.equal(id, 7); return priorityCode; };
      r.host.execute({ ...prepare, requestClass: budgetCode }); await tick();
      assert.equal(seen.readClass, readClass);
      assert.equal(bound.readClass, readClass);
      assert.equal(seen.requestClass, requestClass);
      assert.equal(seen.timeoutMs, packet.timeoutMs);
      assert.equal(bound.body, packet.body);
      assert.equal(bound.requestClass, undefined);
      r.host.dispose();
    });
  }
}

for (const phase of ['prepare', 'admission']) {
  test(`proven info admission expiry during ${phase} retains timeout and never claims or sends`, async () => {
    const error = new HttpPreparationError('timedOut', 'info_admission');
    const r = rig(() => {
      if (phase === 'prepare') throw error;
      return { bind: () => ({ ready: () => true,
        admitDispatch: () => Promise.reject(error),
        dispatch() { assert.fail('admission refusal sent'); },
      }) };
    });
    const events = [];
    r.host.handlers.onEvent = (event) => events.push(event);
    r.host.execute(prepare); await tick();
    assert.equal(error.code, 'HTTP_PREPARATION_TIMED_OUT');
    assert.equal(error.cause, 'info_admission');
    assert.equal(error.message, 'HTTP admission deadline expired');
    assert.deepEqual(r.events.filter(([kind]) => kind === 'failed'), [['failed', token, 'infoAdmissionTimedOut']]);
    assert.equal(r.events.some(([kind]) => kind === 'claim' || kind === 'httpFailed'), false);
    assert.equal(events.length, 1);
    assert.equal(events[0].message, 'HTTP admission deadline expired');
    assert.equal(events[0].fields.kind, 'timeout');
    assert.equal(events[0].fields.cause, 'info_admission');
    assert.equal(events[0].fields.phase, phase === 'prepare' ? 'preparing' : 'bound');
    assert.equal(r.host.managedHttp.resources.size, 0);
    r.host.dispose();
  });
}

// AGT-299: the refusal carries the queue and budget state, but only closed labels and bounded counts.
test('an info admission refusal reports its closed admission state and drops anything else', async () => {
  const error = new HttpPreparationError('timedOut', 'info_admission');
  Object.defineProperty(error, 'admission', { value: {
    info_weight: 26, info_read_class: 'bulk', info_admission_stage: 'dispatch', info_queue_depth: 39,
    info_queue_ahead: 38, info_debt_ms: 47_999.6, info_pause_ms: 0, info_generation_changed: false,
    info_spend_window_ms: 60_000, info_spend_truncated: false,
    info_spend_1_owner: 'account-worker', info_spend_1_class: 'reconciliation', info_spend_1_ms: 30_000,
    info_spend_1_count: 25, info_spend_1_weight: 500, info_spend_1_engines: 2,
    info_spend_2_owner: 'SECRET', info_spend_2_class: 'PRIVATE', info_spend_2_ms: NaN,
    info_spend_4_owner: 'public-only', info_spend_4_ms: 12,
    info_storage: 'fallback', info_key: 'https://api.hyperliquid.xyz|PRIVATE', info_debt_label: 'SECRET',
  } });
  const r = rig(() => { throw error; });
  const events = [];
  r.host.handlers.onEvent = (event) => events.push(event);
  r.host.execute(prepare); await tick();
  const { fields } = events[0];
  assert.deepEqual(
    Object.fromEntries(Object.entries(fields).filter(([name]) => name.startsWith('info_'))),
    { info_weight: 26, info_read_class: 'bulk', info_admission_stage: 'dispatch', info_queue_depth: 39,
      info_queue_ahead: 38, info_debt_ms: 47_999, info_pause_ms: 0, info_generation_changed: false,
      info_storage: 'fallback', info_spend_window_ms: 60_000, info_spend_truncated: false,
      info_spend_1_owner: 'account-worker', info_spend_1_class: 'reconciliation', info_spend_1_ms: 30_000,
      info_spend_1_count: 25, info_spend_1_weight: 500, info_spend_1_engines: 2 },
  );
  assert.doesNotMatch(JSON.stringify(events), /PRIVATE|SECRET/);
  r.host.dispose();
});

test('admission state on a generic timeout is never reported', async () => {
  const error = new HttpPreparationError('timedOut');
  Object.defineProperty(error, 'admission', { value: { info_weight: 26 } });
  const r = rig(() => { throw error; });
  const events = [];
  r.host.handlers.onEvent = (event) => events.push(event);
  r.host.execute(prepare); await tick();
  assert.equal(events[0].fields.info_weight, undefined);
  r.host.dispose();
});

test('generic readiness expiry and untrusted admission labels keep the transport diagnosis', async () => {
  for (const cause of [undefined, 'PRIVATE https://venue.invalid?signature=SECRET']) {
    const error = new HttpPreparationError('timedOut', cause);
    const r = rig(() => { throw error; });
    const events = [];
    r.host.handlers.onEvent = (event) => events.push(event);
    r.host.execute(prepare); await tick();
    assert.equal(error.message, 'Relay or network request timed out');
    assert.equal(error.cause, undefined);
    assert.deepEqual(r.events, [['failed', token, 'timedOut']]);
    assert.equal(events[0].fields.cause, undefined);
    assert.doesNotMatch(JSON.stringify(events), /PRIVATE|SECRET|venue.invalid/);
    r.host.dispose();
  }
});

test('admission marker accessors are not invoked or serialized', async () => {
  let reads = 0;
  const error = new HttpPreparationError('timedOut');
  Object.defineProperty(error, 'cause', { get() { reads++; throw new Error('PRIVATE'); } });
  const r = rig(() => { throw error; });
  r.host.execute(prepare); await tick();
  assert.equal(reads, 0);
  assert.deepEqual(r.events, [['failed', token, 'timedOut']]);
  r.host.dispose();
});

test('an admission-looking error after handoff keeps the post-release failure path', async () => {
  const r = rig(() => ({ bind: () => ({ ready: () => true,
    dispatch() { throw new HttpPreparationError('timedOut', 'info_admission'); },
  }) }));
  r.host.execute(prepare); await tick();
  assert.equal(r.events.filter(([kind]) => kind === 'claim').length, 1);
  assert.equal(r.events.filter(([kind]) => kind === 'httpFailed').length, 1);
  assert.equal(r.events.some(([kind]) => kind === 'failed'), false);
  r.host.dispose();
});

for (const [stage, route] of [['route_resolve', 'direct'], ['proxy_token', 'proxy'], ['tunnel', 'tunnel'], ['budget_wait', 'direct']]) {
  test(`preparation diagnostics retain ${stage}/${route} without provider text`, async () => {
    const r = rig(async (request) => {
      request.onPreparationStage?.('route_resolve', route);
      r.at(5); request.onPreparationStage?.('budget_wait', route);
      r.at(17); request.onPreparationStage?.(stage, route);
      r.at(20); throw new SyntaxError('PRIVATE_INPUT apiKey=PRIVATE_KEY');
    });
    const events = [];
    r.host.handlers.onEvent = event => events.push(event);
    r.host.execute(prepare); await tick();
    assert.deepEqual(r.events, [['failed', token, 'network']]);
    const fields = events[0].fields;
    assert.equal(fields.preparation_stage, stage);
    assert.equal(fields.error_name, 'syntax_error');
    assert.equal(fields.route_kind, route);
    assert.equal(fields.budget_wait_ms, stage === 'budget_wait' ? 15 : 12);
    assert.equal(fields.prepare_ms, stage === 'budget_wait' ? 5 : 8);
    assert.doesNotMatch(JSON.stringify(events), /PRIVATE_INPUT|PRIVATE_KEY/);
    r.host.dispose();
  });
}

test('transport failure name is closed and wire time is not preparation time', async () => {
  let reject;
  const r = rig(request => {
    request.onPreparationStage?.('transport_prepare', 'direct');
    r.at(7);
    return { bind: () => ({ ready: () => true, dispatch: () => new Promise((_, fail) => { reject = fail; }) }) };
  });
  const events = [];
  r.host.handlers.onEvent = event => events.push(event);
  r.host.execute(prepare); await tick();
  r.at(1000); reject(Object.assign(new Error('PRIVATE_ERROR'), { name: 'PRIVATE_NAME' })); await tick();
  assert.equal(events[0].fields.error_name, 'other');
  assert.equal(events[0].fields.route_kind, 'direct');
  assert.equal(events[0].fields.prepare_ms, 7);
  assert.equal(events[0].fields.budget_wait_ms, 0);
  assert.doesNotMatch(JSON.stringify(events), /PRIVATE_ERROR|PRIVATE_NAME/);
  r.host.dispose();
});


test('async dispatch admission preserves the underlying name behind preparationReason', async () => {
  const r = rig(request => ({ bind: () => ({ ready: () => true,
    admitDispatch() { request.onPreparationStage?.('budget_wait', 'direct'); return Promise.reject(new SyntaxError('PRIVATE_INPUT')); },
    dispatch() { assert.fail('local refusal sent'); },
  }) }));
  const events = [];
  r.host.handlers.onEvent = event => events.push(event);
  r.host.execute(prepare); await tick();
  assert.deepEqual(r.events, [['prepared', token, '1'], ['failed', token, 'invalid']]);
  assert.equal(events[0].fields.error_name, 'syntax_error');
  assert.equal(events[0].fields.preparation_stage, 'budget_wait');
  assert.doesNotMatch(JSON.stringify(events), /PRIVATE_INPUT/);
  r.host.dispose();
});

test('late or unrecognized observations cannot revive resources or disclose labels', async () => {
  let observe;
  const r = rig(request => { observe = request.onPreparationStage; return new Promise(() => {}); });
  const events = [];
  r.host.handlers.onEvent = event => events.push(event);
  r.host.execute(prepare);
  observe('PRIVATE_STAGE', 'PRIVATE_ROUTE');
  r.host.managedHttp.fail(token, r.host.managedHttp.resources.get(token), 'network');
  assert.equal(events[0].fields.preparation_stage, 'route_resolve');
  assert.equal(events[0].fields.route_kind, 'unknown');
  observe('budget_wait', 'direct');
  assert.equal(r.host.managedHttp.resources.size, 0);
  assert.equal(events.length, 1);
  assert.doesNotMatch(JSON.stringify(events), /PRIVATE_STAGE|PRIVATE_ROUTE/);
  r.host.dispose();
});

test('error-name descriptor reentry cannot settle a retired preparation', async () => {
  const r = rig(() => new Promise(() => {}));
  r.host.execute(prepare);
  const resource = r.host.managedHttp.resources.get(token);
  const error = new Proxy({}, { getOwnPropertyDescriptor() { r.host.managedHttp.cancel(token); return undefined; } });
  r.host.managedHttp.fail(token, resource, 'network', error);
  assert.equal(r.host.managedHttp.resources.size, 0);
  assert.deepEqual(r.events, []);
  r.host.dispose();
});


test('bounded native HTTP refuses a drained packet and late preparation, but sends before expiry', async () => {
  for (const stage of ['drained', 'preparing', 'ready']) {
    let resolve, sent = 0, cancelled = 0;
    const prepared = {
      bind: () => ({ ready: () => true, dispatch() { sent++; return Promise.resolve({ status: 200, body: new Uint8Array() }); } }),
      cancel() { cancelled++; },
    };
    const r = rig(() => stage === 'preparing' ? new Promise((done) => { resolve = done; }) : prepared);
    r.at(stage === 'drained' ? 51 : 1);
    r.host.execute({ op: 'http', ...packet, deadlineMs: 51 });
    await tick();
    if (stage === 'preparing') { r.at(51); resolve(prepared); await tick(); }
    assert.equal(sent, stage === 'ready' ? 1 : 0);
    assert.equal(r.events.some((event) => event[0] === 'httpFailed'), stage !== 'ready');
    if (stage !== 'drained') assert.equal(cancelled, 1);
    r.host.dispose();
  }
});

test('bounded native proof reads preserve secondary preparation intent', async () => {
  for (const route of [undefined, 'primary', 'secondary']) {
    let sent = 0;
    const r = rig((request) => {
      assert.equal(request.route, route);
      assert.equal(request.intent, route === 'secondary' ? 'secondary' : undefined);
      if (request.route === 'secondary' && request.intent !== 'secondary') throw new Error('wrong read egress');
      return { bind: () => ({ ready: () => true, dispatch() {
        sent++; return Promise.resolve({ status: 200, body: new Uint8Array() });
      } }) };
    });
    r.host.execute({ op: 'http', ...packet, method: 'GET', route, deadlineMs: 51 });
    await tick();
    assert.equal(sent, 1);
    assert.equal(r.events.some(([kind]) => kind === 'httpFailed'), false);
    r.host.dispose();
  }
});

test('fetch validation failures never emit handoff observations and throwing observers cannot change fetch', async () => {
  const fetcher = () => Promise.resolve(new Response('ok'));
  let handoffs = 0;
  const invalid = { ...packet, headers: { 'invalid header': 'fixture' }, onHttpHandoff() { handoffs++; } };
  assert.throws(() => prepareFetch(invalid, fetcher).bind(invalid));
  assert.equal(handoffs, 0);
  const valid = { ...packet, headers: {}, onHttpHandoff() { throw new Error('observer'); } };
  assert.equal((await prepareFetch(valid, fetcher).bind(valid).dispatch()).status, 200);
});

test('a rejected async handoff observer is isolated without delaying fetch', async () => {
  let invoked = 0;
  const request = { ...packet, headers: {}, onHttpHandoff: async () => { invoked++; throw new Error('observer rejected'); } };
  const bound = prepareFetch(request, () => Promise.resolve(new Response('ok'))).bind(request);
  const response = bound.dispatch();
  assert.equal(invoked, 1);
  assert.equal((await response).status, 200);
  await new Promise(resolve => setImmediate(resolve));
});
