// The one-server check against a scripted server that sends this checkout's real account records.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { WebSocketServer } from 'ws';
import { checkServer } from './released-server.mjs';

const RECORDS = new URL('./out/account-records/', import.meta.url);
const HANDOVER = { publicKey: `${'A'.repeat(42)}k=`, attemptId: 'attempt', bootId: 'boot' };
const WALLET = {
  exchange: 'Hyperliquid', apiKey: `0x${'1'.repeat(40)}`, secret: `0x${'2'.repeat(64)}`, proxyToken: 'synthetic-token',
};
const PAIR = { exchange: 'bybit', apiKey: 'synthetic-key', secret: 'synthetic-secret', proxyToken: 'synthetic-token' };
const STILL_THERE = 'THE ACCOUNT IS STILL ON THE SERVER';

/** One candle of the record's first market, appended to the record as section 6. */
function withCandle(record) {
  const at = record.length;
  const frame = Buffer.concat([record, Buffer.alloc(72)]);
  frame.writeUInt16LE(frame.readUInt16LE(6) + 1, 6);
  frame.writeUInt16LE(6, at);
  frame.writeUInt32LE(64, at + 4);
  frame.writeUInt32LE(1, at + 8);
  [1_760_000_000_000, 100, 101, 99, 100, 5].forEach((value, i) => frame.writeDoubleLE(value, at + 24 + i * 8));
  return frame;
}

/** Runs the check against `onMessage`, which answers each client message through `reply(op, fields)`. */
async function run(account, onMessage, options = {}) {
  const server = new WebSocketServer({ port: 0, host: '127.0.0.1', ...options.server });
  await once(server, 'listening');
  const received = [];
  const closed = [];
  server.on('connection', (socket, request) => {
    received.push(request.url);
    closed.push(once(socket, 'close'));
    socket.on('message', (text) => {
      const message = JSON.parse(text);
      received.push(message);
      const reply = (op, fields) =>
        socket.send(JSON.stringify({ t: 'msg', d: { op, accountName: message.d.accountName, ...fields } }));
      if (message.t === 'dispose') socket.removed = !options.keepsAccount;
      if (message.t === 'ping')
        socket.send(JSON.stringify({ t: 'pong', d: { accounts: socket.removed ? [] : [received[1].d.accountName] } }));
      onMessage(message, reply, socket);
    });
  });
  const lines = [];
  let passed;
  try {
    passed = await checkServer({
      url: `http://127.0.0.1:${server.address().port}`,
      account,
      print: (line) => lines.push(line),
      timeoutMs: options.timeoutMs ?? 10_000,
    });
    await Promise.all(closed);
  } finally {
    server.close();
  }
  const output = lines.join('\n');
  for (const secret of [account.apiKey, account.secret, account.proxyToken, '://', 'proxyToken']) assert(!output.includes(secret), output);
  return { passed, lines, received };
}

const serve = (name, change = (record) => record) => {
  const record = change(readFileSync(new URL(`${name}.scxf`, RECORDS)));
  const frame = (bytes, snapshot) => ({ snapshot, data: bytes.toString('base64') });
  return ({ t, d }, reply) => {
    if (d.op === 'delegated-key-req') reply('delegated-key', HANDOVER);
    if (t === 'init') reply('frame', frame(record, true));
    if (d.op === 'subscribeOHLCV') reply('frame', frame(withCandle(record), false));
  };
};

test('everything arrived: one line per item, only reads sent, the account removed', async () => {
  for (const [name, account] of [['hyperliquid', WALLET], ['bybit', PAIR]]) {
    const { passed, lines, received } = await run(account, serve(name));
    assert.deepEqual(lines, [
      `ok   ${name} balance`, `ok   ${name} positions`, `ok   ${name} orders`, `ok   ${name} candles (BTCUSDT)`,
      `ok   ${name} account removed from the server`,
    ]);
    assert(passed);
    const [path, ...messages] = received;
    assert.equal(path, '/account?proxyToken=synthetic-token');
    assert.deepEqual(messages.map(({ t, d }) => d.op ?? t), ['delegated-key-req', 'init', 'subscribeOHLCV', 'dispose', 'ping']);
    const init = messages[1].d;
    assert(!JSON.stringify(init).includes(account.secret), 'the key leaves only sealed');
    assert.equal(init.signingMode, 'delegated');
    assert.equal(/^0x[0-9a-f]{40}$/.test(init.hyperliquidSignerAddress ?? ''), name === 'hyperliquid');
  }
});

test('a value the released app cannot read fails with the exchange and field', async () => {
  const unknown = (record) => {
    let offset = 16;
    while (record.readUInt16LE(offset) !== 19) offset += 8 + record.readUInt32LE(offset + 4);
    record.writeUInt32LE((record.readUInt32LE(offset + 12) | 0xf0) >>> 0, offset + 12);
    return record;
  };
  const { passed, lines, received } = await run(PAIR, serve('bybit', unknown));
  assert.equal(passed, false);
  assert.equal(lines[0], 'FAIL bybit balance: cancelAll = 15 is not readable by the released app');
  assert.equal(received.at(-1).t, 'init', 'an account that may run algos is not removed');
  assert(lines.at(-1).includes(`${STILL_THERE}: its orders never arrived`), lines.at(-1));
});

test('a missing item, a refusal and a fenced user each fail with the reason', async () => {
  const answer = serve('bybit');
  const cases = [
    [(message, reply) => message.d.op !== 'subscribeOHLCV' && answer(message, reply),
      'FAIL bybit candles: did not arrive within 1 s', { timeoutMs: 1_000 }],
    [(message, reply) => reply('error', { data: [`bad ${PAIR.apiKey}`, { initRefused: true }] }),
      'FAIL bybit balance: the server refused: ["bad [hidden]",{"initRefused":true}]'],
    [(message, reply, socket) => socket.close(4100, 'draining: reconnect'),
      'FAIL bybit balance: the server closed the connection (4100 draining: reconnect): it is draining, or the router holds no lease for this user here'],
    [() => {}, 'FAIL bybit balance: the server refused the connection: 401 Unauthorized',
      { server: { verifyClient: (info, done) => done(false, 401) } }],
  ];
  const results = await Promise.all(cases.map(([onMessage, , options]) => run(PAIR, onMessage, options)));
  results.forEach(({ passed, lines }, i) => {
    assert.equal(passed, false);
    assert.equal(lines.find((line) => line.startsWith('FAIL')), cases[i][1]);
  });
});

test('an error after the markets is printed, masked, before the missing item', async () => {
  const account = { ...PAIR, secret: 'quoted"and/slashed\\key' };
  const answer = serve('bybit');
  const detail = {
    secret: account.secret, url: `wss://host/account?proxyToken=${account.proxyToken}`, other: 'f'.repeat(30) + '1',
  };
  const { passed, lines } = await run(account, (message, reply) => {
    if (message.d.op !== 'subscribeOHLCV') return answer(message, reply);
    for (let i = 0; i < 2; i++) reply('error', { data: ['candles are not available', detail] });
  }, { timeoutMs: 1_000 });
  assert.equal(passed, false);
  assert.deepEqual(lines.slice(3), [
    'note bybit: the server said: ["candles are not available",{"secret":"[hidden]","url":"[address]","other":"[hidden]"}]',
    'FAIL bybit candles: did not arrive within 1 s',
    'ok   bybit account removed from the server',
  ]);
});

test('a failed start fails with the detail', async () => {
  const { passed, lines, received } = await run(PAIR, ({ t, d }, reply) => {
    if (d.op === 'delegated-key-req') reply('delegated-key', HANDOVER);
    if (t === 'init') reply('start-status', { data: { ok: false, detail: { message: `bad ${PAIR.apiKey}` } } });
  });
  assert.equal(passed, false);
  assert.equal(lines[0], 'FAIL bybit balance: the account did not start: {"message":"bad [hidden]"}');
  assert(lines[1].includes(STILL_THERE), lines[1]);
  assert.equal(received.at(-1).t, 'init');
});

test('a running chase or TWAP blocks the removal, and the run says so', async () => {
  // One row in the running chases (section 27) or TWAPs (28); each is empty in the record.
  const running = (section) => (record) => {
    let offset = 16;
    while (record.readUInt16LE(offset) !== section) offset += 8 + record.readUInt32LE(offset + 4);
    record.writeUInt32LE(10, offset + 8);
    record.writeUInt32LE(1, offset + 13);
    record.writeUInt8(7, offset + 17);
    return record;
  };
  const closing = serve('bybit');
  const cases = [
    [serve('bybit', running(27)), 'a chase or TWAP is running'],
    [serve('bybit', running(28)), 'a chase or TWAP is running'],
    [serve('bybit'), 'the server did not confirm the removal', { keepsAccount: true }],
    [(message, reply, socket) => (message.d.op === 'subscribeOHLCV' ? socket.close(1001) : closing(message, reply)),
      'the connection closed first'],
  ];
  const results = await Promise.all(cases.map(([onMessage, , options]) => run(PAIR, onMessage, options)));
  results.forEach(({ passed, lines, received }, i) => {
    assert.equal(passed, false);
    assert(lines.at(-1).includes(`${STILL_THERE}: ${cases[i][1]}. To remove it:`), lines.at(-1));
    assert.equal(received.some(({ t }) => t === 'dispose'), i === 2);
  });
});
