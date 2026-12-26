// Real WASM answering a Paradex admission challenge; Starknet.js is the independent verifier.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { createRequire } from 'node:module';
import test from 'node:test';
import { EngineHost } from '../hosts/wasm/js/host.mjs';
const { WasmEngine } = createRequire(import.meta.url)('../hosts/wasm/pkg/node/safe_cex_wasm.js');
const { ec } = createRequire(new URL('../../packages/safe-cex/package.json', import.meta.url))('starknet');
const scalar = `0x${'7'.padStart(64, '0')}`;
const subkey = ec.starkCurve.getStarkKey(scalar);
const publicPoint = ec.starkCurve.getPublicKey(scalar);
function request() {
  return { id: 'paradex-attempt', type: 'join-proof', exchangeName: 'paradex', accountName: 'account',
    instanceId: 'registration', joinProof: { version: 1, statement: {
      kind: 'tealstreet-admission-v1', attempt: 'paradex-attempt', identityDigest: Array(32).fill(17),
      nonce: Array(32).fill(34), issuedAtMs: 1000,
    } } };
}
function digest(statement) {
  const attempt = Buffer.from(statement.attempt);
  const len = Buffer.alloc(4); len.writeUInt32BE(attempt.length);
  const time = Buffer.alloc(8); time.writeBigUInt64BE(BigInt(statement.issuedAtMs));
  const sha = (...parts) => createHash('sha256').update(Buffer.concat(parts)).digest();
  const challenge = sha(Buffer.from('tealstreet/admission/challenge/v1\0'), len, attempt,
    Buffer.from(statement.identityDigest), Buffer.from(statement.nonce), time);
  const message = sha(Buffer.from('tealstreet/admission/stark/v1\0'), challenge);
  message[0] &= 3;
  return message.toString('hex');
}
function verified(statement, signature) {
  const word = (at) => BigInt(`0x${signature.subarray(at, at + 32).toString('hex')}`);
  return ec.starkCurve.verify(new ec.starkCurve.Signature(word(0), word(32)), digest(statement), publicPoint);
}
function rig() {
  let now = 1000;
  const engine = new WasmEngine('paradex', JSON.stringify({ paradexAddress: '0x123', subkeyAddress: subkey }),
    JSON.stringify({ primary: { secret: scalar } }));
  const host = new EngineHost(engine, { now: () => now, setTimeout, clearTimeout,
    fetch() { throw new Error('Paradex possession proof cannot login or send HTTP'); },
    openSocket() { throw new Error('Paradex possession proof cannot open sockets'); },
  });
  return { host, now(value) { now = value; }, dispose() { host.dispose(); engine.free(); } };
}
test('Paradex WASM proves its subkey over the admission statement without startup I/O', async () => {
  const r = rig();
  try {
    const input = request();
    const response = await r.host.hostedJoinProof(JSON.stringify(input));
    assert.deepEqual(Object.keys(response).sort(), ['id', 'joinProof']);
    assert.equal(response.id, input.id);
    const signature = Buffer.from(response.joinProof.signature, 'base64');
    assert.equal(signature.length, 64);
    assert.equal(verified(input.joinProof.statement, signature), true);
    for (const field of ['attempt', 'identityDigest', 'nonce', 'issuedAtMs']) {
      const changed = structuredClone(input.joinProof.statement);
      if (field === 'attempt') changed.attempt = 'next-attempt';
      else if (field === 'issuedAtMs') changed.issuedAtMs++;
      else changed[field][0]++;
      assert.equal(verified(changed, signature), false, field);
    }
    assert.equal(r.host.started, false);
    assert.equal(r.host.hostedSignings.size, 0);
  } finally { r.dispose(); }
});
test('Paradex WASM rejects foreign, duplicated and expired proof requests', async () => {
  const r = rig();
  try {
    const raw = JSON.stringify(request());
    await assert.rejects(r.host.hostedJoinProof(raw.replace('"paradex"', '"backpack"')));
    await assert.rejects(r.host.hostedJoinProof(raw.replace('"version":1', '"version":1,"version":1')));
    r.now(16001);
    await assert.rejects(r.host.hostedJoinProof(raw));
    assert.equal(r.host.hostedSignings.size, 0);
  } finally { r.dispose(); }
});
