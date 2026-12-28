import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createCosignedClient, type CosignedClient } from './cosignedClient';
import { createOrderRoute } from './orderRoute';

vi.mock('./hyperliquidKeyCheck', () => ({ checkHyperliquidKey: vi.fn() }));

/** The exchange server and the trade tunnel, by address. The tunnel answers as `tunnel` says. */
class FakeSocket extends EventTarget {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  readonly OPEN = 1;
  readyState = 0;
  bufferedAmount = 0;
  sent: any[] = [];
  constructor(readonly url: string) {
    super();
    const isTunnel = url.includes('/tunnel');
    (isTunnel ? tunnel.sockets : servers).push(this);
    setTimeout(() => {
      if (isTunnel && tunnel.unreachable) return this.close(1006);
      this.readyState = 1;
      this.dispatchEvent(new Event('open'));
      if (isTunnel) this.receive({ type: 'serverTime', serverTime: Date.now() });
    }, 10);
  }
  receive(message: object) {
    if (this.readyState === 1) this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(message) }));
  }
  send(raw: string) {
    const message = JSON.parse(raw);
    this.sent.push(message);
    // Its regular clock message can land in the middle of any sign-in.
    if (message.type === 'rpc.auth') setTimeout(() => this.receive({ type: 'serverTime', serverTime: Date.now() }), 5);
    if (message.type === 'rpc.auth' && tunnel.answers)
      setTimeout(
        () => this.receive(tunnel.refuses ? { type: 'rpc.auth', error: 'InvalidSignature' } : { type: 'rpc.auth' }),
        10,
      );
    if (message.t === 'ping') setTimeout(() => this.receive({ t: 'pong', d: {} }), 5);
    if (message.type === 'rpc.ping') setTimeout(() => this.receive({ type: 'rpc.ping', status: 'success' }), 5);
  }
  close(code = 1000) {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.dispatchEvent(Object.assign(new Event('close'), { code, reason: '', wasClean: true }));
  }
}

const tunnel = { sockets: [] as FakeSocket[], unreachable: false, refuses: false, answers: true };
let servers: FakeSocket[] = [];
const live = () => tunnel.sockets.at(-1)!;
const signIns = () => tunnel.sockets.flatMap(({ sent }) => sent).filter(({ type }) => type === 'rpc.auth');
const part = (value: object) => Buffer.from(JSON.stringify(value)).toString('base64url');
const jwt = (iss: string, seconds = 3600) =>
  `${part({ alg: 'RS256' })}.${part({ iss, exp: Math.floor(Date.now() / 1000) + seconds, n: Math.random() })}.signature`;
const flowstack = (seconds?: number) => jwt('https://api.flowstack.build', seconds);
const pass = (ms: number) => vi.advanceTimersByTimeAsync(ms);

let client: CosignedClient;
let getToken: () => string | Promise<string>;
const onOrderRoute = vi.fn();
const said = () => onOrderRoute.mock.calls.map(([open]) => open);
const connect = () => {
  client = createCosignedClient({ url: 'wss://host/account', getToken: () => getToken(), onOrderRoute });
};

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal('WebSocket', FakeSocket);
  for (const method of ['info', 'log', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => undefined);
  Object.assign(tunnel, { sockets: [], unreachable: false, refuses: false, answers: true });
  onOrderRoute.mockReset();
  getToken = () => flowstack();
  servers = [];
});
afterEach(() => {
  client.close();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe('whether orders can get through', () => {
  it('opens before any order, and is not called blocked while it still connects', async () => {
    connect();
    expect(client.orderRouteOpen).toBeUndefined();
    tunnel.answers = false;
    await pass(1000);
    expect(live().readyState).toBe(1);
    expect(client.orderRouteOpen, 'open, but not signed in').toBeUndefined();
    live().receive({ type: 'rpc.auth' });
    await pass(0);
    expect(client.orderRouteOpen).toBe(true);
    expect(said()).toEqual([true]);
  });

  it('says it is blocked when the first attempt fails, and when it opens after all', async () => {
    tunnel.unreachable = true;
    connect();
    await pass(1000);
    expect(client.orderRouteOpen).toBe(false);
    // Longer than an order or the sign-in may wait: only the connection itself is still trying.
    await pass(60_000);
    expect(said()).toEqual([false]);
    tunnel.unreachable = false;
    await pass(15_000);
    expect(client.orderRouteOpen).toBe(true);
    expect(said()).toEqual([false, true]);
  });

  it('follows a connection lost later and back again, with no order to sign it in', async () => {
    connect();
    await pass(1000);
    live().close(1006);
    expect(client.orderRouteOpen).toBe(false);
    await pass(15_000);
    expect(said()).toEqual([true, false, true]);
    expect(tunnel.sockets).toHaveLength(2);
    expect(signIns()).toHaveLength(2);
    expect(tunnel.sockets.flatMap(({ sent }) => sent).filter(({ type }) => type === 'rpc.http')).toEqual([]);
  });

  it('is false for a refused token, stops asking, and recovers with an accepted one', async () => {
    tunnel.refuses = true;
    connect();
    await pass(1000);
    expect(said()).toEqual([false]);
    await pass(60_000);
    const asked = signIns().length;
    expect(asked).toBeLessThan(15);
    await pass(60_000);
    expect(signIns()).toHaveLength(asked);
    tunnel.refuses = false;
    live().close(1008);
    await pass(15_000);
    expect(said()).toEqual([false, true]);
  });

  it('comes back once a token can be fetched again, with the connection up all along', async () => {
    connect();
    await pass(1000);
    getToken = () => Promise.reject(new Error('HTTP 503'));
    live().close(1006);
    await pass(30_000);
    expect(live().readyState).toBe(1);
    expect(said()).toEqual([true, false]);
    getToken = () => flowstack();
    await pass(10_000);
    expect(said()).toEqual([true, false, true]);
    expect(tunnel.sockets).toHaveLength(2);
  });

  it.each([
    ['is accepted', () => undefined],
    ['takes long to fetch', () => (getToken = () => new Promise(() => {}))],
    ['cannot be fetched', () => (getToken = () => Promise.reject(new Error('HTTP 503')))],
  ])('stays true through a renewal that %s', async (_, arrange) => {
    connect();
    await pass(1000);
    arrange();
    live().receive({ type: 'rpc.auth', error: 'ExpiredSignature' });
    for (let elapsed = 0; elapsed < 10_000; elapsed += 5) {
      await pass(5);
      expect(client.orderRouteOpen).toBe(true);
    }
    expect(said()).toEqual([true]);
  });

  it('signs in with the new token before the old one ends, though none could be had when the tunnel asked', async () => {
    const old = flowstack(120);
    getToken = () => old;
    connect();
    await pass(1000);
    servers[0].receive({ t: 'session', d: { resumeId: 'r1', resumeProof: 'p1' } });
    await pass(89_000);
    live().receive({ type: 'rpc.auth', error: 'ExpiredSignature' });
    await pass(5_000);
    expect(signIns().map(({ token }) => token)).toEqual([old]);
    const fresh = flowstack();
    getToken = () => fresh;
    await pass(22_000);
    expect(signIns().map(({ token }) => token)).toEqual([old, fresh]);
    expect(tunnel.sockets).toHaveLength(1);
    expect(said()).toEqual([true]);
  });

  it.each([
    ['has no session to resume', () => undefined],
    // Its own token is far from its end, as after a change it made earlier.
    ['has nothing to renew', () => servers[0].receive({ t: 'session', d: { resumeId: 'r1', resumeProof: 'p1' } })],
    ['is down', () => servers.at(-1)!.close(1006)],
  ])('renews by itself while the server connection %s', async (_, arrange) => {
    const old = flowstack(3600);
    getToken = () => old;
    connect();
    await pass(1000);
    live().receive({ type: 'rpc.auth', error: 'ExpiredSignature' });
    await pass(5_500);
    arrange();
    expect(signIns()).toHaveLength(1);
    const fresh = flowstack(7200);
    getToken = () => fresh;
    await pass(11_000);
    expect(signIns().map(({ token }) => token)).toEqual([old, fresh]);
    expect(said()).toEqual([true]);
  });

  it('is false at once when a slept connection is replaced, also while an answer is awaited', async () => {
    const opened = vi.fn();
    const route = createOrderRoute(flowstack, () => true, opened);
    route.warmUp();
    await pass(1000);
    const sent = route.transport.restAdapter({} as never)!({
      method: 'POST',
      url: 'https://api.hyperliquid.xyz/exchange',
      data: '{}',
      headers: {},
    } as never);
    const ended = Promise.resolve(sent).then(
      () => 'answered',
      () => 'unanswered',
    );
    await pass(100);
    expect(route.open).toBe(true);
    route.reconnect();
    expect(route.open).toBe(false);
    await pass(3_000);
    await expect(ended).resolves.toBe('unanswered');
    expect(opened.mock.calls).toEqual([[true], [false], [true]]);
    route.dispose();
  });

  it('is false once on close, and silent after', async () => {
    connect();
    await pass(1000);
    const seen: unknown[] = [];
    onOrderRoute.mockImplementation(() => seen.push(client.orderRouteOpen));
    client.close();
    client.close();
    await pass(20_000);
    expect(seen).toEqual([false]);
    expect(said()).toEqual([true, false]);
    expect(client.orderRouteOpen).toBe(false);
  });

  it('says nothing after its end, while orders already sent may still finish', async () => {
    const opened = vi.fn();
    const route = createOrderRoute(flowstack, () => true, opened);
    route.warmUp();
    await pass(1000);
    route.end();
    live().close(1006);
    await pass(20_000);
    expect(opened.mock.calls).toEqual([[true], [false]]);
    expect(route.open).toBe(false);
    route.dispose();
  });

  it('survives a handler that throws', async () => {
    onOrderRoute.mockImplementation(() => {
      throw new Error('host');
    });
    connect();
    await pass(1000);
    live().close(1006);
    await pass(15_000);
    expect(said()).toEqual([true, false, true]);
    expect(() => client.close()).not.toThrow();
  });

  it('knows nothing of a session whose orders go straight to the exchange', async () => {
    getToken = () => jwt('https://elsewhere.test');
    connect();
    await pass(30_000);
    expect(tunnel.sockets).toEqual([]);
    expect(client.orderRouteOpen).toBeUndefined();
    client.close();
    expect(onOrderRoute).not.toHaveBeenCalled();
  });
});
