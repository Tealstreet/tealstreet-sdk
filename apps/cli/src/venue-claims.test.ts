import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { ExchangeLike } from '@tealstreet/cli-core';

const state = vi.hoisted(() => ({
  token: 'proxy-token' as string | null,
  owner: 'auth0|me' as string | null,
  current: true,
  warn: vi.fn(),
  fetch: vi.fn(),
}));

vi.mock('./auth', () => ({
  getProxyTokenFromConfig: () => state.token,
  getTealstreetApiBaseUrl: () => 'https://v3.tealstreet.io',
}));
vi.mock('./sentry', () => ({ captureCliWarning: state.warn }));
vi.mock('./storage-context', () => ({
  captureStorageSession: () => ({ owner: state.owner, isCurrent: () => state.current }),
}));

import { __resetVenueClaimsForTest, claimVenueAccountInBackground } from './venue-claims';

const lighter = (options: Record<string, unknown>, userId?: string) =>
  ({ name: 'lighter', options: { testnet: false, ...options }, getAccount: vi.fn().mockResolvedValue({ userId }) }) as unknown as ExchangeLike;

const respond = (status: number, body: unknown = { status: 'claimed' }) =>
  state.fetch.mockResolvedValue(new Response(JSON.stringify(body), { status }));

const flush = async () => {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
};

beforeEach(() => {
  __resetVenueClaimsForTest();
  state.token = 'proxy-token';
  state.owner = 'auth0|me';
  state.current = true;
  state.warn.mockReset();
  state.fetch.mockReset();
  respond(200);
  vi.stubGlobal('fetch', state.fetch);
});
afterEach(() => vi.unstubAllGlobals());

it("claims a connected Lighter account with the CLI's login token and owner precondition", async () => {
  claimVenueAccountInBackground('main', 'lighter', lighter({ applicationId: '774210' }), () => true);
  await flush();

  expect(state.fetch).toHaveBeenCalledTimes(1);
  const [url, init] = state.fetch.mock.calls[0];
  expect(url).toBe('https://v3.tealstreet.io/api/historical-ingest/venue-account');
  expect(init.method).toBe('POST');
  expect(init.headers).toMatchObject({ authorization: 'Bearer proxy-token', 'X-Historical-User': 'auth0|me' });
  expect(JSON.parse(init.body)).toEqual({
    venue: 'lighter',
    venueAccountId: 'mainnet:774210',
    exchange: 'lighter',
    account: 'main',
  });
});

it('resolves an L1-address account through the engine identity read', async () => {
  claimVenueAccountInBackground('l1', 'lighter', lighter({ applicationId: `0x${'ab'.repeat(20)}` }, '42'), () => true);
  await flush();

  expect(JSON.parse(state.fetch.mock.calls[0][1].body).venueAccountId).toBe('mainnet:42');
});

it('claims once per account per login, however often it reconnects', async () => {
  const exchange = lighter({ applicationId: '774210' });
  claimVenueAccountInBackground('main', 'lighter', exchange, () => true);
  await flush();
  claimVenueAccountInBackground('main', 'lighter', exchange, () => true);
  await flush();

  expect(state.fetch).toHaveBeenCalledTimes(1);
});

it('fails quietly with one telemetry line and retries on the next connect', async () => {
  respond(503, { status: 'unknown', code: 'PGRST202' });
  const exchange = lighter({ applicationId: '774210' });
  claimVenueAccountInBackground('main', 'lighter', exchange, () => true);
  await flush();
  claimVenueAccountInBackground('main', 'lighter', exchange, () => true);
  await flush();

  expect(state.fetch).toHaveBeenCalledTimes(2);
  expect(state.warn).toHaveBeenCalledTimes(1);
  expect(state.warn).toHaveBeenCalledWith('venue account claim failed', { exchange: 'lighter', status: 503, code: 'PGRST202' });
  // Never the account index: it is customer data.
  expect(JSON.stringify(state.warn.mock.calls)).not.toContain('774210');
});

it('swallows a network failure', async () => {
  state.fetch.mockRejectedValue(new TypeError('fetch failed'));
  expect(() => claimVenueAccountInBackground('main', 'lighter', lighter({ applicationId: '774210' }), () => true)).not.toThrow();
  await flush();

  expect(state.warn).toHaveBeenCalledWith('venue account claim failed', { exchange: 'lighter', status: 'network' });
});

it('sends nothing when logged out, after a login change, or for a stopped account', async () => {
  state.token = null;
  claimVenueAccountInBackground('main', 'lighter', lighter({ applicationId: '774210' }), () => true);
  await flush();
  expect(state.fetch).not.toHaveBeenCalled();

  state.token = 'proxy-token';
  state.owner = null;
  claimVenueAccountInBackground('main', 'lighter', lighter({ applicationId: '774210' }), () => true);
  state.owner = 'auth0|me';
  state.current = false;
  claimVenueAccountInBackground('main', 'lighter', lighter({ applicationId: '774210' }), () => true);
  state.current = true;
  claimVenueAccountInBackground('stopped', 'lighter', lighter({ applicationId: '1' }), () => false);
  await flush();

  expect(state.fetch).not.toHaveBeenCalled();
});
