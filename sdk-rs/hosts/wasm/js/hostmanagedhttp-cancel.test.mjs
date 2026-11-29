import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost, ENGINE_CANCEL_REASON } from './host.mjs';
import { prepareFetch } from './managed-http.mjs';

const tick = async () => { for (let i = 0; i < 30; i++) await Promise.resolve(); };
const settle = () => new Promise((resolve) => setImmediate(resolve));
const token = 'p2:1:7:18446744073709551615:1';
const permit = 'r2:1:7:18446744073709551615:1:1';
const packet = { request: 7, method: 'GET', url: 'https://venue.test/read', headers: [], timeoutMs: 1000 };
const prepare = { op: 'managedHttp', phase: 'prepare', preparation: token, intent: 'public', packet };
const bind = { op: 'managedHttp', phase: 'bind', preparation: token, permit, packet };
const cancel = { op: 'managedHttp', phase: 'cancel', preparation: token };

// Records rejections nobody handled, so a leak fails the test that caused it.
async function unhandledDuring(work) {
  const leaked = [];
  const record = (reason) => leaked.push(reason);
  process.on('unhandledRejection', record);
  try { await work(); await settle(); await settle(); }
  finally { process.off('unhandledRejection', record); }
  return leaked;
}

// The real fetch transport, with fetch replaced by one that follows its signal like a browser.
function fetchRig(fetcher) {
  const events = [];
  const engine = {
    httpPreparationPending: (value) => value === token,
    httpPrepared() { events.push('prepared'); return JSON.stringify([bind]); },
    httpPreparationFailed(_, code) { events.push(`failed:${code}`); return ''; },
    httpClaim() { return JSON.stringify({ status: 'released' }); },
    prepareDispatch() { return ''; },
    httpStart() { events.push('start'); return ''; },
    httpChunk() { events.push('chunk'); return ''; },
    httpEnd() { events.push('end'); return JSON.stringify([cancel]); },
    httpFailed(_, message) { events.push(`httpFailed:${message}`); return JSON.stringify([cancel]); },
  };
  const transport = {
    now: () => Date.now(),
    prepareHttp: (request) => prepareFetch(request, fetcher),
    request() { assert.fail('no legacy request'); },
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (id) => clearTimeout(id),
  };
  return { host: new EngineHost(engine, transport), events };
}

const abortable = (init) => new Promise((_, reject) => {
  init.signal.addEventListener('abort', () => reject(init.signal.reason), { once: true });
});

test('an engine cancel aborts in-flight fetch with the typed engine reason', async () => {
  let init;
  const r = fetchRig((_, value) => { init = value; return abortable(value); });
  const leaked = await unhandledDuring(async () => {
    r.host.execute(prepare); await tick();
    assert.equal(init.signal.aborted, false);
    r.host.execute(cancel);
    await tick();
  });
  assert.equal(init.signal.aborted, true);
  const reason = init.signal.reason;
  assert.equal(reason instanceof DOMException, true);
  assert.equal(reason.name, 'AbortError');
  assert.equal(reason.message, 'HTTP request cancelled by the engine');
  assert.deepEqual(leaked, []);
  r.host.dispose();
});

test('the engine cancel reason is a fresh AbortError each time', () => {
  const first = ENGINE_CANCEL_REASON();
  assert.notEqual(first, ENGINE_CANCEL_REASON());
  assert.equal(first.name, 'AbortError');
  assert.equal(first.message, 'HTTP request cancelled by the engine');
});

test('cancelling a primitive signing with its preparation uses the typed engine reason', async () => {
  let signal;
  const timers = new Map();
  const host = new EngineHost({ useExternalSigner() {}, signed: () => '', signFailed: () => '' }, {
    now: () => 0, setTimeout(fn) { timers.set(1, fn); return 1; }, clearTimeout(id) { timers.delete(id); },
  }, {}, { signer: (_, context) => { signal = context.signal; return new Promise(() => {}); } });
  host.execute({ op: 'sign', attempt: 7, work: { receipt: {}, context: {}, operations: [{ kind: 'present', key: 'fixture' }] }, timeoutMs: 1000 });
  await tick();
  host.execute({ ...cancel, signing: 7 });
  assert.equal(signal.reason.message, 'HTTP request cancelled by the engine');
  host.dispose();
});

test('a fetch network failure still settles as httpFailed without an unhandled rejection', async () => {
  const r = fetchRig(() => Promise.reject(new TypeError('Failed to fetch')));
  const leaked = await unhandledDuring(async () => { r.host.execute(prepare); await tick(); });
  assert.deepEqual(r.events, ['prepared', 'httpFailed:HTTP transport request failed (cause: direct-fetch)']);
  assert.equal(r.host.managedHttp.resources.size, 0);
  assert.deepEqual(leaked, []);
  r.host.dispose();
});

test('a response dispatched before a post-handoff host failure never rejects unhandled', async () => {
  let init;
  const r = fetchRig((_, value) => { init = value; return abortable(value); });
  // A throwing stage observer fails the release after fetch already started.
  r.host.stage = () => { throw new Error('stage observer failure'); };
  const leaked = await unhandledDuring(async () => { r.host.execute(prepare); await tick(); });
  assert.equal(init.signal.aborted, true);
  assert.equal(r.events.some((event) => event.startsWith('httpFailed:')), true);
  assert.deepEqual(leaked, []);
  r.host.dispose();
});

test('signing aborts the engine owns carry the typed reason, and a timeout still reports timedOut', async () => {
  for (const ending of ['timedOut', 'retired', 'disposed']) {
    let signal;
    const failures = [], timers = new Map();
    const host = new EngineHost({
      useExternalSigner() {}, signed: () => '',
      signFailed(_, code) { failures.push(code); return ''; },
      addressSetupRetired: () => '',
    }, {
      now: () => 0, setTimeout(fn) { timers.set(1, fn); return 1; }, clearTimeout(id) { timers.delete(id); },
    }, {}, { signer: (_, context) => { signal = context.signal; return new Promise(() => {}); } });
    host.execute({ op: 'sign', attempt: 7, work: { receipt: {}, context: {}, operations: [{ kind: 'present', key: 'fixture' }] }, timeoutMs: 1000 });
    await tick();
    if (ending === 'timedOut') timers.get(1)();
    if (ending === 'retired') host.retireAddressSetup({ task: 7, token: 'fixture' });
    if (ending === 'disposed') host.dispose();
    assert.equal(signal.aborted, true, ending);
    assert.equal(signal.reason instanceof DOMException, true, ending);
    assert.equal(signal.reason.message, 'HTTP request cancelled by the engine', ending);
    if (ending === 'timedOut') assert.deepEqual(failures, ['timedOut']);
    if (!host.disposed) host.dispose();
  }
});
