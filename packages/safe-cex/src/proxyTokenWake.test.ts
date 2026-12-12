import jwt from 'jsonwebtoken';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { configureHOW } from '@tealstreet/http-over-websocket/src/config';
import { buildRelayUrl, RelayWebSocket } from '@tealstreet/http-over-websocket/src/RelayWebSocket';
import { getProxyToken, setProxyToken, setTokenRefreshFunction } from './accessToken';

vi.mock('./utils/virtualClock', () => ({
  virtualClock: { getCurrentTimeMs: () => Date.now() },
}));

class TestSocket extends EventTarget {
  static instance: TestSocket;
  readyState = 1;
  sent: string[] = [];
  constructor() {
    super();
    TestSocket.instance = this;
  }
  send(data: string) {
    this.sent.push(data);
  }
  close() {
    this.readyState = 3;
    this.dispatchEvent(new Event('close'));
  }
}

const token = (expiresAt: number) => jwt.sign({ userId: 'wake-user', exp: expiresAt / 1000 }, 'fixture');
const settle = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve();
};

describe('proxy token freshness after suspension', () => {
  let relay: RelayWebSocket | undefined;
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-12-01T00:00:00Z'));
    vi.stubGlobal('BroadcastChannel', undefined);
    setTokenRefreshFunction(null);
    setProxyToken('');
    configureHOW({ getProxyToken, bindProxyToken: undefined });
  });
  afterEach(() => {
    relay?.close();
    relay = undefined;
    setTokenRefreshFunction(null);
    setProxyToken('');
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it.each([-1, 45, 60, 120])(
    'rechecks a cached token with %i seconds left before the relay handshake',
    async (secondsLeft) => {
      const expiresAt = Date.now() + 3_600_000;
      const original = token(expiresAt);
      const fresh = token(expiresAt + 3_600_000);
      const fetcher = vi
        .fn()
        .mockResolvedValueOnce(Response.json({ token: original }))
        .mockResolvedValueOnce(Response.json({ token: fresh }));
      vi.stubGlobal('fetch', fetcher);
      expect(await getProxyToken()).toBe(original);

      // Sleep moves wall time without delivering the scheduled refresh callback.
      vi.setSystemTime(expiresAt - secondsLeft * 1000);
      relay = new RelayWebSocket(
        buildRelayUrl('jp', 'wss://venue.invalid/private'),
        [],
        undefined,
        TestSocket as never,
      );
      TestSocket.instance.dispatchEvent(new Event('open'));
      await settle();
      const shouldRenew = secondsLeft <= 60;
      expect(fetcher).toHaveBeenCalledTimes(shouldRenew ? 2 : 1);
      expect(JSON.parse(TestSocket.instance.sent[0])).toMatchObject({
        type: 'rpc.auth',
        token: shouldRenew ? fresh : original,
      });
      TestSocket.instance.dispatchEvent(
        new MessageEvent('message', { data: JSON.stringify({ type: 'rpc.auth', status: 'success' }) }),
      );
      expect(JSON.parse(TestSocket.instance.sent[1])).toMatchObject({ type: 'rpc.relay' });
      TestSocket.instance.dispatchEvent(
        new MessageEvent('message', { data: JSON.stringify({ type: 'rpc.relay', status: 'open' }) }),
      );
      expect(relay.readyState).toBe(RelayWebSocket.OPEN);
    },
  );

  it('does not reuse a near-expiry cache when its refresh fails', async () => {
    setProxyToken(token(Date.now() + 30_000));
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(null, { status: 503 })));
    expect(await getProxyToken()).toBe('');
    expect(fetch).toHaveBeenCalledOnce();
  });

  it('does not let the recent-fetch throttle reuse a token entering the refresh window', async () => {
    const original = token(Date.now() + 70_000);
    const fresh = token(Date.now() + 3_600_000);
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockResolvedValueOnce(Response.json({ token: original }))
        .mockResolvedValueOnce(Response.json({ token: fresh })),
    );
    expect(await getProxyToken()).toBe(original);
    vi.setSystemTime(Date.now() + 11_000);
    expect(await getProxyToken()).toBe(fresh);
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it.each([false, true])('renews a near-expiry custom-provider cache (failure: %s)', async (fails) => {
    setProxyToken(token(Date.now() + 30_000));
    const fresh = token(Date.now() + 3_600_000);
    const refresh = fails ? vi.fn().mockRejectedValue(new Error('offline')) : vi.fn().mockResolvedValue(fresh);
    setTokenRefreshFunction(refresh);
    expect(await getProxyToken()).toBe(fails ? '' : fresh);
    expect(refresh).toHaveBeenCalledOnce();
  });

  it('hands on a just-issued custom token despite local clock skew, including paced polls', async () => {
    const skewed = token(Date.now() - 3_600_000);
    let routeBackoffUntil = 0;
    let skewedClockToken = '';
    const fetchRoute = vi.fn().mockResolvedValue(skewed);
    const refresh = vi.fn(async () => {
      if (Date.now() < routeBackoffUntil) return skewedClockToken;
      skewedClockToken = await fetchRoute();
      routeBackoffUntil = Date.now() + 2_000;
      return skewedClockToken;
    });
    setTokenRefreshFunction(refresh);

    expect(await getProxyToken()).toBe(skewed);
    for (let i = 0; i < 7; i++) {
      vi.setSystemTime(Date.now() + 250);
      expect(await getProxyToken()).toBe(skewed);
    }
    expect(refresh).toHaveBeenCalledTimes(8);
    expect(fetchRoute).toHaveBeenCalledOnce();
    vi.setSystemTime(Date.now() + 250);
    expect(await getProxyToken()).toBe(skewed);
    expect(fetchRoute).toHaveBeenCalledTimes(2);
  });

  it.each(['empty', 'throw'] as const)(
    'stops handing on a skewed-clock token when a later callback is %s',
    async (failure) => {
      const skewed = token(Date.now() - 3_600_000);
      const refresh = vi.fn().mockResolvedValueOnce(skewed);
      if (failure === 'empty') refresh.mockResolvedValue('');
      else refresh.mockRejectedValue(new Error('offline'));
      setTokenRefreshFunction(refresh);

      expect(await getProxyToken()).toBe(skewed);
      expect(await getProxyToken()).toBe('');
      expect(refresh).toHaveBeenCalledTimes(2);
    },
  );

  it.each(['empty', 'throw'] as const)(
    'does not hand on a cached custom token after wake when refresh is %s',
    async (failure) => {
      const original = token(Date.now() + 3_600_000);
      setProxyToken(original);
      const refresh =
        failure === 'empty' ? vi.fn().mockResolvedValue('') : vi.fn().mockRejectedValue(new Error('offline'));
      setTokenRefreshFunction(refresh);
      expect(await getProxyToken()).toBe(original);
      expect(refresh).not.toHaveBeenCalled();

      vi.setSystemTime(Date.now() + 7_200_000);
      expect(await getProxyToken()).toBe('');
      expect(refresh).toHaveBeenCalledOnce();
    },
  );
});
