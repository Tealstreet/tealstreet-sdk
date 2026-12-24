// A WebSocket-shaped client for the tradetunnel's `rpc.relay` mode.
//
// The tunnel pipes a browser socket to a venue's PRIVATE WebSocket through the
// private proxy fleet, so the socket egresses from an IP the user already
// whitelists instead of from their own ISP (see
// docs/plans/TRADETUNNEL_WS_RELAY_v1.md). The wire protocol is two frames after
// connect — `rpc.auth` with the proxy JWT, then `rpc.relay` naming the
// upstream — after which the connection is a verbatim pipe and the tunnel's
// own frames stop.
//
// This class hides that preface behind the standard WebSocket surface: it
// reports `open` only once the tunnel has answered `rpc.relay` with
// `status: "open"`, buffers anything sent before then, and forwards every later
// frame untouched. Every failure before `open` (bad token, relay refused, relay
// disabled on that tunnel, timeout) surfaces as `error` + `close` with NO
// `message` ever dispatched, which is exactly what `WsDirectFallback` counts
// as a silent connect — so the caller's fallback chain advances past the relay
// on its own.
//
// It is constructed by the vendored ReconnectingWebSocket through its
// `WebSocket` option, from a URL of the form
//   wss://<tunnel host>/tunnel?ts-relay=<encoded upstream>
// (`buildRelayUrl`), so the exchange classes keep treating it as just another
// host in `transport/tealstreet/routing/routingTable.ts`. In Node/Bun the inner socket is the `ws`
// client with whatever upgrade options the caller passed (Origin/UA headers,
// ALPN http/1.1 — the tunnel's WAF needs them); in browsers it is the native
// WebSocket, which ignores those options.

import { ConnectionDiagnostics } from './connectionDiagnostics';

import { bindProxyToken } from './config';
import { noteTunnelDialFailed, noteTunnelDialOpened, parseRelayUrl, tunnelDialUrl } from './tunnelEndpoints';

export { buildRelayUrl, isRelayUrl, parseRelayUrl, RELAY_QUERY_PARAM } from './tunnelEndpoints';

const HANDSHAKE_TIMEOUT_MS = 15_000;
const MAX_QUEUED_SENDS = 100;
const NATIVE_PING_INTERVAL_MS = 15_000;
const NATIVE_SILENCE_MS = 45_000;

type NativePingSocket = WebSocket & {
  ping(): void;
  on(event: 'pong', listener: () => void): void;
  off(event: 'pong', listener: () => void): void;
};

function hasNativePing(socket: WebSocket): socket is NativePingSocket {
  return (
    'ping' in socket && typeof socket.ping === 'function' &&
    'on' in socket && typeof socket.on === 'function' &&
    'off' in socket && typeof socket.off === 'function'
  );
}

declare const process: NodeJS.Process & { isBun?: unknown };

// Import ws for Node.js/Bun: Bun's native WebSocket lacks ALPNProtocols, which
// the tunnel needs to force HTTP/1.1. Same pattern as HOWWebSocket.
let NodeWebSocket: (new (url: string, protocols?: string | string[], options?: unknown) => WebSocket) | undefined;
const isNodeOrBun = typeof process !== 'undefined' && (process.versions?.node || process.isBun);
if (isNodeOrBun) {
  try {
    // Dynamic require so browser bundles never see `ws`.
    NodeWebSocket = require('ws');
  } catch {
    // ws not available: fall back to the global WebSocket below.
  }
}

type SendData = string | ArrayBufferLike | Blob | ArrayBufferView;

const makeCloseEvent = (code: number, reason: string, wasClean: boolean): Event => {
  const CloseEventCtor: (new (type: string, init: CloseEventInit) => Event) | undefined = globalThis.CloseEvent;
  if (CloseEventCtor) {
    try {
      return new CloseEventCtor('close', { code, reason, wasClean });
    } catch {
      // fall through to the plain event below
    }
  }
  const event = new Event('close');
  Object.assign(event, { code, reason, wasClean });
  return event;
};

const makeErrorEvent = (message: string): Event => {
  const event = new Event('error');
  Object.assign(event, { message, error: new Error(message) });
  return event;
};

export class RelayWebSocket extends EventTarget {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  readonly CONNECTING = 0;
  readonly OPEN = 1;
  readonly CLOSING = 2;
  readonly CLOSED = 3;

  readonly diagnostics = new ConnectionDiagnostics('relay');
  readonly url: string;
  readonly tunnelUrl: string;
  readonly upstream: string;
  readyState = RelayWebSocket.CONNECTING;
  binaryType: BinaryType = 'blob';
  readonly extensions = '';
  readonly protocol = '';

  onopen: ((event: Event) => void) | null = null;
  onclose: ((event: Event) => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;

  private readonly inner: WebSocket;
  private readonly queue: SendData[] = [];
  private authSent = false;
  private relaySent = false;
  private closeDispatched = false;
  private handshakeTimer: ReturnType<typeof setTimeout> | undefined;
  private keepaliveTimer: ReturnType<typeof setInterval> | undefined;
  private lastReceivedAt = 0;
  // Whether the tunnel socket itself opened, and whether our caller closed it: a socket
  // that closes before opening, unprompted, counts against the tunnel lane.
  private innerOpened = false;
  private closedByCaller = false;
  // Read on the inner socket's open event, outside the creating context.
  private readonly getProxyToken = bindProxyToken();

  constructor(url: string, protocols?: string | string[], nodeOptions?: unknown, WebSocketCtor?: typeof WebSocket) {
    super();
    const { tunnelUrl, upstream } = parseRelayUrl(url);
    this.url = url;
    this.tunnelUrl = tunnelDialUrl(tunnelUrl);
    this.upstream = upstream;
    this.diagnostics.dial(this.tunnelUrl);

    const Socket = WebSocketCtor ?? NodeWebSocket;
    this.inner = Socket
      ? new (Socket as new (url: string, protocols?: string | string[], options?: unknown) => WebSocket)(
          this.tunnelUrl,
          protocols ?? [],
          nodeOptions,
        )
      : // eslint-disable-next-line network/require-fetch-signal -- bounded by handshakeTimer (HANDSHAKE_TIMEOUT_MS) below
        new WebSocket(this.tunnelUrl);
    this.inner.addEventListener('open', this.onInnerOpen);
    this.inner.addEventListener('message', this.onInnerMessage);
    this.inner.addEventListener('close', this.onInnerClose);
    this.inner.addEventListener('error', this.onInnerError);
    this.handshakeTimer = setTimeout(() => this.fail('relay handshake timed out'), HANDSHAKE_TIMEOUT_MS);
  }

  get bufferedAmount(): number {
    return this.inner.bufferedAmount ?? 0;
  }

  send(data: SendData): void {
    if (this.readyState === RelayWebSocket.OPEN) {
      this.inner.send(data as any);
      return;
    }
    if (this.readyState === RelayWebSocket.CONNECTING) {
      if (this.queue.length >= MAX_QUEUED_SENDS) this.queue.shift();
      this.queue.push(data);
      return;
    }
    throw new Error('RelayWebSocket is not open');
  }

  close(code?: number, reason?: string): void {
    if (this.readyState === RelayWebSocket.CLOSING || this.readyState === RelayWebSocket.CLOSED) return;
    this.readyState = RelayWebSocket.CLOSING;
    this.closedByCaller = true;
    this.diagnostics.closed('local');
    this.clearHandshakeTimer();
    this.stopKeepalive();
    try {
      if (code === undefined) this.inner.close();
      else this.inner.close(code, reason);
    } catch {
      this.finish(1006, 'close failed', false);
    }
  }

  // ---- inner socket ----

  private onInnerOpen = () => {
    this.innerOpened = true;
    this.diagnostics.opened(true);
    noteTunnelDialOpened(this.tunnelUrl);
    if (this.readyState !== RelayWebSocket.CONNECTING) return;
    this.getProxyToken()
      .then((token) => {
        if (this.readyState !== RelayWebSocket.CONNECTING) return;
        this.authSent = true;
        this.inner.send(JSON.stringify({ type: 'rpc.auth', token, source: 'worker' }));
      })
      .catch(() => this.fail('proxy token unavailable'));
  };

  private onInnerMessage = (event: Event) => {
    if (!this.checkKeepalive()) return;
    this.lastReceivedAt = Date.now();
    const data = (event as MessageEvent).data;
    if (this.readyState === RelayWebSocket.OPEN) {
      this.dispatchMessage(data);
      return;
    }
    if (this.readyState !== RelayWebSocket.CONNECTING) return;

    // Handshake phase: only the tunnel's own JSON frames arrive here.
    let json: any;
    try {
      json = JSON.parse(typeof data === 'string' ? data : String(data));
    } catch {
      return;
    }
    switch (json?.type) {
      case 'rpc.auth':
        // An IP-whitelisted tunnel greets unprompted; wait for our own. Once signed in, an auth
        // error only asks for a renewal: a refused relay is answered with `rpc.relay`.
        if (!this.authSent || this.relaySent) return;
        if (json.status === 'success') {
          this.relaySent = true;
          this.inner.send(JSON.stringify({ type: 'rpc.relay', upstream: this.upstream }));
        } else {
          this.fail(`tunnel auth failed: ${json.error ?? 'unknown'}`);
        }
        return;
      case 'rpc.relay':
        if (json.status === 'open') this.becomeOpen();
        else this.fail(`relay refused: ${json.error ?? 'unknown'}`);
        return;
      default:
        // serverTime / heartbeat / rpc.ping: tunnel chatter, never surfaced.
        return;
    }
  };

  private onInnerClose = (event: Event & Partial<Pick<CloseEvent, 'code' | 'reason' | 'wasClean'>>) => {
    const {
      code = 1006,
      reason = '',
      wasClean = false,
    } = event;
    if (!this.diagnostics.lastClose) this.diagnostics.closed(code === 1006 || !wasClean ? 'unknown' : 'remote');
    this.finish(code, reason, wasClean);
  };

  private onInnerError = () => {
    if (this.readyState === RelayWebSocket.CLOSED) return;
    this.dispatchError('relay transport error');
  };

  // ---- state transitions ----

  private becomeOpen() {
    this.clearHandshakeTimer();
    this.readyState = RelayWebSocket.OPEN;
    this.diagnostics.established();
    this.startKeepalive();
    const event = new Event('open');
    this.onopen?.(event);
    this.dispatchEvent(event);
    for (const data of this.queue.splice(0)) this.inner.send(data as any);
  }

  private fail(message: string) {
    if (this.readyState === RelayWebSocket.CLOSED) return;
    this.diagnostics.closed('local');
    this.readyState = RelayWebSocket.CLOSING;
    this.clearHandshakeTimer();
    this.stopKeepalive();
    this.dispatchError(message);
    try {
      this.inner.close();
    } catch {
      // ignore
    }
    // The inner close event (if it ever comes) is idempotent via closeDispatched;
    // make sure a socket the tunnel never closes still reports closed.
    this.finish(4000, message, false);
  }

  private finish(code: number, reason: string, wasClean: boolean) {
    if (this.closeDispatched) return;
    this.closeDispatched = true;
    this.clearHandshakeTimer();
    this.stopKeepalive();
    if (!this.innerOpened && !this.closedByCaller) noteTunnelDialFailed(this.tunnelUrl);
    this.readyState = RelayWebSocket.CLOSED;
    this.inner.removeEventListener('open', this.onInnerOpen);
    this.inner.removeEventListener('message', this.onInnerMessage);
    this.inner.removeEventListener('close', this.onInnerClose);
    // The error listener stays: closing a still-connecting Node `ws` emits its abort
    // error on a later tick, and an emitter with no listener throws it uncaught.
    const event = makeCloseEvent(code, reason, wasClean);
    this.onclose?.(event);
    this.dispatchEvent(event);
  }

  private dispatchMessage(data: unknown) {
    const event = new MessageEvent('message', { data });
    this.onmessage?.(event);
    this.dispatchEvent(event);
  }

  private dispatchError(message: string) {
    const event = makeErrorEvent(message);
    this.onerror?.(event);
    this.dispatchEvent(event);
  }

  private clearHandshakeTimer() {
    if (this.handshakeTimer) clearTimeout(this.handshakeTimer);
    this.handshakeTimer = undefined;
  }

  private readonly onNativePong = () => {
    if (this.checkKeepalive()) this.lastReceivedAt = Date.now();
  };

  private checkKeepalive(): boolean {
    if (this.keepaliveTimer !== undefined && Date.now() - this.lastReceivedAt >= NATIVE_SILENCE_MS) {
      this.fail('relay connection silent');
      return false;
    }
    return true;
  }

  private startKeepalive() {
    const socket = this.inner;
    if (!hasNativePing(socket)) return;
    const ping = socket.ping.bind(socket);
    this.lastReceivedAt = Date.now();
    socket.on('pong', this.onNativePong);
    this.keepaliveTimer = setInterval(() => {
      if (this.readyState !== RelayWebSocket.OPEN) return;
      if (!this.checkKeepalive()) return;
      // Relay mode is a verbatim venue pipe: RPC pings would reach the exchange.
      try {
        ping();
      } catch {
        this.fail('relay heartbeat failed');
      }
    }, NATIVE_PING_INTERVAL_MS);
  }

  private stopKeepalive() {
    clearInterval(this.keepaliveTimer);
    this.keepaliveTimer = undefined;
    if (hasNativePing(this.inner)) this.inner.off('pong', this.onNativePong);
  }
}
