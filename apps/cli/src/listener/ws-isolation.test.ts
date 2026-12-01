import { beforeEach, expect, it, vi } from 'vitest';
import type { ServerWebSocket } from 'bun';
import type { WsSessionData } from './ws';

const approval = vi.hoisted(() => vi.fn<() => Promise<boolean>>());
vi.mock('./prompt', () => ({ promptApproval: approval }));
vi.mock('../logger', () => ({
  logger: { info: vi.fn(), warn: vi.fn(), error: vi.fn() },
  originalConsoleLog: vi.fn(),
  originalConsoleWarn: vi.fn(),
  originalConsoleError: vi.fn(),
  writeAbovePrompt: (write: () => void) => write(),
  isStdoutReservedForJson: () => false,
}));
beforeEach(() => {
  vi.resetModules();
  approval.mockReset();
  approval.mockResolvedValue(false);
});

function socket() {
  const frames: unknown[] = [];
  // Spread so bun-types releases without socket flow control still accept the fixture.
  const flowControl = { pause() {}, resume() {}, isPaused: false };
  const ws: ServerWebSocket<WsSessionData> = {
    ...flowControl,
    data: { origin: 'https://v3.tealstreet.io', trusted: false, helloSeen: false, webCrossTradeActive: false },
    send: (data) => {
      if (typeof data === 'string') frames.push(JSON.parse(data));
      return 1;
    },
    close: vi.fn(),
    terminate: vi.fn(),
    sendText: () => 1,
    sendBinary: () => 1,
    ping: () => 1,
    pong: () => 1,
    publish: () => 1,
    publishText: () => 1,
    publishBinary: () => 1,
    subscribe: () => true,
    unsubscribe: () => true,
    isSubscribed: () => false,
    subscriptions: [],
    remoteAddress: '127.0.0.1',
    readyState: 1,
    getBufferedAmount: () => 0,
    cork: () => {
      throw new Error('the listener never corks');
    },
  };
  return { ws, frames };
}
async function fixture() {
  const config = await import('../config');
  const login = (userId: string) => {
    const c = config.loadConfig();
    c.auth = { userId, accessToken: 'fixture' };
    config.saveConfig(c);
  };
  login('A');
  const state = await import('./state');
  const { createStandalonePlatformAdapter } = await import('../platform-adapter');
  const { buildWebSocketHandler } = await import('./ws');
  const options = () => ({
    adapter: createStandalonePlatformAdapter(),
    listenerId: state.getListenerId(),
    processCommand: vi.fn(async () => {}),
    notifyOwnAccountWrite: vi.fn(),
    notifyOwnCrossTradeWrite: vi.fn(),
  });
  return { config, login, state, buildWebSocketHandler, options };
}
it('closes A’s approved socket on switch and requires B to approve the same browser again', async () => {
  const f = await fixture();
  f.config.addAccount({ name: 'A', exchange: 'bybit', apiKey: 'fixture-A', apiSecret: 'fixture-A-secret' });
  f.state.addTrustedClient({ clientId: 'browser', label: 'A browser', origin: 'https://v3.tealstreet.io' });
  const handler = f.buildWebSocketHandler(f.options());
  const a = socket();
  handler.open?.(a.ws);
  await handler.message?.(a.ws, JSON.stringify({ t: 'hello', clientId: 'browser' }));
  expect(a.ws.data.trusted).toBe(true);
  expect(JSON.stringify(a.frames)).toContain('fixture-A-secret');
  f.login('B');
  expect(a.ws.data.trusted).toBe(false);
  expect(a.ws.close).toHaveBeenCalledWith(4001, 'login-changed');
  const next = f.buildWebSocketHandler(f.options());
  const b = socket();
  next.open?.(b.ws);
  await next.message?.(b.ws, JSON.stringify({ t: 'hello', clientId: 'browser' }));
  expect(b.ws.data.trusted).toBe(false);
  expect(approval).toHaveBeenCalledTimes(1);
  expect(JSON.stringify(b.frames)).not.toContain('fixture-A-secret');
});
it('does not save a pending A approval or send its snapshot after switching to B', async () => {
  const f = await fixture();
  let approve: (value: boolean) => void = () => {};
  approval.mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        approve = resolve;
      }),
  );
  const handler = f.buildWebSocketHandler(f.options());
  const { ws, frames } = socket();
  handler.open?.(ws);
  const pending = handler.message?.(ws, JSON.stringify({ t: 'hello', clientId: 'pending' }));
  f.login('B');
  approve(true);
  await pending;
  expect(f.state.isTrusted('pending')).toBeUndefined();
  expect(ws.data.trusted).toBe(false);
  expect(frames).toEqual([]);
});

// NX #10710: welcome answers the browser's challenge with an HMAC under the pairing
// secret; the secret itself never goes over the socket.
it('answers a hello challenge with the pairing proof, and only with the proof', async () => {
  const f = await fixture();
  const { computePairingProof } = await import('./pairing');
  f.state.addTrustedClient({ clientId: 'browser', label: 'A browser', origin: 'https://v3.tealstreet.io' });
  const handler = f.buildWebSocketHandler(f.options());
  const challenge = 'c'.repeat(64);
  const withChallenge = socket();
  handler.open?.(withChallenge.ws);
  await handler.message?.(withChallenge.ws, JSON.stringify({ t: 'hello', clientId: 'browser', challenge }));
  const welcome = withChallenge.frames.find((frame) => (frame as { t?: string }).t === 'welcome');
  expect(welcome).toMatchObject({ pairingProof: computePairingProof(f.state.getPairingSecret(), challenge) });
  expect(JSON.stringify(withChallenge.frames)).not.toContain(f.state.getPairingSecret());

  const noChallenge = socket();
  handler.open?.(noChallenge.ws);
  await handler.message?.(noChallenge.ws, JSON.stringify({ t: 'hello', clientId: 'browser', challenge: 'not-hex' }));
  expect(noChallenge.frames.find((frame) => (frame as { t?: string }).t === 'welcome')).not.toHaveProperty('pairingProof');
});

// Review on #3941 at 48eafe35: a pairing secret that cannot be read or replaced closes the
// socket instead of leaving it trusted with no welcome.
it('closes, never trusts, a known client it cannot welcome', async () => {
  const f = await fixture();
  const { mkdirSync, rmSync } = await import('node:fs');
  const { getStoragePath } = await import('../storage-context');
  rmSync(getStoragePath('pairing.json'), { force: true });
  mkdirSync(getStoragePath('pairing.json'));
  f.state.addTrustedClient({ clientId: 'browser', label: 'A browser', origin: 'https://v3.tealstreet.io' });
  const handler = f.buildWebSocketHandler(f.options());
  const { ws, frames } = socket();
  handler.open?.(ws);
  await handler.message?.(ws, JSON.stringify({ t: 'hello', clientId: 'browser', challenge: 'c'.repeat(64) }));
  expect(ws.data.trusted).toBe(false);
  expect(frames).toEqual([]);
  expect(ws.close).toHaveBeenCalledWith(4001, 'welcome-failed');
});

// A pre-pairing trusted entry is not welcomed on its own: the operator approves it again.
it('prompts again for a client trusted before pairing', async () => {
  const f = await fixture();
  const { writeFileSync } = await import('node:fs');
  const { getStoragePath } = await import('../storage-context');
  const legacy = { clientId: 'browser', label: 'Old tab', origin: 'https://v3.tealstreet.io', approvedAt: 1 };
  writeFileSync(getStoragePath('trusted-clients.json'), JSON.stringify({ clients: [legacy] }), { mode: 0o600 });
  approval.mockResolvedValue(true);
  const handler = f.buildWebSocketHandler(f.options());
  const { ws, frames } = socket();
  handler.open?.(ws);
  await handler.message?.(ws, JSON.stringify({ t: 'hello', clientId: 'browser' }));
  expect(approval).toHaveBeenCalledTimes(1);
  expect(ws.data.trusted).toBe(true);
  expect(frames.some((frame) => (frame as { t?: string }).t === 'welcome')).toBe(true);
  expect(f.state.isTrusted('browser')).toMatchObject({ paired: true });
});
