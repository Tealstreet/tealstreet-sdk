import { afterEach, expect, it, vi } from 'vitest';

vi.mock('./auth', () => ({ getTealstreetApiBaseUrl: () => 'https://preview.tealstreet.io' }));

import packageJson from '../package.json';
import { siteFetch } from './site-fetch';

const originalFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = originalFetch;
});

it('names the CLI and its version on a request to the web app, and keeps the rest of the request', async () => {
  const fetchMock = vi.fn(async (_url: string, _init: RequestInit) => new Response('{}'));
  globalThis.fetch = fetchMock as unknown as typeof fetch;
  await siteFetch('/api/cli/checkin', { method: 'POST', headers: { authorization: 'Bearer token' }, body: '{}' });
  await siteFetch('/api/cli/enforced-risk');
  const [[url, init], [, bare]] = fetchMock.mock.calls;
  expect(url).toBe('https://preview.tealstreet.io/api/cli/checkin');
  expect(init).toMatchObject({ method: 'POST', body: '{}' });
  expect(init.headers).toEqual({
    'user-agent': `Tealstreet CLI/${packageJson.version}`,
    authorization: 'Bearer token',
  });
  expect(new Headers(bare.headers).get('user-agent')).toContain('Tealstreet');
});
