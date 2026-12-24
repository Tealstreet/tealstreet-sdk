import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('./listener/state', () => ({
  getPairingSecret: vi.fn(() => 'a'.repeat(64)),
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
      pairingSecret: 'a'.repeat(64),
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
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'rejected-login', status: 401 });
  });

  // NX #10710: a login from before pairing holds a token the CLI login did not mint,
  // which may not register a pairing secret (403); only a fresh `login` helps.
  it('asks for a fresh login when the token may not register a pairing secret', async () => {
    fetchMock.mockImplementationOnce(() => Promise.resolve(new Response(null, { status: 403 })));
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'rejected-login', status: 403 });
  });

  it('says when the server already pairs the most installs on this platform', async () => {
    fetchMock.mockImplementationOnce(() => Promise.resolve(new Response(null, { status: 409 })));
    vi.mocked(isLoggedIn).mockReturnValue(true);
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('tok');
    fireCheckin();
    await expect(checkinOutcome()).resolves.toEqual({ kind: 'too-many-installs' });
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
    const rejected = describeCheckinProblem({ kind: 'rejected-login', status: 401 }, 'Tealstreet');
    expect(rejected).toMatch(/HTTP 401.*Run `login` again/);
    expect(rejected).not.toMatch(/Restart the CLI to retry/);
    expect(describeCheckinProblem({ kind: 'rejected-login', status: 403 }, 'Tealstreet')).toMatch(
      /HTTP 403.*Run `login` again/,
    );
    expect(describeCheckinProblem({ kind: 'too-many-installs' }, 'Tealstreet')).toMatch(/HTTP 409.*paired before/);
    expect(describeCheckinProblem({ kind: 'unsupported-platform', platform: 'freebsd' }, 'Tealstreet')).toMatch(
      /freebsd/,
    );
  });
});
