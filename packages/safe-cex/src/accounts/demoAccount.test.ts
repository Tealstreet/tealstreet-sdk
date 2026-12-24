import { describe, expect, it, vi } from 'vitest';

import {
  DEMO_ACCOUNT_NAME,
  DemoAccountError,
  freeDemoAccountName,
  mintDemoKey,
  PAPER_SERVICE_ORIGIN,
} from './demoAccount';

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });

describe('mintDemoKey', () => {
  it('POSTs the proxy JWT to the paper service and returns the key pair', async () => {
    const fetchImpl = vi.fn(async () => json(200, { apiKey: 'k', apiSecret: 's' }));
    await expect(mintDemoKey({ getToken: async () => 'jwt', fetchImpl })).resolves.toEqual({
      apiKey: 'k',
      apiSecret: 's',
    });
    expect(fetchImpl).toHaveBeenCalledWith(`${PAPER_SERVICE_ORIGIN}/v1/account`, {
      method: 'POST',
      headers: { Authorization: 'Bearer jwt' },
      credentials: 'omit',
    });
  });

  it('defaults to the production paper service', () => {
    expect(PAPER_SERVICE_ORIGIN).toBe('https://paper-tyo.tealstreet.io');
  });

  it('refuses without a proxy JWT and never calls the service', async () => {
    const fetchImpl = vi.fn();
    const error = await mintDemoKey({ getToken: async () => '', fetchImpl }).catch((e) => e);
    expect(error).toBeInstanceOf(DemoAccountError);
    expect(error.reason).toBe('signed-out');
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it.each([
    [401, 'signed-out', 'Sign in to use the demo account'],
    [503, 'unavailable', 'The demo account is unavailable right now'],
  ] as const)('surfaces a %i refusal with the service reason', async (status, reason, message) => {
    const error = await mintDemoKey({
      getToken: async () => 'jwt',
      fetchImpl: async () => json(status, { error: message }),
    }).catch((e) => e);
    expect(error).toBeInstanceOf(DemoAccountError);
    expect(error.reason).toBe(reason);
    expect(error.message).toBe(message);
  });

  it('treats a network failure and a malformed reply as unavailable, not as a key', async () => {
    const network = await mintDemoKey({
      getToken: async () => 'jwt',
      fetchImpl: async () => {
        throw new TypeError('Failed to fetch');
      },
    }).catch((e) => e);
    expect(network.reason).toBe('unavailable');

    const malformed = await mintDemoKey({
      getToken: async () => 'jwt',
      fetchImpl: async () => json(200, { apiKey: 'k' }),
    }).catch((e) => e);
    expect(malformed).toBeInstanceOf(DemoAccountError);
    expect(malformed.reason).toBe('unavailable');
  });

  it('treats a proxy-token failure as signed out', async () => {
    const error = await mintDemoKey({
      getToken: async () => {
        throw new Error('no session');
      },
      fetchImpl: vi.fn(),
    }).catch((e) => e);
    expect(error.reason).toBe('signed-out');
  });

  it.each([
    ['http://127.0.0.1:9410/', 'http://127.0.0.1:9410/v1/account'],
    ['', `${PAPER_SERVICE_ORIGIN}/v1/account`],
  ])('calls the origin override %j at %s', async (origin, url) => {
    const fetchImpl = vi.fn(async () => json(200, { apiKey: 'k', apiSecret: 's' }));
    await mintDemoKey({ getToken: async () => 'jwt', origin, fetchImpl });
    expect(fetchImpl).toHaveBeenCalledWith(url, expect.anything());
  });
});

describe('freeDemoAccountName', () => {
  it('never lands on a name another account already uses', () => {
    expect(freeDemoAccountName(['main', undefined])).toBe(DEMO_ACCOUNT_NAME);
    expect(freeDemoAccountName([' tealstreet demo ', 'Tealstreet DEMO 2'])).toBe('Tealstreet Demo 3');
  });
});
