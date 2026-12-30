// The Derive branch of the remote-signer provider, against a scripted device.
import type { RemoteSignerRequest } from '../../types';

import { sha256 } from '@noble/hashes/sha2.js';
import { expect, it, vi } from 'vitest';

import { createRemoteSignerProvider, remoteSignerAlgorithms } from '../../exchanges/rust/remoteSignerProvider';

const SESSION = `0x${'e2'.repeat(20)}`;
const primary = { credential: 'public-ref', signing: 'signing-ref', publicCredential: SESSION };
const signature = (byte: number) => 'ab'.repeat(64) + byte.toString(16).padStart(2, '0');
const statement = '{"kind":"derive-login/1"}';
const digest = { kind: 'bytes' as const, bytes: Array(32).fill(1) as number[] };
const op = {
  statement: {
    kind: 'sha256' as const,
    payload: [{ kind: 'bytes' as const, bytes: Array.from(new TextEncoder().encode(statement)) }],
  },
  address: { kind: 'publicAddress' as const, key: primary.signing },
  sign: { kind: 'sign' as const, algorithm: 'secp256k1Digest' as const, key: primary.signing, payload: [digest] },
};
const work = (operations: unknown[], receipt: Record<string, unknown> = { stampMs: 1 }) =>
  ({ receipt, context: { venue: '', method: '', host: '', path: '' }, operations }) as never;
const signal = () => ({ signal: new AbortController().signal });

function provider(answer: (request: RemoteSignerRequest) => string) {
  const sign = vi.fn(async (request: RemoteSignerRequest) => ({ id: request.id, wsAuthSignature: answer(request) }));
  return {
    sign,
    provider: createRemoteSignerProvider({
      exchangeName: 'derive',
      identities: { primary },
      remoteSigner: { sign, isAvailable: () => true, onAvailabilityChange: () => () => {} },
    }),
  };
}

it('signs with a wallet provider and refuses keyless custody without a remote signer', async () => {
  expect(remoteSignerAlgorithms('derive')).toEqual(['secp256k1Digest']);
  const payloadSigner = vi.fn();
  const signer = createRemoteSignerProvider({ exchangeName: 'derive', identities: { primary }, payloadSigner });
  for (const operations of [[op.address], [op.statement, op.address, op.sign]]) {
    await expect(signer(work(operations), signal())).rejects.toThrow('This request couldn’t be signed');
  }
  expect(payloadSigner).not.toHaveBeenCalled();
});

it('binds the session key, then answers a login and an order from their statement alone', async () => {
  const { sign, provider: signer } = provider(({ wsAuth }) =>
    wsAuth?.outputFormat === 'derive-address'
      ? SESSION
      : wsAuth?.outputFormat === 'derive-login'
        ? SESSION + signature(27)
        : SESSION + signature(27) + signature(28),
  );
  const address = Array(20).fill(0xe2);
  expect((await signer(work([op.address], {}), signal())).values).toEqual([address]);
  const hash = Array.from(sha256(new TextEncoder().encode(statement)));
  const sig = (v: number) => [...Array(64).fill(0xab), v];
  expect((await signer(work([op.statement, op.address, op.sign]), signal())).values).toEqual([hash, address, sig(27)]);
  const order = await signer(
    work([op.statement, op.address, op.sign, op.sign], { stampMs: 1, nonce: '1796221963877000003', expiryMs: 2000 }),
    signal(),
  );
  expect(order.values).toEqual([hash, address, sig(27), sig(28)]);
  expect(order.receipt).toEqual({ stampMs: 1, nonce: '1796221963877000003', expiryMs: 2000 });
  expect(sign.mock.calls.map(([request]) => request.wsAuth)).toEqual([
    { toSign: SESSION, outputFormat: 'derive-address' },
    { toSign: statement, outputFormat: 'derive-login' },
    { toSign: statement, outputFormat: 'derive-order' },
  ]);
});

it('refuses work it cannot hand the device as a statement, before asking it', async () => {
  const { sign, provider: signer } = provider(() => SESSION + signature(27));
  const foreign = { ...op.sign, key: 'foreign' };
  for (const operations of [
    [op.sign],
    [op.address, op.sign],
    [op.statement, op.sign],
    [op.statement, op.address],
    [op.statement, op.address, op.sign, op.sign, op.sign],
    [op.statement, op.address, foreign],
    [op.statement, { ...op.address, key: 'foreign' }, op.sign],
    [op.statement, op.address, { ...op.sign, algorithm: 'hmacSha256' }],
    [op.statement, op.address, { ...op.sign, payload: [{ kind: 'bytes', bytes: Array(31).fill(1) }] }],
    [op.statement, op.address, { ...op.sign, payload: [digest, digest] }],
  ]) {
    await expect(signer(work(operations), signal())).rejects.toThrow('This request couldn’t be signed');
  }
  for (const nonce of [7, '-1', '18446744073709551616', '01']) {
    await expect(signer(work([op.statement, op.address, op.sign, op.sign], { nonce }), signal())).rejects.toThrow(
      'This request couldn’t be signed',
    );
  }
  expect(sign).not.toHaveBeenCalled();
});

it('refuses a short answer and a second session key', async () => {
  const answers = [SESSION, `0x${'33'.repeat(20)}`, SESSION + signature(27).slice(2)];
  const { provider: signer } = provider(() => answers.shift()!);
  await signer(work([op.address], {}), signal());
  await expect(signer(work([op.address], {}), signal())).rejects.toThrow('This request couldn’t be signed');
  await expect(signer(work([op.statement, op.address, op.sign]), signal())).rejects.toThrow(
    'This request couldn’t be signed',
  );
});
