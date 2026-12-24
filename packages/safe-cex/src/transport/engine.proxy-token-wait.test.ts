import type { Transport } from '@tealstreet/safe-cex-wasm/host';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { setContextualProxyTokenProvider, setProxyToken, setTokenRefreshFunction } from '../accessToken';
import { createEngineTransport } from './engine';
import { PROXY_TOKEN_WAIT_MS, tealstreetTransport } from './tealstreet/tealstreetTransport';

vi.mock('../index', () => ({ createExchange: vi.fn() }));

/**
 * The browser SharedWorker and the CLI answer '' while their proxy token warms.
 * A proxied request sent then carries no Authorization header, and the edge's
 * plain-text 401 reached the engine as Bybit refusing the key.
 */

const jwt = (subject: string) =>
  ['{"alg":"none"}', JSON.stringify({ sub: subject, exp: 4_102_444_800 })]
    .map((part) => Buffer.from(part).toString('base64url'))
    .concat('sig')
    .join('.');
const TOKEN = jwt('user');
const ACCOUNT_INFO = 'https://api.bybit.com/v5/account/info';
const text = (body: string) => new TextEncoder().encode(body);

afterEach(() => {
  vi.useRealTimers();
  setTokenRefreshFunction(null);
  setContextualProxyTokenProvider(null);
  setProxyToken('');
});

const proxied = (
  respond: () => { status: number; headers?: string; body: Uint8Array } = () => ({ status: 200, body: text('{}') }),
  {
    exchange = 'bybit',
    url = ACCOUNT_INFO,
    tealstreetProxy = true,
  }: { exchange?: 'bybit' | 'okx'; url?: string; tealstreetProxy?: boolean } = {},
) => {
  const raw = {
    now: () => 0,
    request: vi.fn<Transport['request']>(async () => respond()),
    connect: vi.fn<Transport['connect']>(() => ({ send: vi.fn(), close: vi.fn() })),
    setTimeout: vi.fn<Transport['setTimeout']>(),
    clearTimeout: vi.fn<Transport['clearTimeout']>(),
  };
  const reports: string[] = [];
  const transport = createEngineTransport(
    exchange,
    { key: 'k', secret: 's', transport: tealstreetTransport, tealstreetProxy, tealstreetTunnel: false },
    raw,
    undefined,
    (message) => reports.push(message),
  );
  const send = () => transport.request({ method: 'GET', url, headers: {}, timeoutMs: 60_000 });
  const order = () =>
    transport.request({
      method: 'POST',
      url: 'https://api.bybit.com/v5/order/create',
      headers: {},
      body: '{}',
      timeoutMs: 60_000,
    });
  return { raw, reports, send, order };
};

describe('engine proxy authorization', () => {
  it('waits for a warming token and sends the request once, authorized', async () => {
    vi.useFakeTimers();
    let lookups = 0;
    setTokenRefreshFunction(async () => (++lookups > 3 ? TOKEN : ''));
    const { raw, reports, send } = proxied();

    const response = send();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(raw.request).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1_000);
    await expect(response).resolves.toMatchObject({ status: 200 });

    expect(raw.request).toHaveBeenCalledTimes(1);
    const [sent] = raw.request.mock.calls[0];
    expect(sent.url).toBe(`https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy/${ACCOUNT_INFO}`);
    expect(sent.headers.Authorization).toBe(`Bearer ${TOKEN}`);
    expect(reports).toEqual([]);
  });

  it('never sends without a token: after the bounded wait it fails, naming the missing proxy authorization', async () => {
    vi.useFakeTimers();
    setTokenRefreshFunction(async () => '');
    const { raw, reports, send } = proxied();

    const first = send();
    const failed = expect(first).rejects.toThrow(
      `[bybit] Tealstreet proxy authorization missing: no proxy token within ${PROXY_TOKEN_WAIT_MS / 1000}s, so the private request was not sent`,
    );
    await vi.advanceTimersByTimeAsync(PROXY_TOKEN_WAIT_MS + 1_000);
    await failed;
    const second = send();
    const alsoFailed = expect(second).rejects.toThrow('Tealstreet proxy authorization missing');
    await vi.advanceTimersByTimeAsync(PROXY_TOKEN_WAIT_MS + 1_000);
    await alsoFailed;

    expect(raw.request).not.toHaveBeenCalled();
    // One visible error per outage, not one per request.
    expect(reports).toEqual([expect.stringContaining('[bybit] Tealstreet proxy authorization missing')]);
  });

  it('fails the edge refusing our token as a transport error and refreshes the token', async () => {
    const refresh = vi.fn(async () => TOKEN);
    setTokenRefreshFunction(refresh);
    let status = 401;
    const { reports, send } = proxied(() =>
      status === 401 ? { status, body: text('Authorization header is missing') } : { status, body: text('{}') },
    );

    await expect(send()).rejects.toThrow(
      '[bybit] Tealstreet proxy refused our proxy authorization (HTTP 401: Authorization header is missing); refreshing the proxy token and retrying',
    );
    await expect(send()).rejects.toThrow('Tealstreet proxy refused our proxy authorization');
    expect(reports).toHaveLength(1);
    // The refusal asked for a fresh token beyond the per-request lookups.
    expect(refresh.mock.calls.length).toBeGreaterThan(2);

    status = 200;
    await expect(send()).resolves.toMatchObject({ status: 200 });
    status = 401;
    await expect(send()).rejects.toThrow('Tealstreet proxy refused our proxy authorization');
    expect(reports).toHaveLength(2);
  });

  // Hosted (exchange-server): a per-account provider throws instead of warming,
  // so the request fails at once, never after the browser's bounded wait.
  it('fails at once, unsent, when a hosted account context has no token', async () => {
    setContextualProxyTokenProvider(() => () => '');
    const { raw, reports, send } = proxied();
    const started = Date.now();
    await expect(send()).rejects.toMatchObject({ name: 'ProxyTokenUnavailableError' });
    expect(Date.now() - started).toBeLessThan(1_000);
    expect(raw.request).not.toHaveBeenCalled();
    expect(reports).toEqual([expect.stringContaining('[bybit] Tealstreet proxy authorization missing')]);
  });

  it("passes the venue's own 401 through to the engine with its body", async () => {
    setTokenRefreshFunction(async () => TOKEN);
    const venueRefusal = '{"retCode":10003,"retMsg":"API key is invalid."}';
    const { reports, send } = proxied(() => ({ status: 401, body: text(venueRefusal) }));

    const response = await send();
    expect(response.status).toBe(401);
    expect(new TextDecoder().decode(response.body as Uint8Array)).toBe(venueRefusal);
    expect(reports).toEqual([]);
  });

  // TEALSTREET-NEXT-FB9: the deployed edge answers a well-formed but rejected
  // token with 403 "Invalid JWT" (only an absent one is 401), and an OKX public
  // read reported that as OKX refusing the request.
  describe('edge 403 Invalid JWT', () => {
    const OKX_TIME = 'https://www.okx.com/api/v5/public/time';

    it('is our proxy authorization on a Tealstreet proxy route, not the venue, and refreshes the token', async () => {
      const refresh = vi.fn(async () => TOKEN);
      setTokenRefreshFunction(refresh);
      const { raw, reports, send } = proxied(() => ({ status: 403, body: text('Invalid JWT') }), {
        exchange: 'okx',
        url: OKX_TIME,
      });

      await expect(send()).rejects.toThrow(
        '[okx] Tealstreet proxy refused our proxy authorization (HTTP 403: Invalid JWT); refreshing the proxy token and retrying',
      );
      expect(raw.request.mock.calls[0][0].url).toBe(
        `https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy/${OKX_TIME}`,
      );
      expect(reports).toEqual([
        expect.stringContaining('[okx] Tealstreet proxy refused our proxy authorization (HTTP 403'),
      ]);
      expect(reports.join()).not.toContain(TOKEN);
      // The refusal asked for a fresh token beyond the one per-request lookup.
      expect(refresh.mock.calls.length).toBeGreaterThan(1);
      // Sent once: the transport never replays it.
      expect(raw.request).toHaveBeenCalledTimes(1);
    });

    // The engine reports an order as not sent on this mark alone, so it needs the edge's exact answer.
    it.each([
      [401, 'Authorization header is missing', true],
      [403, 'Invalid JWT', true],
      [401, 'Invalid JWT', false],
      [403, 'Authorization header is missing', false],
    ])('an order answered %i %s is sent once and marked unforwarded: %s', async (status, body, marked) => {
      setTokenRefreshFunction(async () => TOKEN);
      const { raw, reports, order } = proxied(() => ({ status, body: text(body) }));

      const error = await order().catch((reason) => reason);
      expect(error).toBeInstanceOf(Error);
      expect(error.message).toContain('the request is not resent');
      expect(error.code).toBe(marked ? 'PROXY_AUTHORIZATION_REFUSED' : undefined);
      expect(raw.request).toHaveBeenCalledTimes(1);
      expect(reports).toHaveLength(1);
    });

    it('takes the edge mark alone as its refusal, naming only the fixed text', async () => {
      setTokenRefreshFunction(async () => TOKEN);
      const { raw, reports, order } = proxied(() => ({
        status: 403,
        headers: 'content-type: text/plain\nx-ts-edge-refusal: 1',
        body: text('login refused'),
      }));

      const error = await order().catch((reason) => reason);
      expect(error.code).toBe('PROXY_AUTHORIZATION_REFUSED');
      expect(error.message).toContain('(HTTP 403: Invalid JWT)');
      expect(error.message).not.toContain('login refused');
      expect(raw.request).toHaveBeenCalledTimes(1);
      expect(reports).toHaveLength(1);
    });

    it.each([
      [200, 'x-ts-edge-refusal: 1'],
      [403, 'x-ts-edge-refusal: 0'],
      [403, 'x-other: x-ts-edge-refusal: 1'],
    ])('leaves an answer %i with "%s" to the engine', async (status, headers) => {
      setTokenRefreshFunction(async () => TOKEN);
      const { order } = proxied(() => ({ status, headers, body: text('{}') }));
      await expect(order()).resolves.toMatchObject({ status });
    });

    it("passes OKX's own 403 through a proxy route to the engine with its body", async () => {
      setTokenRefreshFunction(async () => TOKEN);
      const venueRefusal = '{"code":"50110","msg":"Your IP is not in the whitelist.","data":[]}';
      const { reports, send } = proxied(() => ({ status: 403, body: text(venueRefusal) }), {
        exchange: 'okx',
        url: OKX_TIME,
      });

      const response = await send();
      expect(response.status).toBe(403);
      expect(new TextDecoder().decode(response.body as Uint8Array)).toBe(venueRefusal);
      expect(reports).toEqual([]);
    });

    it('is the venue answering on a direct route, whatever its body says', async () => {
      const { raw, reports, send } = proxied(() => ({ status: 403, body: text('Invalid JWT') }), {
        exchange: 'okx',
        url: OKX_TIME,
        tealstreetProxy: false,
      });

      const response = await send();
      expect(raw.request.mock.calls[0][0].url).toBe(OKX_TIME);
      expect(response.status).toBe(403);
      expect(reports).toEqual([]);
    });
  });
});
