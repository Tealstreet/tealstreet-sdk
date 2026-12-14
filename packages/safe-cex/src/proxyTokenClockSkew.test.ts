import jwt from 'jsonwebtoken';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// A phone (React Native) is not a Node runtime, so it measures a server offset.
vi.mock('./utils/runtime', () => ({ isNodeOrBunRuntime: () => false }));
// No venue clock either: only the server time source below can measure skew.
vi.mock('axios', () => ({ default: { get: vi.fn().mockRejectedValue(new Error('offline')) } }));

type AccessToken = typeof import('./accessToken');
type VirtualClock = (typeof import('./utils/virtualClock'))['virtualClock'];

const AHEAD_MS = 3_600_000;
const token = (expiresAt: number) => jwt.sign({ userId: 'skew-user', exp: Math.floor(expiresAt / 1000) }, 'fixture');

/**
 * Mirrors tealstreet-mobile `src/mobile/config/proxyToken.ts`: the refresh
 * callback paces its route after a skewed-clock success and hands that token on
 * during the backoff; the host lookup accepts a locally expired token only when
 * it is that just-issued one.
 */
function installMobileProxyToken(access: AccessToken, fetchRoute: () => Promise<string>) {
  let routeBackoffUntil = -Infinity;
  let skewedClockToken: string | null = null;
  access.setTokenRefreshFunction(async () => {
    if (Date.now() < routeBackoffUntil) return skewedClockToken ?? '';
    const routeToken = await fetchRoute();
    if (!routeToken) {
      skewedClockToken = null;
      routeBackoffUntil = Date.now() + 2_000;
      return '';
    }
    if (access.isTokenExpired(routeToken)) {
      routeBackoffUntil = Date.now() + 2_000;
      skewedClockToken = routeToken;
      return routeToken;
    }
    skewedClockToken = null;
    routeBackoffUntil = -Infinity;
    return routeToken;
  });
  return async (): Promise<{ token: string | null; refused: false }> => {
    const value = await access.getProxyToken();
    if (value && !access.isTokenExpired(value)) return { token: value, refused: false };
    return { token: value && value === skewedClockToken ? value : null, refused: false };
  };
}

describe('custom proxy token on a skewed device clock (TEAL-558)', () => {
  let access: AccessToken;
  let virtualClock: VirtualClock;
  let serverNow: () => number;
  const serverTime = vi.fn<() => Promise<number | undefined>>();

  beforeEach(async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date', 'performance'] });
    // The device runs an hour ahead of the server that issues tokens.
    vi.setSystemTime(new Date('2026-12-01T01:00:00Z'));
    serverNow = () => Date.now() - AHEAD_MS;
    serverTime.mockImplementation(async () => serverNow());
    vi.stubGlobal('BroadcastChannel', undefined);
    // Fresh singletons: the measured offset and its rate limit are realm state.
    vi.resetModules();
    access = await import('./accessToken');
    ({ virtualClock } = await import('./utils/virtualClock'));
    virtualClock.setServerTimeSource(serverTime);
  });
  afterEach(() => {
    access.setTokenRefreshFunction(null);
    access.setProxyToken('');
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('hands a just-issued token to the mobile host through the measured offset, serving paced polls from it', async () => {
    const issued = token(serverNow() + 900_000);
    const fetchRoute = vi.fn().mockResolvedValue(issued);
    const ask = installMobileProxyToken(access, fetchRoute);
    expect(access.isTokenExpired(issued)).toBe(true);

    await expect(ask()).resolves.toEqual({ token: issued, refused: false });
    expect(virtualClock.getCurrentTimeMs()).toBe(serverNow());
    for (let i = 0; i < 7; i++) {
      vi.advanceTimersByTime(250);
      await expect(ask()).resolves.toEqual({ token: issued, refused: false });
    }
    expect(fetchRoute).toHaveBeenCalledOnce();
    expect(serverTime).toHaveBeenCalledOnce();
  });

  it.each([
    ['already expired', -60_000],
    ['inside the refresh window', 30_000],
  ])('never hands on a token the measured server time calls %s', async (_name, lifetimeMs) => {
    const stale = token(serverNow() + lifetimeMs);
    const ask = installMobileProxyToken(access, vi.fn().mockResolvedValue(stale));

    await expect(ask()).resolves.toEqual({ token: null, refused: false });
    expect(virtualClock.getCurrentTimeMs()).toBe(serverNow());
  });

  it('does not tolerate skew it could not measure, and does not re-measure on every poll', async () => {
    serverTime.mockResolvedValue(undefined);
    const issued = token(serverNow() + 900_000);
    const fetchRoute = vi.fn().mockResolvedValue(issued);
    const ask = installMobileProxyToken(access, fetchRoute);

    await expect(ask()).resolves.toEqual({ token: null, refused: false });
    expect(virtualClock.getCurrentTimeMs()).toBe(Date.now());
    vi.advanceTimersByTime(250);
    await expect(ask()).resolves.toEqual({ token: null, refused: false });
    expect(serverTime).toHaveBeenCalledOnce();
    expect(fetchRoute).toHaveBeenCalledOnce();
  });

  it('stops handing it on once the measured server time reaches its refresh window', async () => {
    const issued = token(serverNow() + 900_000);
    const fresh = token(serverNow() + 1_800_000);
    const fetchRoute = vi.fn().mockResolvedValueOnce(issued).mockResolvedValueOnce(fresh);
    const ask = installMobileProxyToken(access, fetchRoute);
    await expect(ask()).resolves.toEqual({ token: issued, refused: false });

    vi.advanceTimersByTime(841_000);
    await expect(ask()).resolves.toEqual({ token: fresh, refused: false });
    expect(fetchRoute).toHaveBeenCalledTimes(2);
  });
});
