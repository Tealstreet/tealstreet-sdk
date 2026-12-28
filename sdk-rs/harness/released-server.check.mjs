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
  for (const secret of [account.apiKey, account.secret, account.proxyToken]) assert(!output.includes(secret), output);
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
    ]);
    assert(passed);
    const [path, ...messages] = received;
    assert.equal(path, '/account?proxyToken=synthetic-token');
    assert.deepEqual(messages.map(({ t, d }) => d.op ?? t), ['delegated-key-req', 'init', 'subscribeOHLCV', 'dispose']);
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
});

test('a missing item, a refusal and a fenced user each fail with the reason', async () => {
  const answer = serve('bybit');
  const cases = [
    [(message, reply) => message.d.op !== 'subscribeOHLCV' && answer(message, reply),
      'FAIL bybit candles: nothing arrived within 1 s', { timeoutMs: 1_000 }],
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
