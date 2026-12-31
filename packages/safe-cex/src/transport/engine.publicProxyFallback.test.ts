// A direct account's public reads after the browser cannot reach the venue: the public
// proxy first, the exchange proxy when the public proxy is down too (Review A, #3843).
import type { HttpResponse, Transport } from '@tealstreet/safe-cex-wasm/host';

import { describe, expect, it, vi } from 'vitest';

import { bindProxyTokenLookup } from '../accessToken';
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
  lastProxyKeyFailure: () => undefined,
}));

const PROXY = 'https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy/';
const PUBLIC_PROXY = 'https://fsjnpy143pbz-tyo.tealstreet.io/api/public_proxy/';
const TICKERS = 'https://api.bybit.com/v5/market/tickers?category=linear';
const ok = (): HttpResponse => ({ status: 200, headers: '', body: new TextEncoder().encode('{"retCode":0}') });

type Sent = { url: string; headers: Record<string, string> };

type Outage = { publicDown: boolean; exchangeDown?: boolean; now?: number };

/** The browser's fetch: venue-direct URLs reject, and so does each proxy while it is down. */
const browser = (outage: boolean | Outage) => {
  const state: Outage = typeof outage === 'boolean' ? { publicDown: outage } : outage;
  const sent: Sent[] = [];
  const send = async (url: string, headers: Record<string, string> = {}): Promise<HttpResponse> => {
    sent.push({ url, headers });
    if (!url.startsWith('https://fsjnpy143pbz-tyo.tealstreet.io/')) throw new TypeError('Failed to fetch');
    if (state.publicDown && url.startsWith(PUBLIC_PROXY)) throw new TypeError('Failed to fetch');
    if (state.exchangeDown && url.startsWith(PROXY)) throw new TypeError('Failed to fetch');
    return ok();
  };
  const raw: Transport = {
    now: () => state.now ?? 0,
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

const settle = (p: Promise<HttpResponse>) =>
  p.then(
    (r) => r.status,
    (e: Error) => `${e.name}: ${e.message}`,
  );

const within = <T>(ms: number, p: Promise<T>) =>
  Promise.race([p, new Promise<'stalled'>((resolve) => setTimeout(() => resolve('stalled'), ms))]);

const outcome = (p: Promise<HttpResponse>) =>
  p.then(
    (r) => r.status,
    (e) => String(e),
  );

/** D: direct, P: public proxy, X: exchange proxy. */
const routeOf = (url: string) => (url.startsWith(PUBLIC_PROXY) ? 'P' : url.startsWith(PROXY) ? 'X' : 'D');

const signedOut = (raw: Transport, failures: string[] = []) =>
  createEngineTransport(
    'bybit',
    { key: '', secret: '', publicDataOnly: true, transport: tealstreetTransport },
    raw,
    undefined,
    (message) => failures.push(message),
  );

const restoreLookup = () => vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => 'proxy-fixture');

const bothRoutesNotices = (failures: string[]) => failures.filter((f) => f.includes('directly or through'));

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

  // Review B @a634c164.
  it('a signed-out account goes back to the public proxy once it recovers, without waiting for a token', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state = { publicDown: true };
    const { raw, sent } = browser(state); // direct always rejects; public proxy rejects while state.publicDown
    const route = createEngineTransport(
      'bybit',
      { key: '', secret: '', publicDataOnly: true, transport: tealstreetTransport },
      raw,
      undefined,
      () => undefined,
    );
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      await expect(read(route, 2)).rejects.toThrow(TypeError); // one public-proxy blip
      state.publicDown = false;
      // head: 'stalled' — read 3 waits 15 s for a token on /api/exchange_proxy
      expect(await within(2_000, settle(read(route, 3)))).toBe(200);
      expect(sent.at(-1)?.url).toBe(`${PUBLIC_PROXY}${TICKERS}`);
    } finally {
      route.dispose!();
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => 'proxy-fixture');
    }
  });

  it('signed in, both proxies down: alternates routes, one notice, no venue key or token on the public proxy', async () => {
    const { raw, sent } = browser({ publicDown: true, exchangeDown: true });
    const failures: string[] = [];
    const route = keyed(raw, failures);
    try {
      for (let attempt = 1; attempt <= 7; attempt++) await expect(read(route, attempt)).rejects.toThrow(TypeError);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'X', 'P', 'X', 'P', 'X']);
      expect(bothRoutesNotices(failures)).toHaveLength(1);
      for (const s of sent.filter((s) => routeOf(s.url) === 'P')) {
        expect(carriesProxyToken(s.headers)).toBe(false);
        expect(Object.keys(s.headers).some((name) => name.toLowerCase().startsWith('x-bapi'))).toBe(false);
      }
    } finally {
      route.dispose!();
    }
  });

  it('signed in, public proxy down, exchange proxy up: no both-routes notice', async () => {
    const { raw } = browser(true);
    const failures: string[] = [];
    const route = keyed(raw, failures);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      for (let attempt = 2; attempt <= 5; attempt++) await settle(read(route, attempt));
      expect(bothRoutesNotices(failures)).toEqual([]);
    } finally {
      route.dispose!();
    }
  });

  // Review A @a634c164.
  it('raises no notice while the exchange proxy is still answering for a down public proxy', async () => {
    const { raw } = browser({ publicDown: true, exchangeDown: false });
    const failures: string[] = [];
    const route = keyed(raw, failures);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      await expect(read(route, 2)).rejects.toThrow(TypeError); // public proxy down
      expect(await outcome(read(route, 3))).toBe(200); // exchange proxy
      expect(await outcome(read(route, 4))).toBe(200); // stays there while it works
      expect(failures).toEqual([]);
    } finally {
      route.dispose!();
    }
  });

  it('returns to the public proxy once the exchange proxy fails too', async () => {
    const down = { publicDown: true, exchangeDown: true };
    const { raw, sent } = browser(down);
    const failures: string[] = [];
    const route = keyed(raw, failures);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      for (let attempt = 2; attempt <= 5; attempt++) await outcome(read(route, attempt));
      expect(failures.length).toBeGreaterThan(0); // both down: visible
      down.publicDown = false;
      const after: unknown[] = [];
      for (let attempt = 6; attempt <= 8; attempt++) after.push(await outcome(read(route, attempt)));
      expect(after).toContain(200);
      expect(sent.filter((s) => s.url.startsWith(PUBLIC_PROXY)).length).toBeGreaterThan(1);
    } finally {
      route.dispose!();
    }
  });

  // Review A @2c8a1139.
  it('a token lookup that never answers holds a read for at most the 1 s probe', async () => {
    vi.useFakeTimers();
    let started!: () => void;
    const lookupStarted = new Promise<void>((resolve) => (started = resolve));
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => {
      started();
      return new Promise<string>(() => undefined);
    });
    const state = { publicDown: true };
    const { raw, sent } = browser(state);
    const route = signedOut(raw);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      const waiting = settle(read(route, 2));
      await lookupStarted;
      await vi.advanceTimersByTimeAsync(999);
      expect(await Promise.race([waiting, Promise.resolve('pending')])).toBe('pending');
      await vi.advanceTimersByTimeAsync(1);
      expect(await Promise.race([waiting, Promise.resolve('pending')])).toBe('TypeError: Failed to fetch'); // at the 1 s bound
      state.publicDown = false;
      expect(await settle(read(route, 3))).toBe(200);
      expect(sent.at(-1)?.url).toBe(`${PUBLIC_PROXY}${TICKERS}`);
    } finally {
      route.dispose!();
      vi.useRealTimers();
      restoreLookup();
    }
  });

  it('a signed-out account whose public proxy stays down is told so', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const { raw, sent } = browser(true);
    const failures: string[] = [];
    const route = createEngineTransport(
      'bybit',
      { key: '', secret: '', publicDataOnly: true, transport: tealstreetTransport },
      raw,
      undefined,
      (message) => failures.push(message),
    );
    try {
      for (let attempt = 1; attempt <= 4; attempt++) await settle(read(route, attempt));
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'P', 'P']);
      expect(bothRoutesNotices(failures)).toHaveLength(1);
    } finally {
      route.dispose!();
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => 'proxy-fixture');
    }
  });

  // Review B @2c8a1139.
  it('signed out: after the public proxy recovers, reads stop asking for a proxy token', async () => {
    let lookups = 0;
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
      lookups += 1;
      return '';
    });
    const state = { publicDown: true };
    const { raw } = browser(state);
    const route = signedOut(raw);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      await expect(read(route, 2)).rejects.toThrow(TypeError); // one public-proxy blip
      state.publicDown = false;
      expect(await settle(read(route, 3))).toBe(200);
      const afterRecovery = lookups;
      for (let attempt = 4; attempt <= 8; attempt++) expect(await settle(read(route, attempt))).toBe(200);
      expect(lookups - afterRecovery).toBe(0); // head: expected 5 to be +0
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a hung token lookup does not slow every read once the public proxy is back', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => new Promise<string>(() => undefined));
    const state = { publicDown: true };
    const { raw } = browser(state);
    const route = signedOut(raw);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError);
      await expect(read(route, 2)).rejects.toThrow(TypeError);
      state.publicDown = false;
      expect(await within(2_000, settle(read(route, 3)))).toBe(200); // bounded at ~1 s: passes
      expect(await within(300, settle(read(route, 4)))).toBe(200); // head: expected 'stalled' to be 200
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: the first public-proxy failure is already visible', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const { raw } = browser(true);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      await expect(read(route, 2)).rejects.toThrow(TypeError); // first public-proxy failure
      expect(bothRoutesNotices(failures)).toHaveLength(1);
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a token lost after the hand-over sends the next read back to the public proxy', async () => {
    const state = { publicDown: true };
    const { raw, sent } = browser(state);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      await expect(read(route, 2)).rejects.toThrow(TypeError); // public proxy down; a token is held
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
        throw new Error('signed out');
      });
      await expect(settle(read(route, 3))).resolves.not.toBe(200); // the exchange proxy cannot authorize
      state.publicDown = false;
      expect(await settle(read(route, 4))).toBe(200);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'P']);
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a public-proxy answer after a failure on a concurrent read keeps the next read on the public proxy', async () => {
    const state = { publicDown: false };
    const { raw, sent } = browser(state);
    const route = keyed(raw, []);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const [failing, answering] = await Promise.all([prepare(2), prepare(3)]); // both on the public proxy
      state.publicDown = true;
      await expect(failing()).rejects.toThrow(TypeError); // hands the next read to the exchange proxy
      state.publicDown = false;
      expect(await settle(answering())).toBe(200); // the public proxy answers again
      expect(await settle(read(route, 4))).toBe(200);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'P', 'P']);
    } finally {
      route.dispose!();
    }
  });

  // Review A @230c8e7a.
  it('a slow token lookup cannot let an earlier failure outlive a later public-proxy answer', async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    const state = { publicDown: false };
    const { raw, sent } = browser(state);
    const route = keyed(raw, []);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const [failing, answering] = await Promise.all([prepare(2), prepare(3)]); // both on the public proxy
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
        await gate;
        return 'proxy-fixture';
      });
      state.publicDown = true;
      const failed = failing(); // its lookup is still running
      await new Promise((resolve) => setTimeout(resolve, 10));
      state.publicDown = false;
      expect(await settle(answering())).toBe(200); // the public proxy answered after that failure
      release();
      await expect(failed).rejects.toThrow(TypeError);
      restoreLookup();
      expect(await settle(read(route, 4))).toBe(200);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'P', 'P']); // head: [..., 'X']
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a token held in an earlier streak is looked up again before the next hand-over', async () => {
    const down = { publicDown: true, exchangeDown: false };
    const { raw, sent } = browser(down);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // D
      await expect(read(route, 2)).rejects.toThrow(TypeError); // P down, token held
      expect(await settle(read(route, 3))).toBe(200); // X
      down.exchangeDown = true;
      await expect(read(route, 4)).rejects.toThrow(TypeError); // X down: back to P
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => ''); // signed out since
      await expect(read(route, 5)).rejects.toThrow(TypeError); // P down again
      down.publicDown = false;
      expect(await within(2_000, settle(read(route, 6)))).toBe(200);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'X', 'X', 'P', 'P']);
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a second public-proxy outage after recovery is visible again', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1));
      await settle(read(route, 2)); // outage 1: notice
      state.publicDown = false;
      for (let r = 3; r <= 5; r++) {
        state.now! += 30_000; // a 90 s recovery
        expect(await settle(read(route, r))).toBe(200);
      }
      state.publicDown = true;
      await settle(read(route, 6)); // outage 2
      expect(bothRoutesNotices(failures)).toHaveLength(2); // head: expected [ Array(1) ] to have a length of 2 but got 1
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a failure whose lookup settles after a later public-proxy answer raises no notice', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state = { publicDown: false };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await settle(read(route, 1)); // direct fails
      const [failing, answering] = await Promise.all([prepare(2), prepare(3)]); // both on P
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
        await gate;
        return '';
      });
      state.publicDown = true;
      const failed = settle(failing()); // lookup pending
      await new Promise((resolve) => setTimeout(resolve, 10));
      state.publicDown = false;
      expect(await settle(answering())).toBe(200); // the public proxy answered after that failure
      release();
      await failed;
      expect(bothRoutesNotices(failures)).toHaveLength(0); // head: 1, a stale "unreachable" notice
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('the same race later in the session, after earlier public-proxy answers, keeps the next read on P', async () => {
    const state = { publicDown: false };
    const { raw, sent } = browser(state);
    const route = keyed(raw, []);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await settle(read(route, 1)); // D
      expect(await settle(read(route, 2))).toBe(200); // P answers: the session's first answer
      const [failing, answering] = await Promise.all([prepare(3), prepare(4)]);
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
        await gate;
        return 'proxy-fixture';
      });
      state.publicDown = true;
      const failed = settle(failing());
      await new Promise((resolve) => setTimeout(resolve, 10));
      state.publicDown = false;
      expect(await settle(answering())).toBe(200);
      release();
      await failed;
      restoreLookup();
      expect(await settle(read(route, 5))).toBe(200);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'P', 'P', 'P']); // M6: [..., 'X']
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a public proxy that drops one read in three notifies once, not once per drop', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state = { publicDown: false };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1)); // D
      for (let r = 2; r <= 31; r++) {
        state.publicDown = r % 3 === 0;
        await settle(read(route, r));
      }
      expect(bothRoutesNotices(failures)).toHaveLength(1); // head: 10, one per dropped read
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a read in flight before an answer that fails after it still hands the next read over', async () => {
    const state = { publicDown: false };
    const { raw: inner, sent } = browser(state);
    let hold: Promise<void> | undefined;
    const raw: Transport = {
      ...inner,
      prepareHttp: ((prepare: any) => {
        const prepared = (inner.prepareHttp as any)(prepare);
        return {
          ...prepared,
          bind: (network: any) => {
            const bound = prepared.bind(network);
            return {
              ...bound,
              dispatch: () => {
                const gate = hold;
                return gate ? gate.then(() => bound.dispatch()) : bound.dispatch();
              },
            };
          },
        };
      }) as never,
    };
    const route = keyed(raw, []);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await settle(read(route, 1)); // D
      const [inFlight, answering] = await Promise.all([prepare(2), prepare(3)]);
      let release!: () => void;
      hold = new Promise<void>((resolve) => (release = resolve));
      const failed = settle(inFlight()); // sent, no reply yet
      hold = undefined;
      expect(await settle(answering())).toBe(200); // the public proxy answers
      state.publicDown = true;
      release(); // then the earlier read's fetch rejects
      expect(String(await failed)).toMatch(/TypeError/);
      state.publicDown = false;
      expect(await settle(read(route, 4))).toBe(200);
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'P', 'P', 'X']); // capture-at-dispatch: [..., 'P']
    } finally {
      route.dispose!();
    }
  });

  it('signed out: a public proxy that drops one read in four notifies once, not once per drop', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: false, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1)); // D
      for (let r = 2; r <= 41; r++) {
        state.now! += 10_000; // one read every 10 s: a drop every 40 s, inside the quiet window
        state.publicDown = r % 4 === 0;
        await settle(read(route, r));
      }
      expect(bothRoutesNotices(failures)).toHaveLength(1); // head: got 10, one per drop
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: three concurrent answers do not end the notice streak', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: false, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1)); // D
      let r = 2;
      for (let burst = 0; burst < 5; burst++) {
        state.now! += 20_000; // a drop every 20 s, inside the quiet window
        state.publicDown = true;
        await settle(read(route, r++)); // one dropped read
        state.publicDown = false;
        await Promise.all([settle(read(route, r++)), settle(read(route, r++)), settle(read(route, r++))]); // one burst
      }
      expect(bothRoutesNotices(failures)).toHaveLength(1); // head: got 5
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: an outage after a two-read recovery is visible', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1));
      await settle(read(route, 2)); // outage 1: notice
      state.publicDown = false;
      for (let r = 3; r <= 4; r++) {
        state.now! += 40_000; // the two answers span 80 s without a failure
        expect(await settle(read(route, r))).toBe(200); // two reads answered
      }
      state.publicDown = true;
      for (let r = 5; r <= 20; r++) await settle(read(route, r)); // outage 2: sixteen reads fail
      expect(bothRoutesNotices(failures)).toHaveLength(2); // head: got 1
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a public-intent POST the browser cannot fetch does not move reads off direct', async () => {
    const { raw, sent } = browser(false);
    const route = keyed(raw, []);
    try {
      const post = { request: 1, method: 'POST', url: TICKERS, headers: {}, intent: 'public' as const };
      await settle(Promise.resolve(route.prepareHttp!(post)).then((prepared) => prepared.bind(post).dispatch()));
      await settle(read(route, 2));
      expect(sent.map((s) => routeOf(s.url))).toEqual(['D', 'D']); // M8: ['D', 'P']
    } finally {
      route.dispose!();
    }
  });

  it('a short recovery, read silence, then a new outage is visible', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1));
      await settle(read(route, 2)); // outage 1 at t=0: notice
      state.publicDown = false;
      for (let r = 3; r <= 4; r++) {
        state.now! += 1_000; // the chart loads: two answers within 2 s
        expect(await settle(read(route, r))).toBe(200);
      }
      state.now = 600_000; // ten quiet minutes: live data comes over the WebSocket
      state.publicDown = true;
      for (let r = 5; r <= 20; r++) {
        state.now! += 5_000;
        await settle(read(route, r)); // outage 2: sixteen reads fail over 80 s
      }
      expect(bothRoutesNotices(failures)).toHaveLength(2); // head: expected [ Array(1) ] to have a length of 2 but got 1
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a failure is recorded before its token lookup, so an overlapping answer does not end the episode', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await settle(read(route, 1)); // D
      await settle(read(route, 2)); // P fails at 0: notice 1
      state.now = 70_000;
      const [failing, answering] = await Promise.all([prepare(3), prepare(4)]);
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
        await gate;
        return '';
      });
      const failed = settle(failing()); // fails at 70 s; lookup pending
      await new Promise((resolve) => setTimeout(resolve, 10));
      state.publicDown = false;
      expect(await settle(answering())).toBe(200); // answers 0 s after that failure
      release();
      await failed;
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
      state.now = 75_000;
      state.publicDown = true;
      await settle(read(route, 5)); // inside the window restarted at 70 s
      // 70 s after the last failure, the overtaken failure opened a new episode, so read 5 is its one notice.
      expect(bothRoutesNotices(failures)).toHaveLength(2);
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a failure exactly 60 s after the last one starts a new episode, 1 ms earlier does not', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1)); // D
      await settle(read(route, 2)); // P fails at 0: notice 1
      state.now = 59_999;
      await settle(read(route, 3)); // 1 ms inside the window: same episode, window restarts
      expect(bothRoutesNotices(failures)).toHaveLength(1);
      state.now = 119_999;
      await settle(read(route, 4)); // exactly 60 s after the last failure: a new episode
      expect(bothRoutesNotices(failures)).toHaveLength(2); // `>` in place of `>=`: 1
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a clock that steps back cannot shorten the quiet window', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 100_000 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    try {
      await settle(read(route, 1)); // D
      await settle(read(route, 2)); // P fails at 100 s: notice 1
      state.now = 50_000; // the host clock steps back
      await settle(read(route, 3));
      state.now = 150_000; // 50 s after the latest failure seen
      await settle(read(route, 4));
      expect(bothRoutesNotices(failures)).toHaveLength(1); // plain assignment in place of Math.max: 2
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('signed out: a failure caught inside the window stays in it while its token lookup crosses the 60 s mark', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const state: Outage = { publicDown: true, now: 0 };
    const { raw } = browser(state);
    const failures: string[] = [];
    const route = signedOut(raw, failures);
    const prepare = (request: number) => {
      const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const };
      return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
    };
    try {
      await settle(read(route, 1)); // D
      await settle(read(route, 2)); // P fails at 0: notice 1
      state.now = 59_500;
      const [failing, answering] = await Promise.all([prepare(3), prepare(4)]);
      let release!: () => void;
      const gate = new Promise<void>((resolve) => (release = resolve));
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => {
        await gate;
        return '';
      });
      const failed = settle(failing()); // caught at 59.5 s; lookup pending
      await new Promise((resolve) => setTimeout(resolve, 10));
      state.now = 60_500; // the lookup straddles the 60 s mark
      state.publicDown = false;
      expect(await settle(answering())).toBe(200); // 1 s after the failure: the episode stays open
      release();
      await failed;
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
      state.now = 61_000;
      state.publicDown = true;
      await settle(read(route, 5)); // 1.5 s after the last failure
      expect(bothRoutesNotices(failures)).toHaveLength(1); // failure time taken after the lookup: 2
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });
});

// CodeRabbit on #3843: the token probe and cancellation, the token probe and its successors.
describe('the proxy-token probe', () => {
  const prepareRead = (route: ReturnType<typeof createEngineTransport>, request: number, signal?: AbortSignal) => {
    const packet = { request, method: 'GET', url: TICKERS, headers: {}, intent: 'public' as const, signal };
    return Promise.resolve(route.prepareHttp!(packet)).then((prepared) => () => prepared.bind(packet).dispatch());
  };

  it('a cancelled read stops waiting for its token probe', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => new Promise<string>(() => undefined));
    const { raw } = browser(true);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const controller = new AbortController();
      const dispatch = await prepareRead(route, 2, controller.signal);
      const failed = settle(dispatch()); // public proxy fails; the lookup never answers
      setTimeout(() => controller.abort(new Error('called off')), 20);
      expect(await within(300, failed)).not.toBe('stalled'); // head: 'stalled' until the 1 s probe
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a probe that settles after its read was cancelled leaves the route alone', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
    const { raw, sent } = browser(true);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      await expect(read(route, 2)).rejects.toThrow(TypeError); // public proxy, no token: stays on it
      let answer!: (token: string) => void;
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => new Promise<string>((resolve) => (answer = resolve)));
      const controller = new AbortController();
      const dispatch = await prepareRead(route, 3, controller.signal);
      const failed = settle(dispatch());
      await new Promise((resolve) => setTimeout(resolve, 10));
      controller.abort(new Error('called off'));
      await within(300, failed);
      answer('proxy-fixture'); // the cancelled read's probe answers late
      await new Promise((resolve) => setTimeout(resolve, 10));
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => '');
      const before = sent.length;
      await within(1_000, settle(read(route, 4)));
      expect(sent.slice(before).map((s) => routeOf(s.url))).toEqual(['P']); // head: [] (read 4 waits on the exchange proxy)
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a read prepared while the newest probe is unsettled stays on the public proxy', async () => {
    const answers: ((token: string) => void)[] = [];
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => {
      if (answers.length === 0) {
        answers.push(() => undefined);
        return Promise.resolve('proxy-fixture'); // the first probe finds a token
      }
      return new Promise<string>((resolve) => answers.push(resolve));
    });
    const { raw, sent } = browser(true);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const [first, second] = await Promise.all([prepareRead(route, 2), prepareRead(route, 3)]);
      await settle(first()); // public proxy fails; its probe finds the token
      const secondFailed = settle(second()); // fails too; its probe has not answered
      await new Promise((resolve) => setTimeout(resolve, 10));
      const before = sent.length;
      // Routed while the second probe is unsettled.
      const nextFailed = prepareRead(route, 4).then((dispatch) => settle(dispatch()));
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(sent.slice(before).map((s) => routeOf(s.url))).toEqual(['P']); // head: [] (waiting on the exchange proxy's token)
      for (const answer of answers.slice(1)) answer(''); // the token is gone
      await secondFailed;
      await within(1_500, nextFailed);
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('an overtaken probe still commits its answer when no newer probe has answered', async () => {
    const answers: ((token: string) => void)[] = [];
    vi.mocked(bindProxyTokenLookup).mockImplementation(
      () => () => new Promise<string>((resolve) => answers.push(resolve)),
    );
    const { raw, sent } = browser(true);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const [older, newer] = await Promise.all([prepareRead(route, 2), prepareRead(route, 3)]);
      const olderFailed = settle(older());
      await new Promise((resolve) => setTimeout(resolve, 10));
      const newerFailed = settle(newer());
      await new Promise((resolve) => setTimeout(resolve, 10));
      answers[0]!('proxy-fixture'); // the older probe answers first, the newer one is still looking
      await olderFailed;
      vi.mocked(bindProxyTokenLookup).mockImplementation(() => async () => 'proxy-fixture');
      expect(await settle(read(route, 4))).toBe(200);
      expect(routeOf(sent.at(-1)!.url)).toBe('X'); // 83e641d4: 'P', only the newest probe could commit
      answers[1]!('proxy-fixture');
      await newerFailed;
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('a read cancelled before it is sent keeps the exchange-proxy route', async () => {
    const { raw, sent } = browser(true);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      await expect(read(route, 2)).rejects.toThrow(TypeError); // public proxy fails; the token hands over
      const controller = new AbortController();
      controller.abort(new Error('called off'));
      await expect(prepareRead(route, 3, controller.signal)).rejects.toThrow('called off');
      expect(await settle(read(route, 4))).toBe(200);
      expect(routeOf(sent.at(-1)!.url)).toBe('X'); // head: 'P'
    } finally {
      route.dispose!();
    }
  });

  it('an older, slower probe does not overwrite a newer probe\'s token', async () => {
    let lookups = 0;
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => {
      lookups += 1;
      return lookups === 1
        ? new Promise<string>((resolve) => setTimeout(() => resolve(''), 100)) // older: no token, late
        : Promise.resolve('proxy-fixture'); // newer: the token, at once
    });
    const { raw, sent } = browser(true);
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const [older, newer] = await Promise.all([prepareRead(route, 2), prepareRead(route, 3)]);
      const olderFailed = settle(older()); // starts the first probe
      await new Promise((resolve) => setTimeout(resolve, 10));
      await settle(newer()); // starts and settles the second probe
      await olderFailed; // the first probe settles last, with no token
      await settle(read(route, 4));
      expect(routeOf(sent.at(-1)!.url)).toBe('X'); // head: 'P'
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });
});

describe('delta review @83e641d4', () => {
  const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

  it('R2: a continuous overlapping stream of failing reads still raises the notice', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => new Promise<string>((r) => setTimeout(() => r(''), 30)));
    const { raw } = browser({ publicDown: true, exchangeDown: true });
    const failures: string[] = [];
    const route = keyed(raw, failures);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const pending: Promise<unknown>[] = [];
      for (let i = 0; i < 100; i++) {
        pending.push(settle(read(route, 10 + i)));
        await sleep(10);
      }
      const during = bothRoutesNotices(failures).length;
      await Promise.all(pending);
      expect(during).toBeGreaterThan(0); // 83e641d4: 0 (1a333390: 1)
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });

  it('R3: a token holder under concurrent reads settles on the exchange proxy', async () => {
    vi.mocked(bindProxyTokenLookup).mockImplementation(() => () => new Promise<string>((r) => setTimeout(() => r('proxy-fixture'), 30)));
    const { raw, sent } = browser({ publicDown: true, exchangeDown: false });
    const route = keyed(raw, []);
    try {
      await expect(read(route, 1)).rejects.toThrow(TypeError); // direct
      const pending: Promise<unknown>[] = [];
      for (let i = 0; i < 100; i++) {
        pending.push(settle(read(route, 10 + i)));
        await sleep(10);
      }
      await Promise.all(pending);
      const tail = sent.slice(-50).map((s) => routeOf(s.url));
      expect(tail.filter((r) => r === 'X').length).toBeGreaterThan(40); // 83e641d4 and 1a333390: 0, every read 'P'
    } finally {
      route.dispose!();
      restoreLookup();
    }
  });
});
