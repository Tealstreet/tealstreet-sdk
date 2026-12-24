import type { EngineHost, SignRequest } from '@tealstreet/safe-cex-wasm/host';
import type { ExchangeOptions, RemoteSignerRequest } from '../../types';

import { createHmac } from 'node:crypto';
import { expect, it, vi } from 'vitest';

import { assertBetaAccount } from '../../exchanges/rust/betaVenues';
import { deriveRemoteSigningPolicy } from '../../exchanges/rust/construction';
import { DelegatedSignerSetup } from '../../exchanges/rust/delegatedSignerSetup';
import { signHostedHttp, signHostedWsAuth } from '../../exchanges/rust/legacySigning';
import { createRemoteSignerProvider } from '../../exchanges/rust/remoteSignerProvider';

const stamp = 1234;
const bytes = (value: string) => Array.from(new TextEncoder().encode(value));
const mac = (value: string) => createHmac('sha256', 'secret').update(value).digest('base64');
const remote = () => ({ sign: vi.fn(async (request: RemoteSignerRequest) => ({
  id: request.id, wsAuthSignature: mac(request.wsAuth!.toSign),
})), isAvailable: () => true, onAvailabilityChange: () => () => {} });

it('admits WEEX hosted and canonical payload signing through the construction declaration', () => {
  expect(deriveRemoteSigningPolicy('weex')).toMatchObject({ enabled: true, payloadSupported: true,
    payloadRestOnly: true, signatureEncoding: 'base64', passphraseHeader: 'ACCESS-PASSPHRASE' });
  expect(() => assertBetaAccount('weex', { remoteSigner: remote() })).not.toThrow();
  expect(() => assertBetaAccount('weex', { payloadSigner: vi.fn() })).not.toThrow();
});

it('refuses secondary remote keys with typed notSent evidence before callback work', () => {
  const remoteSigner = remote();
  let error: unknown;
  try {
    new DelegatedSignerSetup('weex', { key: 'k', passphrase: 'p', remoteSigner,
      secondary_key: 'read', secondary_secret: 'fixture-read' } as ExchangeOptions);
  } catch (value) { error = value; }
  expect(error).toMatchObject({ kind: 'unsupported', outcome: 'notSent' });
  expect(remoteSigner.sign).not.toHaveBeenCalled();
});

it.each([
  ['1234GET/capi/v3/openOrders?limit=100&page=0', 'bCU4mL/nryWPHh2ijQKaUlRR81jLGrRazQ5ZFQPfR+E='],
  ['1234POST/capi/v3/order{"symbol":"BTCUSDT"}', 'LGImWmNEu6Q2o2LhDIPtwbUT0PBJLHsWBbY7mB0+0JY='],
  ['1234/v3/ws/private', '8IL8D6LBPFWJeTejIF/swS90xLfKkMPm++NyP0LDezA='],
])('remote work signs the exact native vector %s without sending passphrase material', async (payload, signature) => {
  const remoteSigner = remote();
  const identity = { credential: 'ref:public', signing: 'ref:signing', passphrase: 'ref:passphrase',
    publicCredential: 'k', passphraseValue: 'p' };
  const provider = createRemoteSignerProvider({ exchangeName: 'weex', identities: { primary: identity }, remoteSigner });
  const work: SignRequest = { receipt: { stampMs: stamp }, context: { venue: 'weex', method: 'WS', host: '', path: '' },
    operations: [{ kind: 'present', key: identity.credential },
      { kind: 'sign', algorithm: 'hmacSha256', key: identity.signing, payload: [{ kind: 'bytes', bytes: bytes(payload) }] },
      { kind: 'present', key: identity.passphrase }] };
  const result = await provider(work, { signal: new AbortController().signal });
  expect(result.values).toEqual([bytes('k'), Array.from(Buffer.from(signature, 'base64')), bytes('p')]);
  expect(remoteSigner.sign).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ type: 'ws-auth',
    wsAuth: { toSign: payload, outputFormat: 'base64' } }));
  const wire = remoteSigner.sign.mock.calls[0][0];
  expect(Object.keys(wire.wsAuth!)).toEqual(['toSign', 'outputFormat']);
  expect(JSON.stringify(wire)).not.toContain('ref:');
});

it('captures sorted repeat queries and serialized bodies through the hosted REST codec', async () => {
  const hostedSigning = vi.fn(async (input: { kind: string; payload?: string }) => input.kind === 'credential'
    ? { credential: 'k' } : { credential: 'k', signature: mac(input.payload!), headers: [['ACCESS-PASSPHRASE', 'p']] });
  const host = { hostedSigning, hostedSigningClock: () => ({ stampMs: stamp, revision: '0' }) } as unknown as EngineHost;
  const request: RemoteSignerRequest = { id: 'http', type: 'http', exchangeName: 'weex', config: {
    method: 'post', url: '/capi/v3/order', params: { z: ['a b', 'é/+%'], a: 1 },
    data: '{"symbol":"BTCUSDT"}', headers: { 'access-sign': 'stale', 'X-Keep': 'keep' },
  } };
  const before = structuredClone(request);
  const result = await signHostedHttp('weex', { key: '', secret: '' }, true, host, request);
  const payload = '1234POST/capi/v3/order?a=1&z=a%20b&z=%C3%A9%2F%2B%25{"symbol":"BTCUSDT"}';
  expect(hostedSigning).toHaveBeenLastCalledWith({ kind: 'http', payload, stampMs: stamp, revision: '0' });
  expect(result.config).toMatchObject({ data: request.config!.data, params: request.config!.params,
    headers: { 'ACCESS-KEY': 'k', 'ACCESS-PASSPHRASE': 'p', 'ACCESS-TIMESTAMP': '1234',
      'ACCESS-SIGN': mac(payload), 'X-Keep': 'keep' } });
  expect(request).toEqual(before);
  hostedSigning.mockClear();
  await signHostedHttp('weex', { key: '', secret: '' }, true, host, { ...request,
    config: { url: '/capi/v3/market/exchangeInfo' } });
  expect(hostedSigning).not.toHaveBeenCalled();
});

it('preserves caller-owned upgrade preimages through the WS capture', async () => {
  const hostedSigning = vi.fn(async () => ({ signature: mac('1234/v3/ws/private') }));
  const host = { hostedSigning } as unknown as EngineHost;
  expect(await signHostedWsAuth(host, { id: 'ws', type: 'ws-auth', exchangeName: 'weex',
    wsAuth: { toSign: '1234/v3/ws/private', outputFormat: 'base64' } })).toEqual({
    id: 'ws', wsAuthSignature: '8IL8D6LBPFWJeTejIF/swS90xLfKkMPm++NyP0LDezA=',
  });
});

it('does not publish incomplete or switched signing results', async () => {
  for (const output of [
    { credential: 'k', signature: 'must-not-publish' },
    { credential: 'other-key', signature: 'must-not-publish', headers: [['ACCESS-PASSPHRASE', 'p']] },
  ]) {
    const host = { hostedSigningClock: () => ({ stampMs: stamp, revision: '0' }),
      hostedSigning: async (input: { kind: string }) => input.kind === 'credential' ? { credential: 'k' } : output,
    } as unknown as EngineHost;
    await expect(signHostedHttp('weex', { key: '', secret: '' }, true, host, {
      id: 'invalid', type: 'http', exchangeName: 'weex', config: { method: 'get', url: '/capi/v3/openOrders' },
    })).rejects.toThrow('Signing identity changed');
  }
});
