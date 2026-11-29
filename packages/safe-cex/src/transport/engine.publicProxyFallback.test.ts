// A direct account's public reads after the browser cannot reach the venue: the public
// proxy first, the exchange proxy when the public proxy is down too (Review A, #3843).
import type { HttpResponse, Transport } from '@tealstreet/safe-cex-wasm/host';

import { describe, expect, it, vi } from 'vitest';

import { createEngineTransport } from './engine';
import { tealstreetTransport } from './tealstreet/tealstreetTransport';

vi.mock('../accessToken', () => ({
  getProxyToken: vi.fn(async () => 'proxy-fixture'),
  isTokenExpired: () => false,
  captureProxyTokenProvider: () => null,
  withProxyTokenProvider: (_provider: unknown, fn: () => unknown) => fn(),
  bindProxyTokenLookup: vi.fn(() => async () => 'proxy-fixture'),
  ProxyTokenUnavailableError: class extends Error {},
  refreshProxyToken: vi.fn(async () => undefined),
}));

const PROXY = 'https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy/';
const PUBLIC_PROXY = 'https://fsjnpy143pbz-tyo.tealstreet.io/api/public_proxy/';
const TICKERS = 'https://api.bybit.com/v5/market/tickers?category=linear';
const ok = (): HttpResponse => ({ status: 200, headers: '', body: new TextEncoder().encode('{"retCode":0}') });

type Sent = { url: string; headers: Record<string, string> };

/** The browser's fetch: venue-direct URLs reject, and so does the public proxy when it is down. */
const browser = (publicProxyDown: boolean) => {
  const sent: Sent[] = [];
  const send = async (url: string, headers: Record<string, string> = {}): Promise<HttpResponse> => {
    sent.push({ url, headers });
    if (!url.startsWith('https://fsjnpy143pbz-tyo.tealstreet.io/')) throw new TypeError('Failed to fetch');
    if (publicProxyDown && url.startsWith(PUBLIC_PROXY)) throw new TypeError('Failed to fetch');
    return ok();
  };
  const raw: Transport = {
    now: () => 0,
    setTimeout,
    clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
    connect: vi.fn(() => ({ send: vi.fn(), close: vi.fn() })),
    request: vi.fn(async (request) => send(request.url, request.headers)),
    prepareHttp: vi.fn((prepare) => ({
      bind: (network: any) => ({
        ready: () => true,
        dispatch: () => send(network.url ?? prepare.url, network.headers ?? prepare.headers),
        cancel: () => undefined,
      }),
      cancel: () => undefined,
    })) as never,
  };
  return { raw, sent };
};

const keyed = (raw: Transport, failures: string[]) =>
  createEngineTransport(
    'bybit',
    { key: 'fixture-key', secret: 'fixture-secret', transport: tealstreetTransport },
    raw,
    undefined,
    (message) => failures.push(message),
  );

const read = (route: ReturnType<typeof createEngineTransport>, request: number, url = TICKERS) => {
  const packet = { request, method: 'GET', url, headers: {}, intent: 'public' as const };
  return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => prepared.bind(packet).dispatch());
};

const carriesProxyToken = (headers: Record<string, string>) =>
  Object.values(headers).some((value) => String(value).includes('proxy-fixture'));

describe('direct-fetch fallback when the public proxy is down', () => {
  it('a signed-in account still recovers through the exchange proxy when the public proxy is down', async () => {
    const { raw, sent } = browser(true); // direct and /api/public_proxy reject with TypeError; exchange proxy answers 200
    const failures: string[] = [];
    const route = keyed(raw, failures); // bybit, key+secret, tealstreetTransport
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      const outcomes: unknown[] = [];
      for (let attempt = 2; attempt <= 5; attempt++)
        outcomes.push(
          await read(route, attempt).then(
            (r) => r.status,
            (e) => String(e),
          ),
        );
      expect(outcomes).toContain(200); // head: ['TypeError: Failed to fetch', x4]
      expect(sent.some((s) => s.url.startsWith(PROXY))).toBe(true);
    } finally {
      route.dispose!();
    }
  });

  it('sends the public-proxy read without the proxy token', async () => {
    const { raw, sent } = browser(false);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      expect((await read(route, 2)).status).toBe(200);
      const publicRead = sent.find((s) => s.url.startsWith(PUBLIC_PROXY));
      expect(publicRead).toBeDefined();
      expect(carriesProxyToken(publicRead!.headers)).toBe(false);
      // The control: the exchange proxy does carry it, so the capture sees the token.
      const demo = 'https://api-demo.bybit.com/v5/market/tickers?category=linear';
      expect((await read(route, 3, demo)).status).toBe(200);
      const proxied = sent.find((s) => s.url.startsWith(PROXY));
      expect(proxied && carriesProxyToken(proxied.headers)).toBe(true);
    } finally {
      route.dispose!();
    }
  });
});
