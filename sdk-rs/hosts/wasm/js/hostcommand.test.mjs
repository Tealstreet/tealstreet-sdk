import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { CommandDeadlineError, CommandProtocolError, CommandTimeoutError, DEFAULT_COMMAND_TIMEOUT_MS, EngineDeadError, EngineDisposedError, EngineHost } from './host.mjs';
import { ReplayClock } from '../../../harness/tape.mjs';

function rig(options = {}, overrides = {}, handlers = {}) {
  let time = 0;
  let next = 0;
  const timers = new Map();
  const calls = [];
  const cleared = [];
  const transport = {
    now: () => time,
    setTimeout(fn, ms) { const id = ++next; timers.set(id, { fn, at: time + ms }); return id; },
    clearTimeout(id) { cleared.push(id); timers.delete(id); },
  };
  const engine = { command(json, now) { calls.push({ ...JSON.parse(json), now }); return '[]'; }, ...overrides };
  const host = new EngineHost(engine, transport, handlers, options);
  const advance = (ms) => {
    time += ms;
    for (;;) {
      const due = [...timers].find(([, timer]) => timer.at <= time);
      if (!due) break;
      timers.delete(due[0]);
      due[1].fn();
    }
  };
  return { host, engine, transport, calls, timers, cleared, advance, elapse: (ms) => { time += ms; } };
}

const done = (host, id, result = '"done"') => host.run(JSON.stringify([{ op: 'done', command: id, result }]));

function ownedAlgos(transition) {
  const created = { ownerId: 'synthetic-A', generation: 7 };
  let current = { ...created };
  let unavailable = false;
  let running = true;
  const events = [];
  const deaths = [];
  let frees = 0;
  const replies = [];
  const r = rig({ ownsEngine: true }, {
    algoStart() {}, algoStartOwned() {},
    algoRunning: () => running,
    algoDeadline: () => undefined,
    algoEmits: () => JSON.stringify(replies.splice(0)),
    algoOp() { events.push('op'); return '[]'; },
    algoAdvance() { events.push('advance'); return '[]'; },
    algoDispose() { events.push('dispose'); running = false; return '[]'; },
    algoStopAll() {
      events.push('stop-all');
      replies.push({ op: 'algos:stopped', data: { stoppedChasers: [], stoppedTwaps: [], settled: true } });
      return '[]';
    },
    health: () => '{"ticks":1}',
    free() { frees++; },
  }, { onDead: (error) => deaths.push(error) });
  r.host.algoStart('same-account', created, () => {
    if (unavailable) throw new Error('owner unavailable');
    return current?.ownerId === created.ownerId && current?.generation === created.generation;
  });
  const retire = () => {
    if (transition === 'owner' || transition === 'returning') current = { ownerId: 'synthetic-B', generation: 8 };
    if (transition === 'returning') current = { ownerId: 'synthetic-A', generation: 9 };
    if (transition === 'generation') current = { ownerId: 'synthetic-A', generation: 8 };
    if (transition === 'logout') current = null;
    if (transition === 'throw') unavailable = true;
  };
  return { ...r, events, deaths, retire, frees: () => frees };
}

for (const transition of ['unchanged', 'owner', 'generation', 'returning', 'logout', 'throw']) {
  test(`algo status observation is nonterminal: ${transition}`, () => {
    const r = ownedAlgos(transition);
    try {
      r.retire();
      assert.equal(r.host.algosRunning, transition === 'unchanged');
      assert.equal(r.host.algosRunning, transition === 'unchanged');
      assert.equal(r.host.dead, false);
      assert.equal(r.host.disposed, false);
      assert.deepEqual(r.host.health(), { ticks: 1 });
      assert.equal(typeof r.host.socketHealth().private, 'object');
      assert.deepEqual(r.events, []);
      assert.deepEqual(r.deaths, []);
      assert.equal(r.frees(), 0);
    } finally { r.host.dispose(); }
  });

  test(`algo cleanup is ordinary disposal after ownership observation: ${transition}`, async () => {
    const r = ownedAlgos(transition);
    try {
      r.retire();
      await r.host.algoDispose('account reload');
      r.host.dispose();
      assert.equal(r.host.dead, false);
      assert.deepEqual(r.deaths, []);
      assert.deepEqual(r.events, transition === 'unchanged' ? ['dispose'] : []);
      assert.equal(r.frees(), 1);
    } finally { r.host.dispose(); }
  });

  test(`status reads leave pending write disposal provenance intact: ${transition}`, async () => {
    const r = ownedAlgos(transition);
    const pending = r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'synthetic-client' }] })
      .then((value) => ({ value }), (error) => ({ error }));
    try {
      r.retire();
      assert.equal(r.host.algosRunning, transition === 'unchanged');
      assert.equal(r.host.commands.size, 1);
      assert.equal(r.host.dead, false);
      assert.equal(r.frees(), 0);
      r.host.dispose();
      const { error } = await pending;
      assert.ok(error instanceof EngineDisposedError);
      assert.equal(error.code, 'ENGINE_DISPOSED');
      assert.equal(error.outcome, 'unknown');
      assert.deepEqual(error.clientOrderIds, ['synthetic-client']);
      assert.deepEqual(r.deaths, []);
      assert.equal(r.frees(), 1);
    } finally { r.host.dispose(); await pending; }
  });

  for (const action of ['op', 'stop-all', 'command', 'timer']) {
    test(`real algo execution retains its strict owner fence: ${action}/${transition}`, async () => {
      const r = ownedAlgos(transition);
      try {
        r.retire();
        if (action === 'op') {
          if (transition === 'unchanged') r.host.algoOp('exec', {});
          else assert.throws(() => r.host.algoOp('exec', {}), EngineDeadError);
        } else if (action === 'stop-all') await r.host.algoStopAll('user nuke');
        else if (action === 'timer') r.host.advanceAlgos();
        else {
          const pending = r.host.command({ op: 'setLeverage', symbol: 'BTC', leverage: 2 });
          if (transition === 'unchanged') { done(r.host, 1); await pending; }
          else await assert.rejects(pending, EngineDeadError);
        }
        assert.equal(r.host.dead, transition !== 'unchanged');
        assert.equal(r.deaths.length, transition === 'unchanged' ? 0 : 1);
        assert.equal(r.frees(), transition === 'unchanged' ? 0 : 1);
        assert.deepEqual(r.events, transition === 'unchanged'
          ? action === 'op' ? ['op'] : action === 'stop-all' ? ['stop-all'] : action === 'timer' ? ['advance'] : []
          : []);
        assert.equal(r.calls.length, action === 'command' && transition === 'unchanged' ? 1 : 0);
      } finally { r.host.dispose(); }
    });
  }
}

test('algoStart selects bound ownership only when the optional owner is provided', () => {
  for (const owner of [undefined, { ownerId: 'A', generation: 7 }]) {
    const calls = [];
    const { host } = rig({}, {
      algoStart: (...args) => calls.push(['legacy', ...args]),
      algoStartOwned: (...args) => calls.push(['owned', ...args]),
      algoDeadline: () => undefined,
      algoRunning: () => true,
      algoDispose: () => '',
    });
    host.algoStart('acct', owner);
    assert.equal(calls.length, 1);
    assert.equal(calls[0][0], owner ? 'owned' : 'legacy');
    assert.deepEqual(calls[0].slice(1, -1), owner ? ['acct', JSON.stringify(owner), 0] : ['acct', 0]);
    host.dispose();
  }
});

test('an owner hook without a current owner starts algos unowned, never legacy', () => {
  for (const owner of [null, {}, { ownerId: '', generation: 1 }, { ownerId: 'A', generation: -1 }, { ownerId: 'A', generation: 1.5 }]) {
    const calls = [];
    const { host } = rig({}, { algoStart: () => calls.push('legacy'), algoStartUnowned: () => calls.push('unowned'), algoDeadline: () => undefined, algoRunning: () => true, algoDispose: () => '' });
    host.algoStart('acct', owner);
    assert.deepEqual(calls, ['unowned']);
    assert.equal(host.algosRunning, true);
    host.dispose();
  }
  for (const owner of [null, { ownerId: 'A', generation: 7 }]) {
    const calls = [];
    const { host } = rig({}, { algoStart: () => calls.push('legacy') });
    // Rule 5 (Sam, 2026-11-20): keep the unsupported/no-start control with plain wording.
    assert.throws(() => host.algoStart('acct', owner), (error) => error.kind === 'unsupported' && error.message === 'TWAP isn’t available in this version. Update Tealstreet to use it.');
    assert.deepEqual(calls, []);
    host.dispose();
  }
});

test('live algo ownership fences timers, EXEC wakeups and completions after startup', () => {
  for (const wake of ['timer', 'completion']) {
    for (const transition of ['unchanged', 'generation', 'returning', 'logout', 'throw']) {
      let current = { ownerId: 'A', generation: 7 };
      const created = { ...current };
      let steps = 0;
      let freed = 0;
      let started = false;
      const r = rig({ ownsEngine: true }, {
        algoStart() {}, algoStartOwned() {},
        algoDeadline: () => steps ? undefined : 10,
        algoRunning: () => true,
        algoEmits: () => '[]',
        algoAdvance() { steps++; return '[]'; },
        httpEnd() { steps++; return '[]'; },
        free() { freed++; },
      });
      r.host.algoStart('acct', created, () => {
        if (started && transition === 'throw') throw new Error('owner unavailable');
        return current?.ownerId === created.ownerId && current?.generation === created.generation;
      });
      started = true;
      if (transition === 'generation') current = { ownerId: 'A', generation: 8 };
      if (transition === 'returning') {
        current = { ownerId: 'B', generation: 8 };
        current = { ownerId: 'A', generation: 9 };
      }
      if (transition === 'logout') current = null;
      if (wake === 'timer') r.advance(10);
      else r.host.run(r.host.invoke(r.engine.httpEnd, 1, 10));
      assert.equal(steps, transition === 'unchanged' ? 1 : 0, `${wake}/${transition}`);
      assert.equal(r.host.dead, transition !== 'unchanged', `${wake}/${transition}`);
      assert.equal(freed, transition === 'unchanged' ? 0 : 1);
      r.host.dispose();
    }
  }
});

test('signer microtasks cannot outlive the algo creation binding', async () => {
  for (const changed of [false, true]) {
    let owner = 7, signed = 0;
    const r = rig({ signer: () => { signed++; return { receipt: {}, values: [[1]] }; } }, {
      useExternalSigner() {}, algoStart() {}, algoStartOwned() {},
      algoDeadline: () => undefined, algoRunning: () => true,
      signed: () => '[]', signFailed: () => '[]', algoEmits: () => '[]',
    });
    r.host.algoStart('acct', { ownerId: 'A', generation: 7 }, () => owner === 7);
    r.host.execute({ op: 'sign', attempt: 7, work: { receipt: {}, context: {}, operations: [{ kind: 'present', key: 'fixture' }] }, timeoutMs: 1000 });
    if (changed) owner = 8;
    for (let i = 0; i < 10; i++) await Promise.resolve();
    assert.equal(signed, changed ? 0 : 1);
    assert.equal(r.host.dead, changed);
    r.host.dispose();
  }
});

test('deadlines validate without sending commands; only the effective wait enters native JSON', async () => {
  for (const invalid of [0, -1, NaN, Infinity, 1.5, 2_147_483_648, '100', null]) {
    assert.throws(() => rig({ commandTimeoutMs: invalid }), RangeError);
    const r = rig();
    await assert.rejects(r.host.command({ op: 'getAccount' }, { timeoutMs: invalid }), RangeError);
    assert.equal(r.calls.length, 0);
    assert.equal(r.host.commands.size, 0);
    assert.equal(r.timers.size, 0);
  }
  const r = rig({ commandTimeoutMs: 20 });
  const result = r.host.command({ op: 'getAccount', input: 1 }, { timeoutMs: 7 });
  assert.deepEqual(r.calls, [{ op: 'getAccount', input: 1, command: 1, timeoutMs: 7, now: 0 }]);
  assert.equal([...r.timers.values()][0].at, 7);
  done(r.host, 1);
  assert.equal(await result, 'done');
  assert.equal(r.timers.size, 0);
});

test('default deadline is bounded and long history callers can override it', async () => {
  assert.equal(DEFAULT_COMMAND_TIMEOUT_MS, 120_000);
  const r = rig();
  const normal = r.host.command({ op: 'getAccount' });
  const long = r.host.command({ op: 'fetchHistoricalOrders' }, { timeoutMs: 300_000 });
  const normalRejection = assert.rejects(normal, (error) => error.code === 'COMMAND_TIMEOUT' && error.timeoutMs === 120_000);
  r.advance(120_000);
  await normalRejection;
  assert.equal(r.host.commands.size, 1);
  done(r.host, 2, '[]');
  assert.deepEqual(await long, []);
  assert.equal(r.timers.size, 0);
});

test('synchronous completions, validation errors and no-reply events allocate no deadline', async () => {
  let timerCalls = 0;
  const engine = { command(json) {
    const command = JSON.parse(json);
    if (command.op === 'bad') throw new Error('native validation');
    return command.command === undefined ? '[]' : JSON.stringify([{ op: 'done', command: command.command, result: '42' }]);
  } };
  const host = new EngineHost(engine, { now: () => 0,
    setTimeout() { timerCalls++; throw new Error('unnecessary timer'); }, clearTimeout() {} });
  assert.equal(await host.command({ op: 'getAccount' }), 42);
  await assert.rejects(host.command({ op: 'bad' }), /native validation/);
  for (const op of ['publicFeedUpdate', 'setTickerSymbols', 'setTickerInterest', 'setTickerReceipts', 'setPollScale', 'networkRestored', 'subscribeOrderBook', 'unsubscribeOrderBook', 'subscribeCandles', 'unsubscribeCandles', 'repairSubscription']) {
    const sent = [];
    const { command } = engine;
    engine.command = (json) => { sent.push(JSON.parse(json)); return command(json); };
    await host.command({ op });
    engine.command = command;
    assert.deepEqual(sent, [{ op }], `${op} asks for no reply`);
  }
  assert.equal(timerCalls, 0);
  assert.equal(host.commands.size, 0);
  assert.equal(host.dead, false);
});

test('deadline includes admission work and is not reset by intermediate native actions', async () => {
  const r = rig({ commandTimeoutMs: 20 });
  r.engine.command = () => { r.elapse(7); return '[]'; };
  const result = r.host.command({ op: 'fetchHistoricalOrders', get input() { r.elapse(3); return 'history'; } });
  assert.equal([...r.timers.values()][0].at, 20);
  r.elapse(2);
  r.host.run('[{"op":"event","code":"test.diagnostic","level":"info","message":"next history page"}]');
  const rejected = assert.rejects(result, CommandTimeoutError);
  r.advance(8);
  await rejected;
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.host.dead, false);
});

test('minimal transports still bound pending commands using the global timer pair', async (t) => {
  let callback;
  let cleared;
  t.mock.method(globalThis, 'setTimeout', (fn, ms) => { callback = fn; assert.equal(ms, 5); return 42; });
  t.mock.method(globalThis, 'clearTimeout', (handle) => { cleared = handle; });
  const host = new EngineHost({ command: () => '[]' }, { now: () => 0 }, {}, { commandTimeoutMs: 5 });
  const rejected = assert.rejects(host.command({ op: 'getAccount' }), CommandTimeoutError);
  callback();
  await rejected;
  assert.equal(cleared, 42);
  assert.equal(host.commands.size, 0);
});

test('synchronous timer callbacks and disposal during scheduling cannot leak a deadline', async () => {
  for (const dispose of [false, true]) {
    const r = rig();
    let cleared;
    r.transport.setTimeout = (fn) => { if (dispose) r.host.dispose(); else fn(); return 42; };
    r.transport.clearTimeout = (handle) => { cleared = handle; };
    await assert.rejects(r.host.command({ op: 'placeOrders', clientOrderId: 'caller' }), (error) => {
      assert.equal(error.code, dispose ? 'ENGINE_DISPOSED' : 'COMMAND_TIMEOUT');
      assert.equal(error.outcome, 'unknown');
      assert.equal(error.clientOrderId, 'caller');
      return true;
    });
    assert.equal(cleared, 42);
    assert.equal(r.host.commands.size, 0);
  }
});

test('timeouts preserve only caller identity, do not cancel transport I/O or retry writes', async () => {
  const r = rig({ commandTimeoutMs: 10 });
  let requestSignal;
  let finish;
  r.transport.request = ({ signal }) => { requestSignal = signal; return new Promise((resolve) => { finish = resolve; }); };
  r.engine.httpStart = r.engine.httpChunk = r.engine.httpEnd = () => '[]';
  const io = r.host.request({ request: 5, method: 'POST', url: 'https://example.test', headers: [] });
  const orders = [{ clientOrderId: 'caller-1' }, { clientOrderId: 'caller-2' }, {}];
  const batch = r.host.command({ op: 'placeOrders', orders });
  const read = r.host.command({ op: 'getAccount' });
  orders[0].clientOrderId = 'mutated';
  const results = Promise.allSettled([batch, read]);
  r.advance(10);
  const [writeResult, readResult] = await results;
  assert.ok(writeResult.reason instanceof CommandTimeoutError);
  assert.equal(writeResult.reason.command, 'placeOrders');
  assert.equal(writeResult.reason.outcome, 'unknown');
  assert.deepEqual(writeResult.reason.clientOrderIds, ['caller-1', 'caller-2']);
  assert.equal(writeResult.reason.clientOrderId, undefined);
  assert.equal(readResult.reason.outcome, undefined);
  assert.equal(readResult.reason.command, 'getAccount');
  assert.equal(requestSignal.aborted, false);
  assert.equal(r.host.requests.size, 1);
  assert.equal(r.calls.length, 2);
  assert.equal(r.host.dead, false);
  // Expiry ends caller waiting; late native work and frames remain admissible.
  done(r.host, 1, '{bad late JSON');
  finish({ status: 200, body: new Uint8Array() });
  await io;
  assert.equal(r.host.requests.size, 0);
  assert.equal(r.calls.length, 2);
});

test('an interrupted Lighter account-tier change is an unknown write outcome', async () => {
  const r = rig({ commandTimeoutMs: 10 });
  const tier = r.host.command({ op: 'setAccountTier', tier: 'premium' });
  r.advance(10);
  await assert.rejects(tier, (error) => error instanceof CommandTimeoutError
    && error.command === 'setAccountTier' && error.outcome === 'unknown');
});

test('known completion wins once, clears its deadline, and ignores malformed duplicate done', async () => {
  const r = rig({ commandTimeoutMs: 10 });
  const result = r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'one' }] });
  const staleTimer = [...r.timers.values()][0].fn;
  done(r.host, 1, '["accepted"]');
  staleTimer();
  done(r.host, 1, '{malformed duplicate');
  assert.deepEqual(await result, ['accepted']);
  assert.equal(r.cleared.length, 1);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});

test('malformed success JSON rejects its command and clears the deadline without losing siblings', async () => {
  const r = rig();
  const bad = r.host.command({ op: 'getAccount' });
  const good = r.host.command({ op: 'getAccount' });
  const rejected = assert.rejects(bad, (error) => error instanceof CommandProtocolError && error.cause instanceof SyntaxError && error.outcome === undefined);
  r.host.run(JSON.stringify([{ op: 'done', command: 1, result: '{bad' }, { op: 'done', command: 2, result: '123' }]));
  await rejected;
  assert.equal(await good, 123);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});

test('malformed action batches and native validation failures settle admission without a deadline leak', async () => {
  for (const output of ['{bad', '{}']) {
    const r = rig({}, { command: () => output });
    await assert.rejects(r.host.command({ op: 'getAccount' }));
    assert.equal(r.host.commands.size, 0);
    assert.equal(r.timers.size, 0);
    assert.equal(r.host.dead, false);
  }
  const r = rig();
  const circular = { op: 'placeOrders' };
  circular.self = circular;
  await assert.rejects(r.host.command(circular), TypeError);
  assert.equal(r.calls.length, 0);
  assert.equal(r.host.commands.size, 0);
});

test('normal disposal settles all callers despite failures in every cleanup adapter', async () => {
  const r = rig();
  let closed = 0;
  let aborted = 0;
  let disposed = 0;
  r.transport.clearTimeout = () => { throw new Error('clear failed'); };
  r.transport.dispose = () => { disposed++; throw new Error('dispose failed'); };
  r.host.requests.set(1, { abort() { aborted++; throw new Error('abort failed'); } });
  r.host.sockets.set(3, { close() { closed++; throw new Error('close failed'); } });
  r.host.timers.set(4, 100);
  const pending = Promise.allSettled([
    r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'one' }] }),
    r.host.command({ op: 'getAccount' }),
  ]);
  r.host.dispose();
  const [write, read] = await pending;
  assert.ok(write.reason instanceof EngineDisposedError);
  assert.equal(write.reason.code, 'ENGINE_DISPOSED');
  assert.equal(write.reason.outcome, 'unknown');
  assert.equal(write.reason.clientOrderId, 'one');
  assert.deepEqual(write.reason.clientOrderIds, ['one']);
  assert.equal(read.reason.outcome, undefined);
  assert.equal(aborted, 1);
  assert.equal(closed, 1);
  assert.equal(disposed, 1);
  for (const key of ['commands', 'requests', 'sockets', 'timers']) assert.equal(r.host[key].size, 0);
  r.advance(DEFAULT_COMMAND_TIMEOUT_MS);
  assert.equal(r.host.dead, false);
  await assert.rejects(r.host.command({ op: 'placeOrders' }), (error) => error.code === 'ENGINE_DISPOSED' && error.outcome === undefined);
  assert.throws(() => r.host.snapshot(), EngineDisposedError);
  assert.throws(() => r.host.capabilities(), EngineDisposedError);
  assert.equal(r.calls.length, 2);
  r.host.dispose();
  assert.equal(disposed, 1);
});

test('timer clear failure cannot suppress a known success or known partial rejection', async () => {
  const r = rig();
  r.transport.clearTimeout = () => { throw new Error('clear failed'); };
  const good = r.host.command({ op: 'getAccount' });
  const bad = r.host.command({ op: 'placeOrders' });
  const rejected = assert.rejects(bad, (error) => {
    assert.equal(error.outcome, undefined);
    assert.deepEqual(error.partialOrderIds, ['accepted']);
    assert.equal(error.failedOrderIndex, 1);
    return true;
  });
  r.host.run(JSON.stringify([{ op: 'done', command: 1, result: 'true' }, { op: 'done', command: 2,
    error: JSON.stringify({ message: 'rejected', partialOrderIds: ['accepted'], partialOrderCount: 1, totalOrderCount: 2, failedOrderIndex: 1 }) }]));
  assert.equal(await good, true);
  await rejected;
  r.advance(DEFAULT_COMMAND_TIMEOUT_MS);
  assert.equal(r.host.commands.size, 0);
});

test('unknown actions preserve batch tail completions before surfacing the first error', async () => {
  const r = rig();
  const first = r.host.command({ op: 'getAccount' });
  const second = r.host.command({ op: 'getAccount' });
  assert.throws(() => r.host.run(JSON.stringify([
    { op: 'future-action' }, { op: 'done', command: 1, result: '1' },
    { op: 'other-unknown' }, { op: 'done', command: 2, result: '2' },
  ])), /unknown engine action: future-action/);
  assert.equal(await first, 1);
  assert.equal(await second, 2);
  assert.equal(r.timers.size, 0);
  assert.equal(r.host.dead, false);
});

test('unknown actions from command output stay visible when own completion already won', async () => {
  for (const ownFirst of [false, true]) {
    const logs = [];
    const r = rig({}, {}, { onLog: (level, message) => logs.push({ level, message }) });
    const sibling = r.host.command({ op: 'getAccount' });
    r.engine.command = () => JSON.stringify([
      ...(ownFirst ? [{ op: 'done', command: 2, result: '2' }] : []),
      { op: 'new-action' }, { op: 'done', command: 1, result: '1' },
      ...(!ownFirst ? [{ op: 'done', command: 2, result: '2' }] : []),
    ]);
    assert.equal(await r.host.command({ op: 'getAccount' }), 2);
    assert.equal(await sibling, 1);
    assert.deepEqual(logs, [{ level: 'error', message: 'unknown engine action: new-action' }]);
    assert.equal(r.host.dead, false);
  }
});

test('unknown command actions reject still-pending callers and fall back to console after known completion', async (t) => {
  const r = rig({}, { command: () => '[{"op":"new-action"}]' });
  await assert.rejects(r.host.command({ op: 'getAccount' }), (error) => error.code === 'ENGINE_PROTOCOL_ERROR' && /unknown engine action/.test(error.cause.message) && error.outcome === undefined);
  assert.equal(r.timers.size, 0);
  const report = t.mock.method(console, 'error', () => {});
  r.engine.command = (json) => JSON.stringify([{ op: 'done', command: JSON.parse(json).command, result: 'true' }, { op: 'new-action' }]);
  assert.equal(await r.host.command({ op: 'getAccount' }), true);
  assert.equal(report.mock.calls.length, 1);
  assert.match(report.mock.calls[0].arguments[0].message, /unknown engine action/);
});

test('deadline setup failures after HTTP dispatch preserve unknown write outcomes without cancelling or replaying', async () => {
  for (const failure of ['timer', 'clock']) {
    const r = rig();
    const cause = new Error(`${failure} unavailable`);
    let requests = 0;
    let signal;
    let finish;
    let entries = 0;
    r.transport.request = (request) => {
      requests++;
      signal = request.signal;
      return new Promise((resolve) => { finish = resolve; });
    };
    r.engine.command = () => {
      entries++;
      return '[{"op":"http","request":1,"method":"POST","url":"https://example.test/orders","headers":[]}]';
    };
    r.engine.httpStart = r.engine.httpEnd = () => '[]';
    if (failure === 'timer') r.transport.setTimeout = () => { throw cause; };
    else {
      let reads = 0;
      r.transport.now = () => { if (++reads === 2) throw cause; return 0; };
    }
    await assert.rejects(r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'caller-1' }, { clientOrderId: 'caller-2' }] }), (error) => {
      assert.ok(error instanceof CommandDeadlineError);
      assert.equal(error.code, 'COMMAND_DEADLINE_FAILED');
      assert.equal(error.cause, cause);
      assert.equal(error.command, 'placeOrders');
      assert.equal(error.outcome, 'unknown');
      assert.deepEqual(error.clientOrderIds, ['caller-1', 'caller-2']);
      assert.doesNotMatch(error.message, /timed out|expired/);
      return true;
    });
    assert.equal(requests, 1);
    assert.equal(entries, 1);
    assert.equal(signal.aborted, false);
    assert.equal(r.host.dead, false);
    assert.equal(r.host.commands.size, 0);
    finish({ status: 200, body: new Uint8Array() });
    await new Promise(setImmediate);
    assert.equal(r.host.requests.size, 0);
    const sibling = rig({}, { command: (json) => JSON.stringify([{ op: 'done', command: JSON.parse(json).command, result: 'true' }]) });
    assert.equal(await sibling.host.command({ op: 'getAccount' }), true);
    assert.equal(sibling.host.dead, false);
    assert.equal(entries, 1);
  }
});

test('deadline setup failures on reads and failures before native dispatch do not invent unknown writes', async () => {
  const r = rig();
  const cause = new Error('timer unavailable');
  r.transport.setTimeout = () => { throw cause; };
  await assert.rejects(r.host.command({ op: 'getAccount' }), (error) => error instanceof CommandDeadlineError && error.cause === cause && error.outcome === undefined);
  const initialClockError = new Error('initial clock unavailable');
  r.transport.now = () => { throw initialClockError; };
  await assert.rejects(r.host.command({ op: 'placeOrders', clientOrderId: 'unsubmitted' }), (error) => error === initialClockError && error.outcome === undefined);
  assert.equal(r.calls.length, 1);
  assert.equal(r.host.commands.size, 0);
});

test('unsupported actions after a socket write reject with protocol attribution while processing unrelated completions', async () => {
  const r = rig();
  let sends = 0;
  r.host.sockets.set(7, { send() { sends++; }, close() {} });
  const sibling = r.host.command({ op: 'getAccount' });
  r.engine.command = () => '[{"op":"wsSend","socket":7,"text":"place-order"},{"op":"future-action"},{"op":"done","command":1,"result":"123"}]';
  await assert.rejects(r.host.command({ op: 'placeOrders', orders: [{ clientOrderId: 'caller' }] }), (error) => {
    assert.ok(error instanceof CommandProtocolError);
    assert.equal(error.code, 'ENGINE_PROTOCOL_ERROR');
    assert.match(error.cause.message, /unknown engine action: future-action/);
    assert.equal(error.command, 'placeOrders');
    assert.equal(error.outcome, 'unknown');
    assert.equal(error.clientOrderId, 'caller');
    assert.deepEqual(error.clientOrderIds, ['caller']);
    return true;
  });
  assert.equal(await sibling, 123);
  assert.equal(sends, 1);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
  assert.equal(r.host.dead, false);
  r.host.dispose();
});

test('malformed write success retains identity and unknown outcome rather than claiming rejection', async () => {
  const r = rig();
  const rejected = assert.rejects(r.host.command({ op: 'amendOrder', clientOrderId: 'caller' }), (error) => {
    assert.ok(error instanceof CommandProtocolError);
    assert.ok(error.cause instanceof SyntaxError);
    assert.equal(error.command, 'amendOrder');
    assert.equal(error.clientOrderId, 'caller');
    assert.equal(error.outcome, 'unknown');
    return true;
  });
  done(r.host, 1, '{malformed');
  await rejected;
  assert.equal(r.timers.size, 0);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.host.dead, false);
});

// A broken observer can neither reject a command (a write would look safely
// refused) nor skip the batch's `done` (TEALSTREET-NEXT-F87).
test('a log consumer throwing undefined neither rejects nor strands the pending command', async () => {
  const r = rig({}, { command: () => '[{"op":"event","code":"test.diagnostic","level":"info","message":"notice"}]' }, { onLog() { throw undefined; } });
  const result = r.host.command({ op: 'getAccount' });
  assert.equal(r.host.commands.size, 1);
  done(r.host, 1);
  assert.equal(await result, 'done');
  assert.equal(r.timers.size, 0);
  assert.equal(r.host.dead, false);
});

test('observer failures are not reclassified as unknown actions or engine death, and keep the batch', async () => {
  const r = rig({}, {}, { onLog() { throw new WebAssembly.RuntimeError('consumer log failure'); } });
  const result = r.host.command({ op: 'getAccount' });
  r.host.run('[{"op":"event","code":"test.diagnostic","level":"error","message":"notice"},{"op":"done","command":1,"result":"1"}]');
  assert.equal(await result, 1);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.host.dead, false);
});

for (const [name, action, handlers] of [
  ['event', { op: 'event', code: 'test.diagnostic', level: 'warn', message: 'notice' }, { onEvent() { throw new Error('listener'); } }],
  ['deactivate', { op: 'deactivate' }, { onDeactivate() { throw new Error('listener'); } }],
  ['startupFailed', { op: 'startupFailed', detail: {} }, { onStartupFailed() { throw new Error('listener'); } }],
]) {
  test(`a throwing ${name} observer is reported once and cannot skip a later completion`, async () => {
    const logs = [];
    const r = rig({}, {}, { ...handlers, onLog(level, message) { logs.push([level, message]); } });
    const result = r.host.command({ op: 'cancelOrders', ids: ['1'] });
    r.host.run(JSON.stringify([action, { op: 'done', command: 1, result: '[]' }]));
    assert.deepEqual(await result, []);
    assert.equal(logs.length, 1);
    assert.equal(logs[0][0], 'warning');
    assert.match(logs[0][1], new RegExp(`^Engine observer callback failed: ${name === 'event' ? 'onEvent test\\.diagnostic' : `on${name[0].toUpperCase()}${name.slice(1)}`} threw Error at `));
    assert.equal(r.host.dead, false);
  });
}

// Review A on #4274: a V8 stack starts `Name: message`, which can look like a frame.
for (const [label, stack, frame] of [
  ['a V8 message line that ends like a frame', 'Error: trader@example.com apiKey=AKIAPRIVATE at 12:57:51\n    at Object.onEvent (https://app.test/a.js:3:4)', 'Object.onEvent (https://app.test/a.js:3:4)'],
  ['a message-only V8 stack', 'Error: secret@PRIVATE:1:2', 'no frame'],
  ['URL userinfo and a query holding colons', '    at fn (https://user:PRIVATE@app.test/b.js?sig=PRIVATE:x:9#PRIVATE:5:6)', 'fn (https://app.test/b.js:5:6)'],
  ['a Gecko frame', 'receiveEvent@https://app.test/c.js?v=PRIVATE:7:8\nnext@https://app.test/d.js:1:1', 'receiveEvent (https://app.test/c.js:7:8)'],
  ['a Gecko-shaped line that is no URL', 'PRIVATE@PRIVATE:1:2', 'no frame'],
  ['a data: frame', '    at x (data:text/javascript,PRIVATE:1:2)', 'x (data::1:2)'],
  ['a blob: frame', '    at y (blob:https://app.test/0b6e-PRIVATE:3:4)', 'y (blob:https://app.test:3:4)'],
]) {
  test(`an observer failure report keeps only a real frame's origin and path: ${label}`, () => {
    const logs = [];
    const thrown = Object.assign(new Error('PRIVATE'), { stack });
    const r = rig({}, {}, { onEvent() { throw thrown; }, onLog(level, message) { logs.push([level, message]); } });
    r.host.run('[{"op":"event","code":"orders.refresh","level":"warn","message":"notice"}]');
    assert.deepEqual(logs, [['warning', `Engine observer callback failed: onEvent orders.refresh threw Error at ${frame}`]]);
    assert.doesNotMatch(logs[0][1], /PRIVATE|trader|AKIA/);
  });
}

// Review A on #4274: socket failures log through onLog inside the batch too.
for (const [label, connect, batch] of [
  ['a connect that throws', () => { throw new Error('dial'); },
    [{ op: 'wsConnect', socket: 1, url: 'wss://venue.test', channel: 'private' }]],
  ['a send that throws', () => ({ send() { throw new Error('send'); }, close() {} }),
    [{ op: 'wsSend', socket: 1, text: 'cancel' }]],
  ['upgrade headers the transport cannot send', () => { throw new Error('unreachable'); },
    [{ op: 'wsConnect', socket: 1, url: 'wss://venue.test', channel: 'private', headers: [['x-api-key', 'k']] }]],
]) {
  test(`a throwing log consumer on ${label} cannot skip the batch's done, and the socket still closes`, async () => {
    const closed = [];
    const logs = [];
    const r = rig({}, { wsClose(id, code) { closed.push([id, code]); return '[]'; } }, {
      onLog(level, message) { logs.push([level, message]); if (!message.startsWith('Engine observer')) throw new Error('listener'); },
    });
    r.transport.connect = connect;
    const result = r.host.command({ op: 'cancelOrders', ids: ['1'] });
    if (batch[0].op === 'wsSend') r.host.run(JSON.stringify([{ op: 'wsConnect', socket: 1, url: 'wss://venue.test', channel: 'private' }]));
    r.host.run(JSON.stringify([...batch, { op: 'done', command: 1, result: '[]' }]));
    assert.deepEqual(await result, []);
    assert.match(logs.at(-1)[1], /^Engine observer callback failed: onLog threw Error at /);
    r.advance(1_000);
    assert.deepEqual(closed, [[1, 1006]]);
    assert.equal(r.host.dead, false);
  });
}

// Review A on #4274 (bee2f1d7): an 8 KiB `at` + whitespace line took 6 s on the write path.
test('an observer failure summary stays linear on pathological stack lines', () => {
  const logs = [];
  const thrown = Object.assign(new Error('x'), { stack: `    at${' '.repeat(8_000)}(` });
  const r = rig({}, {}, { onEvent() { throw thrown; }, onLog(level, message) { logs.push([level, message]); } });
  const started = performance.now();
  r.host.run('[{"op":"event","code":"orders.refresh","level":"warn","message":"notice"}]');
  assert.ok(performance.now() - started < 500, `took ${performance.now() - started} ms`);
  assert.deepEqual(logs, [['warning', 'Engine observer callback failed: onEvent orders.refresh threw Error at no frame']]);
});

// The report must not depend on the listener that may be broken, nor toast the trader:
// with a diagnostic sink it never reaches onLog, even when every onLog listener throws.
test('the first observer failure reaches onHostDiagnostic as a closed record even when the log listener throws', async () => {
  const diagnostics = [];
  const logged = [];
  const r = rig({}, {}, {
    onEvent() { throw Object.assign(new Error('PRIVATE'), { stack: 'Error: PRIVATE\n    at receiveEvent (https://app.test/chunk.js?k=PRIVATE:12:34)' }); },
    onLog(level, message) { logged.push([level, message]); throw new Error('error listener'); },
    onHostDiagnostic(diagnostic) { diagnostics.push(diagnostic); },
  });
  const result = r.host.command({ op: 'cancelOrders', ids: ['1'] });
  const event = { op: 'event', code: 'orders.refresh', level: 'error', message: 'PRIVATE' };
  r.host.run(JSON.stringify([event, { op: 'done', command: 1, result: '[]' }]));
  assert.deepEqual(await result, []);
  assert.deepEqual(diagnostics, [{
    code: 'host.observer_failed', handler: 'onEvent', eventCode: 'orders.refresh', errorName: 'Error',
    frame: 'receiveEvent (https://app.test/chunk.js:12:34)',
  }]);
  assert.equal(Object.isFrozen(diagnostics[0]), true);
  assert.deepEqual(logged, [], 'the report never goes through onLog, at any level');
  r.host.run(JSON.stringify([event]));
  assert.equal(diagnostics.length, 1, 'once per host');
  assert.doesNotMatch(JSON.stringify(diagnostics), /PRIVATE/);
});

test('a throwing onHostDiagnostic falls back to an onLog warning, never an error', () => {
  const logs = [];
  const r = rig({}, {}, {
    onDeactivate() { throw new TypeError('listener'); },
    onLog(level, message) { logs.push([level, message]); },
    onHostDiagnostic() { throw new Error('sink'); },
  });
  r.host.run('[{"op":"deactivate"}]');
  assert.equal(logs.length, 1);
  assert.equal(logs[0][0], 'warning');
  assert.match(logs[0][1], /^Engine observer callback failed: onDeactivate threw TypeError at /);
});

test('an observer failure report is closed, and reported only once per host', async () => {
  const logs = [];
  const warned = [];
  const original = console.warn;
  console.warn = (value) => warned.push(value);
  try {
    const leaky = Object.assign(new Error('secret=PRIVATE body {"key":"PRIVATE"}'), {
      stack: 'Error: secret=PRIVATE\n    at receiveEvent (https://app.test/chunk.js?token=PRIVATE#frag:12:34)\n    at next (https://app.test/other.js:1:2)',
    });
    let throws = leaky;
    const r = rig({}, {}, { onEvent() { throw throws; }, onLog(level, message) { logs.push([level, message]); } });
    const event = '{"op":"event","code":"orders.refresh","level":"warn","message":"PRIVATE"}';
    r.host.run(`[${event}]`);
    assert.deepEqual(logs, [['warning', 'Engine observer callback failed: onEvent orders.refresh threw Error at receiveEvent (https://app.test/chunk.js:12:34)']]);
    throws = 'PRIVATE';
    r.host.run(`[${event}]`);
    assert.equal(logs.length, 1, 'repeats reach only the console');
    assert.equal(warned.length, 1);
    assert.match(warned[0].message, /onEvent orders\.refresh threw string at no frame$/);
    assert.doesNotMatch(JSON.stringify(logs) + warned[0].message, /PRIVATE/);
  } finally {
    console.warn = original;
  }
});

test('native trap retains EngineDeadError and clears pending command deadlines', async () => {
  let deaths = 0;
  const r = rig({}, { start() { throw new WebAssembly.RuntimeError('unreachable'); } }, { onDead() { deaths++; } });
  const result = r.host.command({ op: 'placeOrders', clientOrderId: 'caller' });
  const rejected = assert.rejects(result, (error) => error instanceof EngineDeadError && error.outcome === 'unknown' && error.clientOrderId === 'caller');
  r.host.start();
  await rejected;
  assert.equal(r.timers.size, 0);
  assert.equal(deaths, 1);
  assert.equal(r.host.dead, true);
});

test('command deadlines use the replay virtual clock and leave sibling hosts isolated', async () => {
  const clock = new ReplayClock(1_000, true);
  clock.install();
  try {
    const transport = { now: () => Date.now(), setTimeout: (fn, ms) => setTimeout(fn, ms), clearTimeout: (timer) => clearTimeout(timer) };
    const first = new EngineHost({ command: () => '[]' }, transport, {}, { commandTimeoutMs: 20 });
    const sibling = new EngineHost({ command: () => '[]' }, transport, {}, { commandTimeoutMs: 50 });
    const rejected = assert.rejects(first.command({ op: 'getAccount' }), CommandTimeoutError);
    const result = sibling.command({ op: 'getAccount' });
    clock.start();
    await clock.advance(20);
    await rejected;
    assert.equal(first.commands.size, 0);
    assert.equal(sibling.commands.size, 1);
    done(sibling, 1, 'true');
    assert.equal(await result, true);
    assert.equal(clock.timers.size, 0);
  } finally {
    clock.restore();
  }
});

test('a history.incomplete event naming the command marks its rows incomplete', async () => {
  const r = rig();
  const flagged = r.host.command({ op: 'fetchIncome' });
  const other = r.host.command({ op: 'fetchIncome' });
  r.host.run(JSON.stringify([
    { op: 'event', level: 'warn', code: 'history.incomplete', message: 'truncated', fields: { command: 1 } },
    { op: 'done', command: 1, result: '[{"id":"a"}]' },
    { op: 'done', command: 2, result: '[{"id":"b"}]' },
  ]));
  const rows = await flagged;
  assert.equal(rows.incomplete, true);
  assert.deepEqual(Object.keys(rows), ['0'], 'still a plain array to existing callers');
  assert.equal(JSON.stringify(rows), '[{"id":"a"}]');
  assert.equal((await other).incomplete, undefined);
});


test('a rounded opening size rides the order IDs of its own command (TEAL-1400)', async () => {
  const events = [];
  const logs = [];
  const r = rig({}, {}, { onEvent: (event) => events.push(event.code), onLog: (...line) => logs.push(line) });
  const cut = r.host.command({ op: 'placeOrders' });
  const whole = r.host.command({ op: 'placeOrders' });
  const amend = r.host.command({ op: 'amendOrder' });
  const rounded = (command, index) => ({ op: 'event', level: 'info', code: 'order.size_rounded', message: 'cut',
    fields: { command, index, symbol: 'DOGEUSDT', entered: 1.5, rounded: 1 } });
  r.host.run(JSON.stringify([
    rounded(1, 0), rounded(1, 2), rounded(3, 0),
    { op: 'done', command: 1, result: '["a","b","c"]' },
    { op: 'done', command: 2, result: '["d"]' },
    { op: 'done', command: 3, result: '{"orderIds":["e"],"clientOrderId":"x"}' },
  ]));
  const size = (index) => ({ index, symbol: 'DOGEUSDT', entered: 1.5, rounded: 1 });
  const ids = await cut;
  assert.deepEqual(ids.roundedSizes, [size(0), size(2)]);
  assert.deepEqual(Object.keys(ids), ['0', '1', '2'], 'still plain order IDs to existing callers');
  assert.equal((await whole).roundedSizes, undefined);
  assert.deepEqual((await amend).orderIds.roundedSizes, [size(0)]);
  assert.ok(!events.includes('order.size_rounded'), 'no listener is told');
  assert.deepEqual(logs, Array.from({ length: 3 }, () => ['info', 'cut']));
});

test('what a sized order went out as rides the order IDs of its own command (TEAL-1400)', async () => {
  const events = [];
  const r = rig({}, {}, { onEvent: (event) => events.push(event.code) });
  const placed = r.host.command({ op: 'placeOrders' });
  const sizes = [
    { index: 0, symbol: 'DOGEUSDT', unit: 'base', sent: 100, entered: 150 },
    { index: 1, symbol: 'BTCUSD', unit: 'quote', sent: 500 },
  ];
  r.host.run(JSON.stringify([
    ...sizes.map((size) => ({ op: 'event', level: 'info', code: 'order.size_sent', message: 'sent',
      fields: { command: 1, ...size } })),
    { op: 'done', command: 1, result: '["a","b"]' },
  ]));
  const ids = await placed;
  assert.deepEqual(ids.sentSizes, sizes);
  assert.deepEqual(Object.keys(ids), ['0', '1']);
  assert.equal(ids.roundedSizes, undefined);
  assert.deepEqual(events, [], 'no listener is told');

  // A batch that fails after some of it was sent says so on its error.
  const size = { op: 'event', level: 'info', code: 'order.size_sent', message: 'sent' };
  const partly = r.host.command({ op: 'placeOrders' });
  const unsized = r.host.command({ op: 'placeOrders' });
  r.host.run(
    JSON.stringify([
      { ...size, fields: { command: 2, ...sizes[1] } },
      ...[2, 3].map((command) => ({
        op: 'done',
        command,
        error: 'Too small.',
        detail: { message: 'Too small.', partial: { orderIds: ['a'], total: 2 } },
      })),
    ]),
  );
  const failure = await partly.catch((error) => error);
  assert.deepEqual([failure.message, failure.partialOrderIds, failure.sentSizes], ['Too small.', ['a'], [sizes[1]]]);
  assert.ok(!('sentSizes' in (await unsized.catch((error) => error))));
});

test("an incomplete event's closed reason code rides the rows, never its message", async () => {
  const r = rig();
  const reasoned = r.host.command({ op: 'fetchFills' });
  const bare = r.host.command({ op: 'fetchFills' });
  r.host.run(JSON.stringify([
    { op: 'event', level: 'warn', code: 'history.incomplete', message: 'venue said: ip 1.2.3.4', fields: { command: 1, reason: 'cursorStalled' } },
    { op: 'event', level: 'warn', code: 'history.incomplete', message: 'older engine', fields: { command: 2 } },
    { op: 'done', command: 1, result: '[{"id":"a"}]' },
    { op: 'done', command: 2, result: '[{"id":"b"}]' },
  ]));
  const rows = await reasoned;
  assert.equal(rows.incomplete, true);
  assert.equal(rows.incompleteReason, 'cursorStalled');
  assert.deepEqual(Object.keys(rows), ['0'], 'the reason is not enumerable either');
  const older = await bare;
  assert.equal(older.incomplete, true);
  assert.equal(older.incompleteReason, undefined);
});

const coverageEvent = (command) => ({
  op: 'event', level: 'warn', code: 'history.incomplete', message: 'partial history', fields: { command },
});

test('native WEEX incomplete fixture flags retained income only for its pending caller', async () => {
  const event = JSON.parse(readFileSync(new URL('../../../venues/weex/tests/fixtures/incomplete-query-event.json', import.meta.url), 'utf8'));
  const events = [[], []];
  const r = rig();
  const first = r.host.command({ op: 'fetchIncome' }, { onEvent: (event) => {
    assert.equal(r.host.commands.size, 2, 'marker arrives before either completion');
    events[0].push(event);
  } });
  const second = r.host.command({ op: 'fetchIncome' }, { onEvent: (event) => events[1].push(event) });
  r.host.run(JSON.stringify([
    event,
    { op: 'done', command: 1, result: '[{"tranId":"kept"}]' },
    { op: 'done', command: 2, result: '[]' },
  ]));
  const retained = await first;
  assert.equal(retained.incomplete, true);
  assert.deepEqual([...retained], [{ tranId: 'kept' }]);
  const { op, ...notice } = event;
  assert.equal(op, 'event');
  assert.deepEqual(events, [[notice], []]);
  assert.equal((await second).incomplete, undefined);
  assert.equal(r.host.commands.size, 0);
});

test('per-command event observer is installed before synchronous dispatch and sees coverage before done', async () => {
  const events = [];
  const r = rig({}, { command(json) {
    const { command, timeoutMs, ...input } = JSON.parse(json);
    assert.deepEqual(input, { op: 'fetchFills' }, 'observer stays outside native JSON');
    assert.equal(timeoutMs, DEFAULT_COMMAND_TIMEOUT_MS);
    return JSON.stringify([coverageEvent(command), { op: 'done', command, result: '[]' }]);
  } });
  const result = await r.host.command({ op: 'fetchFills' }, { onEvent(event) {
    assert.equal(r.host.commands.size, 1);
    events.push(event);
  } });
  assert.equal(events.length, 1);
  assert.equal(events[0].fields.command, 1);
  assert.equal(result.incomplete, true);
  assert.deepEqual(Object.keys(result), []);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});

test('per-command events stay with pending requests and malformed, unknown and timed-out IDs have no observer', async () => {
  const firstEvents = [];
  const secondEvents = [];
  const r = rig({ commandTimeoutMs: 5 });
  const first = r.host.command({ op: 'fetchFills' }, { onEvent: (event) => firstEvents.push(event) });
  const second = r.host.command({ op: 'fetchFills' }, { onEvent: (event) => secondEvents.push(event) });
  r.host.run(JSON.stringify([coverageEvent(2), ...['1', null, true, 1.5, -1, 0x1_0000_0000, 999].map(coverageEvent)]));
  assert.equal(firstEvents.length, 0);
  assert.equal(secondEvents.length, 1);
  done(r.host, 2, '[]');
  assert.equal((await second).incomplete, true);
  const expired = assert.rejects(first, CommandTimeoutError);
  r.advance(5);
  await expired;
  r.host.run(JSON.stringify([coverageEvent(1), coverageEvent(2)]));
  assert.equal(firstEvents.length, 0);
  assert.equal(secondEvents.length, 1);
  assert.equal(r.host.commands.size, 0);
});

test('a throwing command event observer cannot replace completion or erase the incomplete flag', async () => {
  const logs = [];
  const r = rig({}, { command(json) {
    const { command } = JSON.parse(json);
    return JSON.stringify([coverageEvent(command), { op: 'done', command, result: '[]' }]);
  } }, { onLog: (level, message) => logs.push({ level, message }) });
  const result = await r.host.command({ op: 'fetchFills' }, { onEvent() { throw new Error('observer broke'); } });
  assert.equal(result.incomplete, true);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
  assert.ok(logs.some(({ message }) => message === 'Command diagnostic callback failed'));
});


test('invalid command observers reject before native dispatch', async () => {
  for (const onEvent of [null, true, 1, {}]) {
    const r = rig();
    await assert.rejects(r.host.command({ op: 'placeOrders' }, { onEvent }), TypeError);
    assert.equal(r.calls.length, 0);
    assert.equal(r.host.commands.size, 0);
  }
  const r = rig();
  await assert.rejects(r.host.command({ op: 'placeOrders' }, {
    get onEvent() { throw new Error('observer getter failed'); },
  }), /observer getter failed/);
  assert.equal(r.calls.length, 0);
});

test('native WEEX empty-fill fixture flags retained rows incomplete only for its caller', async () => {
  const event = JSON.parse(readFileSync(new URL('../../../venues/weex/tests/fixtures/empty-fill-incomplete-query-event.json', import.meta.url), 'utf8'));
  const observed = [[], []];
  const r = rig();
  const first = r.host.command({ op: 'fetchFills' }, { onEvent: (event) => {
    assert.equal(r.host.commands.size, 2, 'owned marker precedes completion');
    observed[0].push(event);
  } });
  const second = r.host.command({ op: 'fetchFills' }, { onEvent: (event) => observed[1].push(event) });
  r.host.run(JSON.stringify([event, { op: 'done', command: 1, result: '[{"id":"good","price":69000,"qty":0.01}]' }, { op: 'done', command: 2, result: '[]' }]));
  const rows = await first;
  assert.equal(rows.incomplete, true);
  assert.deepEqual([...rows], [{ id: 'good', price: 69000, qty: 0.01 }]);
  assert.equal(JSON.stringify(rows), '[{"id":"good","price":69000,"qty":0.01}]');
  assert.equal((await second).incomplete, undefined);
  assert.deepEqual(observed, [[{ level: event.level, code: event.code, message: event.message, fields: event.fields }], []]);
  assert.equal(r.host.commands.size, 0);
});

test('direct schedule ingress refuses numbers that JSON would turn into a clear', async () => {
  const r = rig();
  for (const time of [NaN, Infinity, -Infinity, 1.5, -1, Number.MAX_SAFE_INTEGER + 1, '123', false]) {
    const pending = r.host.command({ op: 'scheduleCancel', time });
    assert.equal(r.calls.length, 0, 'invalid time must not reach JSON/native');
    await assert.rejects(pending, (error) => error.kind === 'invalidInput' && error.outcome === 'notSent');
  }
  assert.deepEqual(r.calls, []);
  for (const time of [null, undefined, 1_800_000_030_000]) {
    const pending = r.host.command({ op: 'scheduleCancel', time });
    const call = r.calls.at(-1);
    done(r.host, call.command, '[]');
    await pending;
    assert.equal(call.time, time);
  }
});

test('reply commands carry the effective caller wait into the engine envelope', () => {
  const r = rig({ commandTimeoutMs: 20_000 });
  r.host.command({ op: 'getAccount' });
  r.host.command({ op: 'fetchHistoricalOrders' }, { timeoutMs: 300_000 });
  r.host.command({ op: 'setPollScale', scale: 2 });
  assert.deepEqual(r.calls.map((call) => [call.op, call.timeoutMs]), [
    ['getAccount', 20_000],
    ['fetchHistoricalOrders', 300_000],
    ['setPollScale', undefined],
  ]);
  const d = rig();
  d.host.command({ op: 'getAccount' });
  assert.equal(d.calls[0].timeoutMs, DEFAULT_COMMAND_TIMEOUT_MS);
});


test('known address setup retirement without negotiated support disposes the host', () => {
  const r = rig();
  assert.throws(() => r.host.execute({ op: 'retireAddressSetup', task: 1, token: 'foreign' }), EngineDisposedError);
  assert.equal(r.host.disposed, true);
  assert.equal(r.host.commands.size, 0);
  assert.equal(r.timers.size, 0);
});


test('later-page closed diagnostics follow only their owning incomplete result', async () => {
  const r = rig();
  const partial = r.host.command({ op: 'fetchClosedPositions' });
  const other = r.host.command({ op: 'fetchClosedPositions' });
  r.host.run(JSON.stringify([
    { op: 'event', level: 'warn', code: 'history.incomplete', message: 'PRIVATE_CANARY', fields: {
      command: 1, reason: 'laterPageFailed', historyOperation: 'bybitClosedPnl',
      historyFailureKind: 'rateLimited', historyVenueCode: '10006', raw: 'PRIVATE_CANARY',
    } },
    { op: 'done', command: 1, result: '[{"id":"accepted"}]' },
    { op: 'done', command: 2, result: '[]' },
  ]));
  const rows = await partial;
  assert.deepEqual(rows.historyFailure, { operation: 'bybitClosedPnl', kind: 'rateLimited', venueCode: '10006' });
  assert.equal(rows.incompleteReason, 'laterPageFailed');
  assert.equal(Object.getOwnPropertyDescriptor(rows, 'historyFailure').enumerable, false);
  assert.equal(JSON.stringify(rows), '[{"id":"accepted"}]');
  assert.equal((await other).historyFailure, undefined);
});

test('malformed later-page metadata cannot smuggle values or mark ordinary results', async () => {
  for (const fields of [
    { reason: 'pageBudget', historyOperation: 'bybitClosedPnl', historyFailureKind: 'network' },
    { reason: 'laterPageFailed', historyOperation: 'PRIVATE_CANARY', historyFailureKind: 'network' },
    { reason: 'laterPageFailed', historyOperation: 'bybitOrders', historyFailureKind: 'PRIVATE_CANARY' },
    { reason: 'laterPageFailed', historyOperation: 'bybitOrders', historyFailureKind: 'network', historyVenueCode: 'PRIVATE_CANARY' },
  ]) {
    const r = rig();
    const promise = r.host.command({ op: 'fetchClosedPositions' });
    r.host.run(JSON.stringify([
      { op: 'event', level: 'warn', code: 'history.incomplete', message: 'PRIVATE_CANARY', fields: { command: 1, ...fields } },
      { op: 'done', command: 1, result: '[]' },
    ]));
    assert.equal((await promise).historyFailure, undefined);
  }
});
for (const op of ['placeOrders', 'cancelOrders', 'cancelOrdersWithSymbols', 'cancelVisibleOrder', 'coverFilledPart', 'amendOrder',
  'amendOrderWithSymbol', 'cancelSymbolOrders', 'setLeverage', 'setMarginType', 'setPositionMode',
  'setStpMode', 'setAccountTier', 'scheduleCancel']) {
  test(`settled write errors retain only the captured command name: ${op}`, async () => {
    const r = rig();
    const command = { op, orders: [], ids: [] };
    const pending = r.host.command(command).catch((error) => error);
    command.op = 'private-apiKey-canary';
    r.host.run(JSON.stringify([{ op: 'done', command: r.calls[0].command, error: 'OKX 1: ',
      detail: { message: 'OKX 1: ', kind: 'rejected', venueCode: '1', command: 'private-apiKey-canary' } }]));
    const error = await pending;
    assert.equal(error.command, op);
    assert.equal(error.message, 'OKX 1: ');
    assert.equal(error.kind, 'rejected');
    assert.equal(error.venueCode, '1');
    assert.equal(error.outcome, undefined);
    assert.ok(!JSON.stringify(error).includes('private-apiKey-canary'));
    r.host.dispose();
  });
}

for (const op of ['fetchOHLCV', 'private-apiKey-canary']) {
  test(`settled error does not tag an unlisted caller command: ${op}`, async () => {
    const r = rig();
    const pending = r.host.command({ op }).catch((error) => error);
    r.host.run(JSON.stringify([{ op: 'done', command: r.calls[0].command, error: 'refused',
      detail: { message: 'refused', command: 'private-apiKey-canary' } }]));
    assert.equal((await pending).command, undefined);
    r.host.dispose();
  });
}
