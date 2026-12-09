import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost } from './host.mjs';

const diagnostic = (command, message = 'Venue refused one member') => ({ op: 'commandError', command, message });
const done = (command, extra = {}) => ({ op: 'done', command, ...extra });
function rig(actions = () => [], handlers = {}) {
  const logs = [];
  const timers = new Map();
  const writes = [];
  let next = 0;
  const engine = { command(json) { return JSON.stringify(actions(JSON.parse(json))); } };
  const host = new EngineHost(engine, {
    now: () => 0,
    setTimeout(fn) { timers.set(++next, fn); return next; },
    clearTimeout(id) { timers.delete(id); },
  }, { onLog(level, message) { logs.push({ level, message }); }, ...handlers }, { commandTimeoutMs: 20 });
  host.sockets.set(7, { send(text) { writes.push(text); }, close() {} });
  return { host, engine, logs, timers, writes,
    run: (rows) => host.run(JSON.stringify(rows)),
    expire: () => { for (const callback of [...timers.values()]) callback(); },
  };
}

test('same-frame associated error plus native rejection keeps one promise failure and a warning diagnostic', async () => {
  const details = { message: 'Second order rejected', partialOrderIds: ['accepted-first'], partialOrderCount: 1, totalOrderCount: 2, failedOrderIndex: 1 };
  const r = rig(({ command }) => [diagnostic(command, details.message), done(command, { error: JSON.stringify(details) })]);
  await assert.rejects(r.host.command({ op: 'placeOrders' }), (error) => {
    assert.equal(error.message, details.message);
    assert.deepEqual(error.partialOrderIds, details.partialOrderIds);
    assert.equal(error.partialOrderCount, 1);
    assert.equal(error.failedOrderIndex, 1);
    assert.equal(error.outcome, undefined);
    return true;
  });
  assert.deepEqual(r.logs, [{ level: 'warning', message: details.message }]);
  assert.equal(r.host.commands.size, 0);
});

test('deferred successful partial result promotes only its first attributed error after settlement', async () => {
  const levels = [];
  const r = rig(() => [], { onLog(level, message) {
    if (level === 'error') assert.equal(r.host.commands.size, 0, 'known outcome must settle before the error callback');
    levels.push({ level, message });
  } });
  const pending = r.host.command({ op: 'placeOrders' });
  r.run([diagnostic(1, 'First member rejected')]);
  assert.equal(r.host.commands.get(1).firstCommandError, 'First member rejected');
  r.run([diagnostic(1, 'Another member rejected'), done(1, { result: '["accepted-other-member"]' })]);
  assert.deepEqual(await pending, ['accepted-other-member']);
  assert.deepEqual(levels, [
    { level: 'warning', message: 'First member rejected' },
    { level: 'warning', message: 'Another member rejected' },
    { level: 'error', message: 'First member rejected' },
  ]);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});

test('pure validation rejection creates no fabricated diagnostic or extra error log', async () => {
  const r = rig(({ command }) => [done(command, { error: 'Invalid quantity' })]);
  await assert.rejects(r.host.command({ op: 'placeOrders' }), /Invalid quantity/);
  assert.deepEqual(r.logs, []);
});

test('warning-only success and background errors retain their ordinary levels', async () => {
  const r = rig(({ command }) => [
    { op: 'event', code: 'test.diagnostic', level: 'warn', message: 'Read repair scheduled' },
    { op: 'event', code: 'test.diagnostic', level: 'error', message: 'Unrelated background failure' },
    done(command, { result: '[]' }),
  ]);
  assert.deepEqual(await r.host.command({ op: 'getAccount' }), []);
  assert.deepEqual(r.logs, [
    { level: 'warning', message: 'Read repair scheduled' },
    { level: 'error', message: 'Unrelated background failure' },
  ]);
});

test('identical text on independent commands is never deduplicated by time or message', async () => {
  const r = rig();
  const first = r.host.command({ op: 'placeOrders' });
  const second = r.host.command({ op: 'placeOrders' });
  r.run([diagnostic(1, 'Same error'), diagnostic(2, 'Same error'), done(2, { result: '[]' }), done(1, { result: '[]' })]);
  assert.deepEqual(await Promise.all([first, second]), [[], []]);
  assert.deepEqual(r.logs, [
    { level: 'warning', message: 'Same error' }, { level: 'warning', message: 'Same error' },
    { level: 'error', message: 'Same error' }, { level: 'error', message: 'Same error' },
  ]);
});

test('a timeout remains unknown and late diagnostics/done cannot emit a second command error', async () => {
  const r = rig(({ command }) => [diagnostic(command, 'Before deadline')]);
  const pending = r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'caller' }] });
  r.expire();
  await assert.rejects(pending, (error) => error.code === 'COMMAND_TIMEOUT' && error.outcome === 'unknown' && error.clientOrderId === 'caller');
  r.run([diagnostic(1, 'After deadline'), done(1, { result: '["accepted-late"]' }), done(1)]);
  assert.deepEqual(r.logs, [
    { level: 'warning', message: 'Before deadline' }, { level: 'warning', message: 'After deadline' },
  ]);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});

test('duplicate done and diagnostics after known success do not retain a reporting ledger', async () => {
  const r = rig(({ command }) => [diagnostic(command, 'Partial failure'), done(command, { result: '[]' })]);
  assert.deepEqual(await r.host.command({ op: 'placeOrders' }), []);
  r.run([done(1), diagnostic(1, 'Later diagnostic'), done(1)]);
  assert.deepEqual(r.logs, [
    { level: 'warning', message: 'Partial failure' }, { level: 'error', message: 'Partial failure' },
    { level: 'warning', message: 'Later diagnostic' },
  ]);
  assert.equal(r.host.commands.size, 0);
});

test('throwing diagnostic and fallback reporters preserve one outgoing write and unrelated known completion', async (t) => {
  t.mock.method(console, 'error', () => { throw new Error('console unavailable'); });
  t.mock.method(console, 'warn', () => { throw new Error('console unavailable'); });
  for (const acknowledged of [false, true]) {
    const r = rig(() => [], { onLog() { throw new Error('diagnostic consumer unavailable'); } });
    const sibling = r.host.command({ op: 'getAccount' });
    r.engine.command = (json) => {
      const { command } = JSON.parse(json);
      return JSON.stringify([diagnostic(command), { op: 'wsSend', socket: 7, text: 'single-write' },
        done(1, { result: '42' }), ...(acknowledged ? [done(command, { result: '["accepted"]' })] : [])]);
    };
    const pending = r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'caller' }] });
    assert.equal(await sibling, 42);
    assert.deepEqual(r.writes, ['single-write']);
    assert.equal(r.host.dead, false);
    if (acknowledged) assert.deepEqual(await pending, ['accepted']);
    else {
      assert.equal(r.host.commands.size, 1);
      assert.equal(r.timers.size, 1);
      r.expire();
      await assert.rejects(pending, (error) => error.code === 'COMMAND_TIMEOUT' && error.outcome === 'unknown' && error.clientOrderId === 'caller');
    }
    assert.equal(r.host.commands.size, 0);
    assert.equal(r.timers.size, 0);
    assert.deepEqual(r.writes, ['single-write']);
    r.host.dispose();
  }
});

test('throwing completion progress cannot skip final diagnostic delivery or batch-tail results', async () => {
  const logs = [];
  const r = rig(() => [], {
    onCommandProgress() { throw new Error('progress unavailable'); },
    onLog(level, message) { logs.push({ level, message }); },
  });
  const first = r.host.command({ op: 'placeOrders' });
  const second = r.host.command({ op: 'getAccount' });
  r.run([diagnostic(1, 'Partial'), done(1, { result: '[]' }), done(2, { result: '42' })]);
  assert.deepEqual(await first, []);
  assert.equal(await second, 42);
  assert.deepEqual(logs, [
    { level: 'warning', message: 'Partial' }, { level: 'error', message: 'Partial' },
    { level: 'error', message: 'Command progress callback failed' },
  ]);
});


test('a throwing interim diagnostic listener cannot produce a second error at the SDK rejection boundary', async (t) => {
  t.mock.method(console, 'warn', () => {});
  const errorMessages = [];
  const r = rig(({ command }) => [diagnostic(command, 'Original native failure'), done(command, { error: 'Original native failure' })], {
    onLog(level, message) {
      if (level === 'warning') throw new Error('warning listener unavailable');
      if (level === 'error') errorMessages.push(message);
    },
  });
  const error = await r.host.command({ op: 'placeOrders' }).catch((failure) => failure);
  // Mirrors the SDK promise catch. The host must not emit an earlier error
  // merely because the warning consumer failed.
  r.host.handlers.onLog('error', error.message);
  assert.deepEqual(errorMessages, ['Original native failure']);
  assert.equal(error.outcome, undefined);
  assert.equal(r.host.commands.size, 0);
});

test('a partial-success error listener throwing after display cannot trigger another error-level invocation', async () => {
  const errorMessages = [];
  const r = rig(() => [], { onLog(level, message) {
    if (level === 'error') { errorMessages.push(message); throw new Error('toast listener failed after display'); }
  } });
  const partial = r.host.command({ op: 'placeOrders' });
  const sibling = r.host.command({ op: 'getAccount' });
  r.run([diagnostic(1, 'One rejected member'), done(1, { result: '["accepted-member"]' }), done(2, { result: '42' })]);
  assert.deepEqual(await partial, ['accepted-member']);
  assert.equal(await sibling, 42);
  assert.deepEqual(errorMessages, ['One rejected member']);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});

for (const builderAuthorization of [
  { code: 'GRVT_BUILDER_UNAUTHORIZED', reason: 'unauthorized', requiredRaw: 300 },
  { code: 'GRVT_BUILDER_UNAUTHORIZED', reason: 'cap-too-low', requiredRaw: 300, authorizedRaw: 100 },
]) {
  test(`native builder ${builderAuthorization.reason} survives host command rejection`, async () => {
    const detail = { message: 'Builder approval required', kind: 'invalidInput', outcome: 'notSent', builderAuthorization };
    const r = rig(({ command }) => [done(command, { error: detail.message, detail })]);
    await assert.rejects(r.host.command({ op: 'placeOrders' }), (error) => {
      for (const [key, value] of Object.entries(builderAuthorization)) assert.equal(error[key], value);
      assert.equal(error.kind, 'invalidInput');
      assert.equal(error.outcome, 'notSent');
      return true;
    });
    assert.deepEqual(r.logs, []);
  });
}


test('scheduleCancel interruptions stay unknown and cannot be mistaken for a cleared switch', async () => {
  for (const interrupt of ['timeout', 'dispose']) {
    const r = rig();
    const pending = r.host.command({ op: 'scheduleCancel', time: 1_800_000_030_000 });
    if (interrupt === 'timeout') r.expire();
    else r.host.dispose();
    await assert.rejects(pending, (error) => error.outcome === 'unknown');
    r.run([done(1, { result: '[]' })]);
    assert.equal(r.host.commands.size, 0);
  }
});


test('history kind, native code and closed cause survive the command promise', async () => {
  const detail = { message: 'history refused', kind: 'rateLimited', causeCode: 'HISTORY_RATE_LIMITED', venueCode: '100410' };
  const r = rig(({ command }) => [done(command, { error: detail.message, detail })]);
  await assert.rejects(r.host.command({ op: 'fetchFills' }), (error) => {
    assert.equal(error.message, detail.message);
    assert.equal(error.kind, detail.kind);
    assert.equal(error.causeCode, detail.causeCode);
    assert.equal(error.venueCode, detail.venueCode);
    assert.equal(error.outcome, undefined);
    return true;
  });
});

// TEALSTREET-NEXT-E95: OKX answers a timed-out candle read with [] after an attributed
// "Request timed out"; the host re-reported it at error level and callers saw an answered read.
test('a soft-shape read timeout settles [] tagged as a timeout and logs only its warning', async () => {
  const r = rig(({ command }) => [diagnostic(command, 'Request timed out'), done(command, { result: '[]' })]);
  const result = await r.host.command({ op: 'fetchCandles' });
  assert.deepEqual(result, []);
  assert.deepEqual(result.commandError, { message: 'Request timed out', kind: 'timeout' });
  assert.deepEqual(r.logs, [{ level: 'warning', message: 'Request timed out' }]);
});

// TEALSTREET-NEXT-ECC/EK6: binance and bitget candle reads answer [] after a request that never
// reached the venue (a tunnel drop, an offline device); that is the same transient as a timeout.
test('a soft-shape read transport failure settles [] tagged as a network failure and logs only its warning', async () => {
  for (const cause of ['disconnect', 'direct-fetch', 'timeout']) {
    const message = `HTTP transport request failed (cause: ${cause})`;
    const r = rig(({ command }) => [diagnostic(command, message), done(command, { result: '[]' })]);
    const result = await r.host.command({ op: 'fetchCandles' });
    assert.deepEqual(result, []);
    assert.deepEqual(result.commandError, { message, kind: 'network' });
    assert.deepEqual(r.logs, [{ level: 'warning', message }]);
  }
});

// Review of #3922: only a request that never got an answer is transient. A response that failed
// to decode, a tunnel-reported error, an unclassified throw or a cancelled request keeps its error.
test('a soft-shape read transport failure that was answered or unclassified keeps its error report', async () => {
  for (const cause of ['response-decode', 'tunnel', 'unknown', 'aborted', 'disposed']) {
    const message = `HTTP transport request failed (cause: ${cause})`;
    const r = rig(({ command }) => [diagnostic(command, message), done(command, { result: '[]' })]);
    const result = await r.host.command({ op: 'fetchCandles' });
    assert.deepEqual(result.commandError, { message }, cause);
    assert.deepEqual(r.logs, [{ level: 'warning', message }, { level: 'error', message }], cause);
  }
});

test('a soft-shape read that failed for another reason keeps its error report, untagged as a timeout', async () => {
  const r = rig(({ command }) => [diagnostic(command, 'HTTP 502'), done(command, { result: '[]' })]);
  const result = await r.host.command({ op: 'fetchCandles' });
  assert.deepEqual(result.commandError, { message: 'HTTP 502' });
  assert.deepEqual(r.logs, [{ level: 'warning', message: 'HTTP 502' }, { level: 'error', message: 'HTTP 502' }]);
});

// TEALSTREET-NEXT-EQV/EQZ: a page-engine read rejected with the host's closed transport text (a
// tunnel drop, an engine request deadline) carries the same kind as the worker path, so the SDK
// can tag it `transient_read_op` and the host sink applies its EGZ policy. The engine sends every
// failure as `CommandFailed` (error plus `detail`, wasm lib.rs); the message-only shape is older.
const failure = {
  wire: (message, detail = {}) => ({ error: message, detail: { message, ...detail } }),
  legacy: (message) => ({ error: message }),
};

test('a read rejected because its request was never answered carries its transient kind', async () => {
  const unanswered = [
    ['Request timed out', 'timeout'],
    ['Request timed out (class=read budget=20000ms elapsed=20000ms)', 'timeout'],
    ...['disconnect', 'direct-fetch', 'timeout'].map((cause) => [`HTTP transport request failed (cause: ${cause})`, 'network']),
  ];
  for (const [shape, make] of Object.entries(failure)) {
    for (const op of ['fetchCandles', 'fetchFills', 'refreshMarkets']) {
      for (const [message, kind] of unanswered) {
        const r = rig(({ command }) => [done(command, make(message))]);
        await assert.rejects(r.host.command({ op }), (error) => {
          assert.equal(error.message, message);
          assert.equal(error.kind, kind, `${shape} ${op}: ${message}`);
          assert.equal(error.outcome, undefined);
          assert.equal(error.command, undefined);
          return true;
        });
      }
    }
  }
});

test('a read rejected after an answer, or for another reason, stays unclassified', async () => {
  const answered = [...['response-decode', 'tunnel', 'unknown', 'aborted', 'disposed']
    .map((cause) => `HTTP transport request failed (cause: ${cause})`), 'HTTP 502', 'Request timed out later'];
  for (const [shape, make] of Object.entries(failure)) {
    for (const message of answered) {
      const r = rig(({ command }) => [done(command, make(message))]);
      await assert.rejects(r.host.command({ op: 'fetchCandles' }), (error) => {
        assert.equal(error.kind, undefined, `${shape}: ${message}`);
        return true;
      });
    }
  }
});

test('a read the engine already typed keeps its kind and outcome', async () => {
  const message = 'HTTP transport request failed (cause: disconnect)';
  const r = rig(({ command }) => [done(command, failure.wire(message, { kind: 'internal', outcome: 'unknown' }))]);
  await assert.rejects(r.host.command({ op: 'fetchCandles' }), (error) => {
    assert.equal(error.kind, 'internal');
    assert.equal(error.outcome, 'unknown');
    return true;
  });
});

// Orders and cancels keep their reporting: a lost write response is not a transient read.
test('a write rejected with the same transport text keeps no transient kind', async () => {
  const messages = ['Request timed out', 'HTTP transport request failed (cause: disconnect)'];
  for (const [shape, make] of Object.entries(failure)) {
    for (const op of ['placeOrders', 'cancelOrders', 'amendOrder', 'setLeverage', 'cancelAccountOrders',
      'registerCancelChecks', 'nuke', 'chaserStart']) {
      for (const message of messages) {
        const r = rig(({ command }) => [done(command, make(message))]);
        await assert.rejects(r.host.command({ op }), (error) => {
          assert.equal(error.message, message);
          assert.equal(error.kind, undefined, `${shape} ${op}: ${message}`);
          return true;
        });
      }
    }
  }
});

for (const causeCode of ['REDUCE_ONLY_NO_POSITION', 'POST_ONLY_WOULD_TAKE']) {
  test(`expected refusal ${causeCode} survives native host completion and indexed errors`, async () => {
    const detail = { message: 'native text', kind: 'rejected', outcome: 'rejected', causeCode,
      elements: [{ index: 0, status: 'notSent', error: { message: 'native text', kind: 'rejected', outcome: 'rejected', causeCode } }] };
    const r = rig(({ command }) => [done(command, { error: detail.message, detail })]);
    await assert.rejects(r.host.command({ op: 'placeOrders' }), (error) => {
      assert.equal(error.causeCode, causeCode);
      assert.equal(error.elements[0].error.causeCode, causeCode);
      return true;
    });
  });
}
