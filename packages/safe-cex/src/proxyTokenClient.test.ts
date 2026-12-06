import jwt from 'jsonwebtoken';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// Mock dependencies before import
vi.mock('./utils/virtualClock', () => ({
  virtualClock: {
    getCurrentTimeMs: vi.fn(() => Date.now()),
  },
}));

// Mock BroadcastChannel
const mockPostMessage = vi.fn();
vi.stubGlobal(
  'BroadcastChannel',
  class MockBroadcastChannel {
    postMessage = mockPostMessage;
    onmessage: ((event: MessageEvent) => void) | null = null;
    close = vi.fn();
  },
);

describe('proxyTokenClient', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.resetModules();
  });

  describe('isTokenExpired', () => {
    it('shares one implementation with the public access-token facade', async () => {
      const accessToken = await import('./accessToken');
      const proxyTokenClient = await import('./proxyTokenClient');

      expect(accessToken.isTokenExpired).toBe(proxyTokenClient.isTokenExpired);
    });

    it('should return true for empty token', async () => {
      const { isTokenExpired } = await import('./proxyTokenClient');
      expect(isTokenExpired('')).toBe(true);
    });

    it('should return true for invalid token', async () => {
      const { isTokenExpired } = await import('./proxyTokenClient');
      expect(isTokenExpired('not-a-valid-jwt')).toBe(true);
    });

    it('should return false for non-expired token', async () => {
      const { isTokenExpired } = await import('./proxyTokenClient');
      const { virtualClock } = await import('./utils/virtualClock');

      const now = 1700000000000;
      vi.mocked(virtualClock.getCurrentTimeMs).mockReturnValue(now);

      const futureExpiry = Math.floor(now / 1000) + 3600;
      const token = jwt.sign({ exp: futureExpiry }, 'test-secret');

      expect(isTokenExpired(token)).toBe(false);
    });

    it('should return true for expired token', async () => {
      const { isTokenExpired } = await import('./proxyTokenClient');
      const { virtualClock } = await import('./utils/virtualClock');

      const now = 1700000000000;
      vi.mocked(virtualClock.getCurrentTimeMs).mockReturnValue(now);

      const pastExpiry = Math.floor(now / 1000) - 3600;
      const token = jwt.sign({ exp: pastExpiry }, 'test-secret');

      expect(isTokenExpired(token)).toBe(true);
    });
  });

  describe('getCurrentToken', () => {
    it('should return empty string initially', async () => {
      const { getCurrentToken } = await import('./proxyTokenClient');
      expect(getCurrentToken()).toBe('');
    });
  });

  describe('setToken', () => {
    it('should set the token', async () => {
      const { setToken, getCurrentToken } = await import('./proxyTokenClient');

      const futureExpiry = Math.floor(Date.now() / 1000) + 3600;
      const token = jwt.sign({ exp: futureExpiry }, 'test-secret');

      setToken(token);
      expect(getCurrentToken()).toBe(token);
    });

    it('should handle empty token', async () => {
      const { setToken, getCurrentToken } = await import('./proxyTokenClient');

      // First set a token
      const token = jwt.sign({ exp: Math.floor(Date.now() / 1000) + 3600 }, 'test-secret');
      setToken(token);

      // Then clear it
      setToken('');
      expect(getCurrentToken()).toBe('');
    });

    it('should handle invalid token gracefully', async () => {
      const { setToken, getCurrentToken } = await import('./proxyTokenClient');

      // Should not throw
      setToken('invalid-token');
      expect(getCurrentToken()).toBe('invalid-token');
    });
  });

  describe('onTokenUpdate', () => {
    it('should register callback and return unsubscribe function', async () => {
      const { onTokenUpdate } = await import('./proxyTokenClient');

      const callback = vi.fn();
      const unsubscribe = onTokenUpdate(callback);

      expect(typeof unsubscribe).toBe('function');
    });

    it('should unsubscribe when unsubscribe function is called', async () => {
      const { onTokenUpdate } = await import('./proxyTokenClient');

      const callback = vi.fn();
      const unsubscribe = onTokenUpdate(callback);

      // Call unsubscribe twice should not throw
      unsubscribe();
      expect(() => unsubscribe()).not.toThrow();
    });
  });
});

describe('proxyTokenClient hung fetch', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('aborts a /api/proxykey fetch after 10 s and frees the single flight for the next caller', async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const signals: AbortSignal[] = [];
    const fetchMock = vi.fn(
      (_url: string, init: RequestInit) =>
        new Promise<Response>((_resolve, reject) => {
          signals.push(init.signal!);
          init.signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
        }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const { refreshProxyToken } = await import('./proxyTokenClient');
    const first = refreshProxyToken();
    await vi.advanceTimersByTimeAsync(9_999);
    expect(signals[0].aborted).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await expect(first).resolves.toBe('');
    expect(signals[0].aborted).toBe(true);
    // The single flight was released: the next caller fetches again instead of joining the hung one.
    void refreshProxyToken();
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });
});

describe('proxyTokenClient failure cause', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('keeps the last /api/proxykey failure until a token arrives', async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const replies: Array<() => Promise<Response>> = [
      async () => new Response('{"error":"Unauthorized"}', { status: 401 }),
      async () => Promise.reject(new TypeError('Failed to fetch')),
      async () => new Response('{}', { status: 200 }),
      (() => new Promise<Response>(() => {})) as () => Promise<Response>,
      async () => new Response(JSON.stringify({ token: jwt.sign({ exp: 4_102_444_800 }, 'k') }), { status: 200 }),
    ];
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: string, init: RequestInit) => {
        const reply = replies.shift()!;
        return new Promise<Response>((resolve, reject) => {
          init.signal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
          reply().then(resolve, reject);
        });
      }),
    );
    const { lastProxyKeyFailure, refreshProxyToken } = await import('./proxyTokenClient');
    expect(lastProxyKeyFailure()).toBeUndefined();
    await refreshProxyToken();
    expect(lastProxyKeyFailure()).toBe('/api/proxykey answered HTTP 401');
    await refreshProxyToken();
    expect(lastProxyKeyFailure()).toBe('/api/proxykey failed: network error');
    await refreshProxyToken();
    expect(lastProxyKeyFailure()).toBe('/api/proxykey returned no token');
    const hung = refreshProxyToken();
    await vi.advanceTimersByTimeAsync(10_000);
    await hung;
    expect(lastProxyKeyFailure()).toBe('/api/proxykey timed out after 10 s');
    await refreshProxyToken();
    expect(lastProxyKeyFailure()).toBeUndefined();
  });

  it('names that failure when a proxied request gives up waiting for a token', async () => {
    vi.resetModules();
    vi.useFakeTimers();
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('{"error":"Unauthorized"}', { status: 401 })),
    );
    const { refreshProxyToken } = await import('./proxyTokenClient');
    const { tealstreetTransport } = await import('./transport/tealstreet/tealstreetTransport');
    await refreshProxyToken();
    const route = tealstreetTransport.rest({
      exchange: 'blofin',
      options: { key: 'k', secret: 's', tealstreetProxy: true },
      config: { baseURL: 'https://openapi.blofin.com' },
    } as never);
    const authorized = route.authorize!({ headers: {} } as never).catch((error: Error) => error);
    await vi.advanceTimersByTimeAsync(15_500);
    expect(String(await authorized)).toContain(
      '[blofin] Tealstreet proxy authorization missing: no proxy token within 15s (/api/proxykey answered HTTP 401), so the private request was not sent',
    );
  });
});

describe('proxyTokenClient token arrival race', () => {
  let receive: (data: unknown) => void;
  let finishFetch: (response: Response) => void;
  let signal: AbortSignal;
  const token = (sub = 'user-a', exp = Math.floor(Date.now() / 1000) + 3600) =>
    jwt.sign({ userId: sub, exp }, 'test-secret');

  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers();
    vi.stubGlobal(
      'BroadcastChannel',
      class {
        onmessage: ((event: { data: unknown }) => void) | null = null;
        postMessage = vi.fn();
        constructor() {
          receive = (data) => this.onmessage?.({ data });
        }
      },
    );
    vi.stubGlobal(
      'fetch',
      vi.fn((_url: string, init: RequestInit) => {
        signal = init.signal!;
        // Deliberately ignore abort: a late fetch/body must not overwrite a winner.
        return new Promise<Response>((resolve) => {
          finishFetch = resolve;
        });
      }),
    );
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it.each(['worker', 'main'])('resolves all %s waiters when a broadcast beats a stalled fetch', async (context) => {
    if (context === 'worker') {
      vi.stubGlobal('window', undefined);
      vi.stubGlobal('document', undefined);
      vi.stubGlobal('self', { location: { origin: 'https://example.test' } });
    }
    const client = await import('./proxyTokenClient');
    const results: string[] = [];
    void client.getProxyToken().then((value) => results.push(value));
    void client.getProxyToken().then((value) => results.push(value));
    await vi.advanceTimersByTimeAsync(1_000);
    const winner = token();
    receive({ type: 'proxyTokenUpdate', token: winner, expiresAt: Date.now() + 3600_000 });
    await vi.advanceTimersByTimeAsync(0);
    expect(results).toEqual([winner, winner]);
    expect(signal.aborted).toBe(true);
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(client.lastProxyKeyFailure()).toBeUndefined();
    finishFetch(new Response(JSON.stringify({ token: token('user-b') })));
    await vi.advanceTimersByTimeAsync(10_000);
    expect(client.getCurrentToken()).toBe(winner);
    expect(client.lastProxyKeyFailure()).toBeUndefined();
  });

  it('handles the rejected fetch when a broadcast supersedes it with a typed reason', async () => {
    vi.stubGlobal('fetch', vi.fn((_url: string, init: RequestInit) => {
      signal = init.signal!;
      return new Promise<Response>((_resolve, reject) => {
        signal.addEventListener('abort', () => reject(signal.reason), { once: true });
      });
    }));
    const client = await import('./proxyTokenClient');
    const waiting = client.getProxyToken();
    const winner = token();
    receive({ type: 'proxyTokenUpdate', token: winner, expiresAt: Date.now() + 3600_000 });
    await expect(waiting).resolves.toBe(winner);
    await vi.advanceTimersByTimeAsync(0);
    expect(signal.reason).toMatchObject({ name: 'AbortError', message: 'Request superseded or retired' });
    expect(client.lastProxyKeyFailure()).toBeUndefined();
  });

  it('shares one fetch through body consumption and does not abort its successful response', async () => {
    const client = await import('./proxyTokenClient');
    const first = client.getProxyToken();
    const second = client.refreshProxyToken();
    let finishBody!: (value: unknown) => void;
    finishFetch({
      ok: true,
      json: () => new Promise((resolve) => { finishBody = resolve; }),
    } as Response);
    await vi.advanceTimersByTimeAsync(0);
    const third = client.getProxyToken();
    expect(fetch).toHaveBeenCalledTimes(1);
    const winner = token();
    finishBody({ token: winner });
    await expect(Promise.all([first, second, third])).resolves.toEqual([winner, winner, winner]);
    expect(signal.aborted).toBe(false);
    expect(client.lastProxyKeyFailure()).toBeUndefined();
  });

  it.each(['invalid', 'expired'])('does not resolve waiters with an %s broadcast', async (kind) => {
    const client = await import('./proxyTokenClient');
    const settled = vi.fn();
    void client.getProxyToken().then(settled);
    const invalid = kind === 'invalid' ? 'not-a-jwt' : token('user-a', 1);
    receive({ type: 'proxyTokenUpdate', token: invalid, expiresAt: Date.now() + 3600_000 });
    await vi.advanceTimersByTimeAsync(1_000);
    expect(settled).not.toHaveBeenCalled();
    expect(client.getCurrentToken()).toBe('');
    const valid = token();
    receive({ type: 'proxyTokenUpdate', token: valid, expiresAt: 1 });
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).toHaveBeenCalledWith(valid);
  });

  it('resolves pending callers on a valid setToken update', async () => {
    const client = await import('./proxyTokenClient');
    const settled = vi.fn();
    void client.getProxyToken().then(settled);
    await vi.advanceTimersByTimeAsync(1_000);
    const valid = token();
    client.setToken(valid);
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).toHaveBeenCalledWith(valid);
    expect(signal.aborted).toBe(true);
  });

  it('lets a broadcast win while the response body is stalled', async () => {
    const client = await import('./proxyTokenClient');
    const settled = vi.fn();
    let finishBody!: (value: unknown) => void;
    void client.getProxyToken().then(settled);
    finishFetch({
      ok: true,
      json: () =>
        new Promise((resolve) => {
          finishBody = resolve;
        }),
    } as Response);
    await vi.advanceTimersByTimeAsync(1_000);
    const winner = token();
    receive({ type: 'proxyTokenUpdate', token: winner, expiresAt: Date.now() + 3600_000 });
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).toHaveBeenCalledWith(winner);
    finishBody({ token: token('user-b') });
    await vi.advanceTimersByTimeAsync(0);
    expect(client.getCurrentToken()).toBe(winner);
  });

  it('does not resolve pending callers on an invalid setToken update', async () => {
    const client = await import('./proxyTokenClient');
    const settled = vi.fn();
    void client.getProxyToken().then(settled);
    client.setToken('not-a-jwt');
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).not.toHaveBeenCalled();
  });

  it('ignores broadcast updates after logout until a trusted session token arrives', async () => {
    const client = await import('./proxyTokenClient');
    const access = await import('./accessToken');
    void client.getProxyToken();
    await vi.advanceTimersByTimeAsync(0);
    access.setProxyToken('');
    receive({ type: 'proxyTokenUpdate', token: token(), expiresAt: Date.now() + 3600_000 });
    expect(client.getCurrentToken()).toBe('');
  });

  it('rejects another owner while waiting to refresh an expired token', async () => {
    const client = await import('./proxyTokenClient');
    client.setToken(token('user-a', Math.floor(Date.now() / 1000) - 1));
    const settled = vi.fn();
    void client.getProxyToken().then(settled);
    receive({ type: 'proxyTokenUpdate', token: token('user-b'), expiresAt: Date.now() + 3600_000 });
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).not.toHaveBeenCalled();
    const valid = token();
    receive({ type: 'proxyTokenUpdate', token: valid, expiresAt: Date.now() + 3600_000 });
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).toHaveBeenCalledWith(valid);
  });

  it('returns a valid cached token immediately even with a refresh in flight', async () => {
    const client = await import('./proxyTokenClient');
    const valid = token();
    client.setToken(valid);
    void client.refreshProxyToken();
    await expect(client.getProxyToken()).resolves.toBe(valid);
  });

  it.each(['user-a', 'user-b'])('fences retired callers when the replacement is %s', async (owner) => {
    const client = await import('./proxyTokenClient');
    const access = await import('./accessToken');
    const oldLookup = access.getProxyToken().catch((error: Error) => error);
    await vi.advanceTimersByTimeAsync(0);
    access.setProxyToken('');
    const replacement = token(owner);
    access.setProxyToken(replacement);
    finishFetch(new Response(JSON.stringify({ token: token('user-a') })));
    await vi.advanceTimersByTimeAsync(0);
    expect(await oldLookup).toMatchObject({ message: 'proxy token session changed' });
    expect(client.getCurrentToken()).toBe(replacement);
    receive({ type: 'proxyTokenUpdate', token: token('foreign-user'), expiresAt: Date.now() + 3600_000 });
    expect(client.getCurrentToken()).toBe(replacement);
  });
});

describe('proxyTokenClient cached refresh failures', () => {
  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('preserves a real 401 when the facade writes its cached fallback back to the client', async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const token = jwt.sign({ exp: Math.floor(Date.now() / 1000) + 3600 }, 'test-secret');
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(Response.json({ token }))
      .mockResolvedValueOnce(new Response(null, { status: 401 }));
    vi.stubGlobal('fetch', fetchMock);
    vi.stubGlobal('BroadcastChannel', undefined);
    const client = await import('./proxyTokenClient');
    const access = await import('./accessToken');
    await access.refreshProxyToken();
    const recovered = vi.fn();
    client.onTokenUpdate(recovered);
    await expect(access.refreshProxyToken()).resolves.toBe(token);
    expect(client.lastProxyKeyFailure()).toBe('/api/proxykey answered HTTP 401');
    expect(recovered).not.toHaveBeenCalled();
  });

  it('keeps the last fetch refusal across a direct session token setter', async () => {
    vi.resetModules();
    vi.useFakeTimers();
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 401 })));
    vi.stubGlobal('BroadcastChannel', undefined);
    const client = await import('./proxyTokenClient');
    const access = await import('./accessToken');
    await client.refreshProxyToken();
    const token = jwt.sign({ exp: Math.floor(Date.now() / 1000) + 3600 }, 'test-secret');
    access.setProxyToken(token);
    expect(client.getCurrentToken()).toBe(token);
    expect(client.lastProxyKeyFailure()).toBe('/api/proxykey answered HTTP 401');
  });
});
