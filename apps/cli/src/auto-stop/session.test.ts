import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import { afterEach, describe, expect, it, vi } from 'vitest';

// what the CI job without a wasm build sees: loading Auto SL must not load the engine (`terminal-gone.test.ts`)
const engineLoaded = vi.hoisted(() => vi.fn());
vi.mock('../rust-engine', () => {
  engineLoaded();
  return { loadBundledRustEngine: vi.fn(async () => undefined) };
});
vi.mock('../auth', () => ({
  getAuthState: vi.fn(() => ({ state: 'signed_in', userId: 'user-1' })),
  getProxyTokenFromConfig: vi.fn(() => 'proxy-token'),
  getTealstreetApiBaseUrl: vi.fn(() => 'http://localhost:3000'),
}));

import type { RelaySocket } from './gateway';
import { createGatewaySocket } from './gateway';

/** A socket the test drives: `open`, then `receive` frames. */
const fakeSocket = () => {
  const sent: Array<Record<string, unknown>> = [];
  const socket: RelaySocket & { sent: typeof sent; closed: boolean } = {
    sent,
    closed: false,
    send: (data: string) => void sent.push(JSON.parse(data)),
    close: () => {
      socket.closed = true;
    },
    onopen: null,
    onmessage: null,
    onclose: null,
    onerror: null,
  };
  return {
    socket,
    open: () => socket.onopen?.(),
    receive: (frame: Record<string, unknown>) => socket.onmessage?.({ data: JSON.stringify(frame) }),
  };
};

afterEach(() => {
  vi.useRealTimers();
});

describe('one-shot commands never open the Auto SL socket', () => {
  const repl = readFileSync(join(__dirname, '..', 'repl.ts'), 'utf8');
  const section = (start: string) => {
    const from = repl.indexOf(start);
    const next = repl.indexOf('\nexport ', from + 1);
    return repl.slice(from, next === -1 ? undefined : next);
  };

  it('starts the maintainer only from startRepl, and stops it on every REPL exit', () => {
    expect(repl.match(/startAutoStop\(/g)).toHaveLength(1);
    expect(section('export async function startRepl')).toMatch(/startAutoStop\(/);
    // every end of the session awaits this one stop (`repl-session-end.ts`)
    expect(section('export async function startRepl')).toMatch(
      /const stopSession = stopOnce\(async \(\) => \{[^]*?stopAutoStop\(\);[^]*?\}\);\n  onTerminalGone\(stopSession\);\n  setReplSessionStop\(stopSession\);/,
    );
    expect(repl.match(/stopAutoStop\(\)/g)).toHaveLength(1);
    expect(section('export async function runSingleCommand')).not.toMatch(/(start|stop)AutoStop\(/);
    // both one-shot paths save which stop is Auto SL's before they exit
    expect(repl.match(/await saveOneShotAutoStop\(\);/g)).toHaveLength(2);
    expect(repl.slice(repl.indexOf('async function runSingleCommandJson'))).not.toMatch(/startAutoStop/);
  });

  it('opens no socket at import, for `autosl status`, or for a tighten outside the REPL', async () => {
    const createSocket = vi.fn(() => fakeSocket().socket);
    const session = await import('./index');
    const { cmdAutoStopStatus } = await import('./commands');
    const printed: string[] = [];
    const out = {
      printInfo: (t: string) => void printed.push(t),
      printSuccess: (t: string) => void printed.push(t),
      printWarning: (t: string) => void printed.push(t),
      printError: (t: string) => void printed.push(t),
    };
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => new Response('not found', { status: 404 })),
    );
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    await cmdAutoStopStatus(out);
    expect(printed.join('\n')).toMatch(/maintained only while the interactive CLI is open/);
    // never read: nothing to govern by. The one-shot rules themselves are `one-shot.test.ts`'s
    expect(session.autoStopActive({} as never, 'main', 'BTCUSDT', 'long')).toBe(false);
    expect(session.cliAutoStopHost.algoStart?.({} as never, 'main', { input: { kind: 'chase' } } as never)).toEqual({
      kind: 'refused',
      message: expect.stringMatching(/as this chase fills, and only the interactive CLI does that/),
    });
    expect(engineLoaded).not.toHaveBeenCalled();
    expect(createSocket).not.toHaveBeenCalled();
    expect(session.autoStopSessionStatus().running).toBe(false);
    // the REPL's start is what opens it
    session.startAutoStop({ accounts: () => [], warn: () => undefined, createSocket });
    expect(createSocket).toHaveBeenCalledTimes(1);
    session.stopAutoStop();
    expect(session.autoStopSessionStatus().running).toBe(false);
    vi.unstubAllGlobals();
  });
});

describe('Auto SL gateway socket', () => {
  it('authenticates as the CLI, reports authed, and never retries a refused token', () => {
    vi.useFakeTimers();
    const sockets: ReturnType<typeof fakeSocket>[] = [];
    const gateway = createGatewaySocket({
      getToken: () => 'proxy-token',
      createSocket: () => {
        const next = fakeSocket();
        sockets.push(next);
        return next.socket;
      },
    });
    const statuses: string[] = [];
    gateway.subscribeStatus((status) => statuses.push(status));
    gateway.start();
    expect(gateway.send({ type: 'lease.claim' })).toBe(false);
    sockets[0].open();
    expect(sockets[0].socket.sent[0]).toEqual({ type: 'rpc.auth', token: 'proxy-token', source: 'cli' });
    sockets[0].receive({ type: 'rpc.auth', status: 'success' });
    expect(gateway.status()).toBe('authed');
    expect(gateway.send({ type: 'lease.claim' })).toBe(true);
    // a dropped socket is not authed: nothing is sent until the next one authenticates
    sockets[0].socket.onclose?.();
    expect(gateway.status()).toBe('closed');
    expect(gateway.send({ type: 'lease.claim' })).toBe(false);
    vi.advanceTimersByTime(1_000);
    sockets[1].open();
    sockets[1].receive({ type: 'rpc.auth', status: 'error' });
    expect(gateway.status()).toBe('auth_failed');
    vi.advanceTimersByTime(120_000);
    expect(sockets).toHaveLength(2);
    expect(statuses).toEqual(['connecting', 'authed', 'closed', 'connecting', 'auth_failed']);
    gateway.stop();
  });

  it('closes a silent socket so the lease stands down', () => {
    vi.useFakeTimers();
    const sockets: ReturnType<typeof fakeSocket>[] = [];
    const gateway = createGatewaySocket({
      getToken: () => 'proxy-token',
      createSocket: () => {
        const next = fakeSocket();
        sockets.push(next);
        return next.socket;
      },
    });
    gateway.start();
    sockets[0].open();
    sockets[0].receive({ type: 'rpc.auth', status: 'success' });
    vi.advanceTimersByTime(10_000);
    expect(sockets[0].socket.sent.at(-1)).toEqual({ type: 'rpc.ping' });
    vi.advanceTimersByTime(30_000);
    expect(gateway.status()).not.toBe('authed');
    expect(sockets[0].socket.closed).toBe(true);
    gateway.stop();
  });
});
