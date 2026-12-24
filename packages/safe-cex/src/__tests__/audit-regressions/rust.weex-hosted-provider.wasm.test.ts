import type { ExchangeOptions, RemoteSignerRequest } from '../../types';

import { createHmac } from 'node:crypto';
import { afterEach, expect, it, vi } from 'vitest';

import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { DefaultStore } from '../../store/store.base';
import { prepareRecordedHttp } from '../support/managedHttp';

const stamp = 1234;
const live: RustEngineExchange[] = [];
afterEach(() => {
  live.splice(0).forEach((exchange) => exchange.dispose());
  setWasmEngineLoader(loadNodeEngine); setRustEngineTransport(); vi.restoreAllMocks();
});
function fixture(options: Partial<ExchangeOptions> = {}) {
  setWasmEngineLoader(loadNodeEngine);
  const io = vi.fn(() => { throw new Error('Signing captures cannot use transport'); });
  setRustEngineTransport(() => ({ prepareHttp: prepareRecordedHttp, now: () => stamp, request: io, connect: io,
    setTimeout: (fn, ms) => setTimeout(fn, ms), clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>) }));
  const exchange = new RustEngineExchange('weex', { key: 'k', secret: 'secret', passphrase: 'p', ...options }, new DefaultStore());
  live.push(exchange);
  return { exchange, io };
}
function delegated(browser: RustEngineExchange) {
  const sign = vi.fn((request: RemoteSignerRequest) => browser.signWsAuth(request));
  return { sign, remoteSigner: { sign, isAvailable: () => true, onAvailabilityChange: () => () => {} } };
}

it.each([
  ['get', '/capi/v3/openOrders', { limit: 100, page: 0 }, undefined, 'bCU4mL/nryWPHh2ijQKaUlRR81jLGrRazQ5ZFQPfR+E='],
  ['post', '/capi/v3/order', undefined, { symbol: 'BTCUSDT' }, 'LGImWmNEu6Q2o2LhDIPtwbUT0PBJLHsWBbY7mB0+0JY='],
] as const)('actual WASM WEEX %s %s matches local, remote and PayloadSigner wires', async (method, url, params, data, signature) => {
  const browser = fixture();
  const { sign, remoteSigner } = delegated(browser.exchange);
  const fallback = vi.fn(() => { throw new Error('No fallback'); });
  const server = fixture({ secret: '', remoteSigner, payloadSigner: fallback });
  const payloadSigner = vi.fn(({ payload }: { payload: string }) => ({
    signature: createHmac('sha256', 'secret').update(payload).digest('base64'),
  }));
  const cosigned = fixture({ secret: '', payloadSigner });
  const request: RemoteSignerRequest = { id: 'rest', type: 'http', exchangeName: 'weex',
    config: { method, url, params, data } };
  const local = await browser.exchange.signHttpRequest(request);
  expect(local.error).toBeUndefined();
  expect(local.config?.headers['ACCESS-SIGN']).toBe(signature);
  expect(await server.exchange.signHttpRequest(request)).toEqual(local);
  expect(await cosigned.exchange.signHttpRequest(request)).toEqual(local);
  expect(sign).toHaveBeenCalledOnce(); expect(payloadSigner).toHaveBeenCalledOnce();
  expect(fallback).not.toHaveBeenCalled();
  for (const { exchange, io } of [browser, server, cosigned]) {
    expect(io).not.toHaveBeenCalled();
    for (const key of ['secret', 'passphrase', 'remoteSigner', 'payloadSigner']) expect(exchange.options).not.toHaveProperty(key);
  }
});

it('actual WASM WEEX upgrade MAC matches the native vector without a login frame', async () => {
  const browser = fixture();
  const { sign, remoteSigner } = delegated(browser.exchange);
  const server = fixture({ secret: '', remoteSigner });
  const request: RemoteSignerRequest = { id: 'upgrade', type: 'ws-auth', exchangeName: 'weex',
    wsAuth: { toSign: '1234/v3/ws/private', outputFormat: 'base64' } };
  expect(await browser.exchange.signWsAuth(request)).toEqual({ id: 'upgrade', wsAuthSignature: '8IL8D6LBPFWJeTejIF/swS90xLfKkMPm++NyP0LDezA=' });
  expect(await server.exchange.signWsAuth(request)).toEqual(await browser.exchange.signWsAuth(request));
  expect(sign).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ wsAuth: request.wsAuth }));
});

it('actual native startup signs private REST and the WebSocket upgrade through the remote provider', async () => {
  const browser = fixture();
  const { sign, remoteSigner } = delegated(browser.exchange);
  const upgrades: Record<string, string>[] = [];
  const signedReads: Array<{ payload: string; signature: string }> = [];
  setRustEngineTransport(() => ({ prepareHttp: prepareRecordedHttp, now: () => stamp, webSocketHeaders: true,
    request: async ({ url, method, headers, body }) => {
      const path = new URL(url);
      if (headers['ACCESS-SIGN']) signedReads.push({
        payload: `${stamp}${method}${path.pathname}${path.search}${typeof body === 'string' ? body : ''}`,
        signature: headers['ACCESS-SIGN'],
      });
      let data: unknown = [];
      if (url.includes('exchangeInfo')) data = { symbols: [{ symbol: 'BTCUSDT', baseAsset: 'BTC', quoteAsset: 'USDT',
        marginAsset: 'USDT', pricePrecision: 1, quantityPrecision: 3, contractVal: 1, minOrderSize: 0.001, maxLeverage: 20 }] };
      else if (url.includes('/ticker/24hr')) data = [{ symbol: 'BTCUSDT', lastPrice: '60000' }];
      else if (url.includes('/ticker/bookTicker')) data = [{ symbol: 'BTCUSDT', bidPrice: '59999', askPrice: '60001' }];
      else if (url.includes('accountConfig')) data = { dualSidePosition: false, canTrade: true };
      return { status: 200, body: new TextEncoder().encode(JSON.stringify(data)) };
    },
    connect: (url, handlers) => {
      if (url.includes('/private')) upgrades.push(handlers.headers!);
      queueMicrotask(() => handlers.onOpen());
      return { close() {}, send() {} };
    },
    setTimeout: (fn, ms) => setTimeout(fn, ms), clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
  }));
  const server = new RustEngineExchange('weex', { key: 'k', secret: '', passphrase: 'p', remoteSigner }, new DefaultStore());
  live.push(server);
  const errors: unknown[] = [];
  void server.start().catch((error) => errors.push(error));
  await vi.waitFor(() => { expect(upgrades).toHaveLength(1); expect(signedReads.length).toBeGreaterThanOrEqual(6); });
  expect(upgrades[0]).toMatchObject({ 'ACCESS-KEY': 'k', 'ACCESS-PASSPHRASE': 'p', 'ACCESS-TIMESTAMP': '1234',
    'ACCESS-SIGN': '8IL8D6LBPFWJeTejIF/swS90xLfKkMPm++NyP0LDezA=' });
  for (const read of signedReads) expect(read.signature).toBe(createHmac('sha256', 'secret').update(read.payload).digest('base64'));
  expect(sign.mock.calls.some(([request]) => request.wsAuth?.toSign === '1234/v3/ws/private')).toBe(true);
  expect(errors).toEqual([]);
});

it('refuses missing passphrases and secondary remote setup before I/O', () => {
  const remoteSigner = { sign: vi.fn(), isAvailable: () => true, onAvailabilityChange: () => () => {} };
  expect(() => fixture({ secret: '', passphrase: '', remoteSigner })).toThrow();
  let error: unknown;
  try { fixture({ secret: '', remoteSigner, secondary_key: 'read', secondary_secret: 'fixture-read' }); }
  catch (value) { error = value; }
  expect(error).toMatchObject({ kind: 'unsupported', outcome: 'notSent' });
  expect(remoteSigner.sign).not.toHaveBeenCalled();
});

it('remote failure is redacted and cannot fall back or publish a partial request', async () => {
  for (const mode of ['error', 'malformed', 'unavailable'] as const) {
    const sign = vi.fn(async (request: RemoteSignerRequest) => mode === 'error'
      ? { id: request.id, error: 'fixture-private-material' } : { id: request.id, wsAuthSignature: 'invalid' });
    const fallback = vi.fn(() => { throw new Error('No fallback'); });
    const remoteSigner = { sign, isAvailable: () => mode !== 'unavailable', onAvailabilityChange: () => () => {} };
    const server = fixture({ secret: '', remoteSigner, payloadSigner: fallback });
    const result = await server.exchange.signHttpRequest({ id: 'fail', type: 'http', exchangeName: 'weex',
      config: { method: 'post', url: '/capi/v3/order', data: { symbol: 'BTCUSDT' } } });
    expect(result.error).toBeTruthy(); expect(result.config).toBeUndefined();
    expect(JSON.stringify(result)).not.toContain('fixture-private-material');
    expect(server.io).not.toHaveBeenCalled(); expect(fallback).not.toHaveBeenCalled();
  }
});
