import assert from 'node:assert/strict';
import test from 'node:test';
import { CommandTimeoutError, EngineHost } from './host.mjs';

// TEALSTREET-NEXT-F87: the engine settles a dispatched cancel (its own deadline, or a
// late response) in a batch that carries a diagnostic event before the `done`. A
// throwing host-wide observer must not discard the rest of that batch on a host-owned
// entry (engine timer, response delivery), or only the caller deadline would end it.
const tick = async () => { for (let i = 0; i < 30; i++) await Promise.resolve(); };
const COMMAND_MS = 120_000;
const ENGINE_DEADLINE_MS = 20_000;
const token = 'p2:1:7:18446744073709551615:1';
const permit = 'r2:1:7:18446744073709551615:1:1';
const packet = { request: 7, method: 'DELETE', url: 'https://venue.test/g-orders/cancel?orderID=1', headers: [], timeoutMs: 20_000, body: '' };
const unknown = { message: 'Cancel not confirmed', kind: 'network', outcome: 'unknown' };

function rig({ settleOnTimer, settleOnResponse, settleOnEnd }) {
  const timers = new Map();
  const uncaught = [];
  const engineSettled = [];
  let now = 0, next = 0, command, response;
  const settle = (cause) => {
    engineSettled.push(cause);
    return [
      { op: 'event', level: 'warn', code: 'http.request_timeout', message: 'Cancel timed out', fields: { command, httpTimeoutRequest: '7' } },
      ...(cause === 'timer' ? [{ op: 'managedHttp', phase: 'cancel', preparation: token }] : []),
      { op: 'done', command, error: unknown.message, detail: unknown },
    ];
  };
  const engine = {
    command(json, at) {
      command = JSON.parse(json).command;
      return JSON.stringify([
        { op: 'managedHttp', phase: 'prepare', preparation: token, intent: 'primary', packet },
        { op: 'setTimer', timer: 1, at: at + ENGINE_DEADLINE_MS },
      ]);
    },
    httpCommandOwner: () => command,
    httpPreparationPending: () => true,
    httpPrepared: () => JSON.stringify([{ op: 'managedHttp', phase: 'bind', preparation: token, permit, packet }]),
    httpPreparationFailed: () => '',
    httpClaim: () => JSON.stringify({ status: 'released' }),
    prepareDispatch: () => '',
    timer: () => JSON.stringify(settleOnTimer && !engineSettled.length ? settle('timer') : []),
    httpStart: () => JSON.stringify(settleOnResponse && !engineSettled.length ? settle('response') : []),
    httpChunk: () => '',
    // An answered cancel completes on its body's end, its batch led by a frame-fed refresh event.
    httpEnd: () => JSON.stringify(settleOnEnd && !engineSettled.length ? (engineSettled.push('end'), [
      { op: 'event', level: 'warn', code: 'orders.refresh', message: 'Refresh orders', fields: { command, symbols: 'BTCUSDT' } },
      { op: 'done', command, result: '[]' },
    ]) : []),
    httpFailed: () => '',
  };
  const transport = {
    now: () => now,
    setTimeout(fn, ms) { const id = ++next; timers.set(id, { fn, at: now + ms }); return id; },
    clearTimeout(id) { timers.delete(id); },
    request: () => new Promise(() => {}),
    connect: () => ({ send() {}, close() {} }),
    // A queued fetch in a frozen tab: it ignores the engine's abort and answers on thaw.
    prepareHttp: () => ({ bind: () => ({ ready: () => true, dispatch: () => new Promise((resolve) => { response = resolve; }) }) }),
  };
  const logs = [];
  const host = new EngineHost(engine, transport, {
    // Any throwing consumer of engine events (rust.exchange.ts receiveEvent -> emitter listeners).
    onEvent(event) { if (event.code === 'http.request_timeout' || event.code === 'orders.refresh') throw new Error('engine-event listener failed'); },
    onLog(level, message) { logs.push([level, message]); },
  }, { commandTimeoutMs: COMMAND_MS });
  const advance = (ms) => {
    const until = now + ms;
    for (;;) {
      const due = [...timers].filter(([, timer]) => timer.at <= until).sort((a, b) => a[1].at - b[1].at)[0];
      if (!due) { now = until; return; }
      timers.delete(due[0]);
      now = due[1].at;
      // A browser reports a throwing timer callback as uncaught; nobody else sees it.
      try { due[1].fn(); } catch (error) { uncaught.push(error); }
    }
  };
  const answer = () => response({ status: 200, headers: '', body: new Uint8Array(new TextEncoder().encode('{"code":0}')) });
  return { host, advance, answer, uncaught, engineSettled, logs };
}

// Once per host, without a diagnostic sink a warning naming the listener: handler, event code, class and frame.
const assertReported = (logs, listener) => {
  assert.equal(logs.length, 1, JSON.stringify(logs));
  assert.equal(logs[0][0], 'warning');
  assert.match(logs[0][1], new RegExp(`^Engine observer callback failed: ${listener.replace('.', '\\.')} threw Error at .*hostobserverfailure\\.test\\.mjs:\\d+:\\d+`));
  assert.doesNotMatch(logs[0][1], /listener failed/, 'never the error message');
};

async function outcome(r, run) {
  let settled;
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] }, { onStage() {} })
    .then((value) => { settled = { value }; }, (error) => { settled = { error }; });
  await tick();
  await run();
  await result;
  return settled;
}

test('an engine deadline that settles a dispatched cancel settles the caller, despite a throwing observer', async () => {
  const r = rig({ settleOnTimer: true });
  const settled = await outcome(r, async () => {
    r.advance(ENGINE_DEADLINE_MS);  // Engine deadline fires; the engine settles command 1 as unknown.
    r.answer(); await tick();       // The thawed response is no longer live: dropped after noteResponse.
    r.advance(COMMAND_MS);          // Only the host's caller deadline is left.
  });
  assert.deepEqual(r.engineSettled, ['timer']);
  assert.deepEqual(r.uncaught, []);
  assertReported(r.logs, 'onEvent http.request_timeout');
  assert.ok(!(settled.error instanceof CommandTimeoutError),
    `engine settled the cancel at ${ENGINE_DEADLINE_MS} ms but the caller got ${settled.error?.name}: ${JSON.stringify(settled.error?.timeoutEvidence)}`);
  assert.equal(settled.error?.outcome, 'unknown');
  r.host.dispose();
});

test('a late response that settles a dispatched cancel settles the caller, despite a throwing observer', async () => {
  const r = rig({ settleOnResponse: true });
  const settled = await outcome(r, async () => {
    r.advance(COMMAND_MS - 100);
    r.answer(); await tick();       // Engine settles at httpStart (after its own deadline).
    r.advance(100);
  });
  assert.deepEqual(r.engineSettled, ['response']);
  assertReported(r.logs, 'onEvent http.request_timeout');
  assert.ok(!(settled.error instanceof CommandTimeoutError),
    `engine settled the cancel on its response but the caller got ${settled.error?.name}: ${JSON.stringify(settled.error?.timeoutEvidence)}`);
  assert.equal(settled.error?.outcome, 'unknown');
  r.host.dispose();
});

// TEALSTREET-NEXT-F87's later events had no sleep or freeze: a hidden, throttled tab on
// live sockets, where Phemex answered in time. The completion batch must still land.
test('an on-time answer settles the caller in a throttled hidden tab, despite a throwing observer', async () => {
  const r = rig({ settleOnEnd: true });
  const settled = await outcome(r, async () => {
    r.advance(6_700);                // One throttled timer slice; the engine deadline is still ahead.
    r.answer(); await tick();        // Phemex answers in time; the engine completes the cancel.
    r.advance(COMMAND_MS);
  });
  assert.deepEqual(r.engineSettled, ['end']);
  assert.deepEqual(r.uncaught, []);
  assertReported(r.logs, 'onEvent orders.refresh');
  assert.ok(!(settled.error instanceof CommandTimeoutError),
    `Phemex answered the cancel in time but the caller got ${settled.error?.name}: ${JSON.stringify(settled.error?.timeoutEvidence)}`);
  assert.deepEqual(settled.value, []);
  r.host.dispose();
});
