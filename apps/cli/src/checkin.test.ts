import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('./listener/state', () => ({
  getListenerId: vi.fn(() => '0f8b3c4e-6a1d-4b2f-9e7a-5c3d2b1a0f9e'),
}));

vi.mock('./auth', () => ({
  isLoggedIn: vi.fn(),
  getProxyTokenFromConfig: vi.fn(),
  getTealstreetApiBaseUrl: vi.fn(() => 'http://localhost:3000'),
}));

import { getProxyTokenFromConfig, isLoggedIn } from './auth';
import { __resetCheckinFiredForTest, checkinOutcome, describeCheckinProblem, fireCheckin } from './checkin';

const fetchMock = vi.fn(() => Promise.resolve(new Response(null, { status: 200 })));

describe('fireCheckin', () => {
  const originalFetch = global.fetch;
  const originalPlatform = process.platform;

  const setPlatform = (platform: NodeJS.Platform) => {
    Object.defineProperty(process, 'platform', { value: platform, configurable: true });
  };

  beforeEach(() => {
    __resetCheckinFiredForTest();
    fetchMock.mockClear();
    global.fetch = fetchMock as unknown as typeof fetch;
    vi.mocked(isLoggedIn).mockReset();
    vi.mocked(getProxyTokenFromConfig).mockReset();
    setPlatform('darwin');
  });

  afterEach(() => {
    global.fetch = originalFetch;
    setPlatform(originalPlatform);
  });

  it('skips when not logged in', () => {
    vi.mocked(isLoggedIn).mockReturnValue(false);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok-should-not-be-read');
    fireCheckin();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('skips when there is no stored token', () => {
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue(null);
    fireCheckin();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('skips on platforms the web gate does not know about', () => {
    setPlatform('freebsd');
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('POSTs to /api/cli/checkin with Bearer + platform body when ready', () => {
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok-abc');
    fireCheckin();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('http://localhost:3000/api/cli/checkin');
    expect(init.method).toBe('POST');
    expect((init.headers as Record<string, string>)['authorization']).toBe('Bearer tok-abc');
    expect((init.headers as Record<string, string>)['content-type']).toBe('application/json');
    expect(JSON.parse(init.body as string)).toEqual({
      platform: 'darwin',
      listenerId: '0f8b3c4e-6a1d-4b2f-9e7a-5c3d2b1a0f9e',
    });
  });

  it('only fires once per process — second call is a no-op', () => {
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    fireCheckin();
    fireCheckin();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('reports a network failure as an outcome instead of throwing', async () => {
    fetchMock.mockImplementationOnce(() => Promise.reject(new Error('network down')));
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    expect(() => fireCheckin()).not.toThrow();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'failed', reason: 'network down' });
  });

  // TEAL-54: the server answered 500 for months and nothing said so.
  it('reports a server error status as a failure', async () => {
    fetchMock.mockImplementationOnce(() => Promise.resolve(new Response(null, { status: 503 })));
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'failed', reason: 'HTTP 503' });
  });

  it('tells an expired login apart from a server failure', async () => {
    fetchMock.mockImplementationOnce(() => Promise.resolve(new Response(null, { status: 401 })));
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'rejected-login' });
  });

  it('resolves ok on success and not-logged-in without a token', async () => {
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'ok' });

    __resetCheckinFiredForTest();
    vi.mocked(isLoggedIn).mockReturnValue(false);
    fireCheckin();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'not-logged-in' });
  });
});

describe('describeCheckinProblem', () => {
  it('says nothing for a successful check-in', () => {
    expect(describeCheckinProblem({ kind: 'ok' }, 'Tealstreet')).toBeNull();
  });

  it('names the cause and the way out for each failure', () => {
    expect(describeCheckinProblem({ kind: 'failed', reason: 'HTTP 503' }, 'Tealstreet')).toMatch(
      /HTTP 503.*will not offer to connect.*account add/,
    );
    expect(describeCheckinProblem({ kind: 'not-logged-in' }, 'Tealstreet')).toMatch(/not logged in.*`login`/);
    const rejected = describeCheckinProblem({ kind: 'rejected-login' }, 'Tealstreet');
    expect(rejected).toMatch(/HTTP 401.*Run `login` again/);
    expect(rejected).not.toMatch(/Restart the CLI to retry/);
    expect(describeCheckinProblem({ kind: 'unsupported-platform', platform: 'freebsd' }, 'Tealstreet')).toMatch(
      /freebsd/,
    );
  });
});
