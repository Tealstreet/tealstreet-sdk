// The REPL's one authed news-gateway socket for account-critical frames: the Auto SL maintainer lease (`lease.*`,
// TEAL-648) and critical-settings revisions (`settings.*`, TEAL-647). The CLI's port of the web's
// `accountGatewaySocket`. Started from `startRepl` only; one-shot commands never open it.

const DEFAULT_NEWS_WS_URL = 'wss://news.tealstreet.io/ws';

/** The part of `WebSocket` the gateway uses. */
export interface RelaySocket {
  send(data: string): void;
  close(): void;
  onopen: (() => void) | null;
  onmessage: ((event: { data: unknown }) => void) | null;
  onclose: (() => void) | null;
  onerror: ((event: unknown) => void) | null;
}

export type GatewayStatus = 'closed' | 'connecting' | 'authed' | 'auth_failed';

export interface GatewayFrame {
  readonly type: string;
  readonly [field: string]: unknown;
}

export interface GatewaySocket {
  /** Frames whose `type` starts with `prefix`. */
  subscribeFrames(prefix: string, onFrame: (frame: GatewayFrame) => void): () => void;
  /** Called on every status change. */
  subscribeStatus(listener: (status: GatewayStatus) => void): () => void;
  status(): GatewayStatus;
  /** Sends only on an authed socket; false means the frame was not sent. */
  send(frame: GatewayFrame): boolean;
  /** Drop the socket and reconnect at once: nothing sent on the old one is answered on the new one. */
  restart(): void;
  start(): void;
  stop(): void;
}

export interface GatewayEnv {
  readonly url?: string;
  readonly createSocket?: (url: string) => RelaySocket;
  /** The proxy-signed JWT news-gateway accepts in `rpc.auth`; null when signed out. */
  readonly getToken: () => string | null;
  readonly now?: () => number;
}

export const RECONNECT_BASE_MS = 1_000;
export const RECONNECT_MAX_MS = 30_000;
/** Signed out: look for a token this often, so `login` brings the socket up. */
const SIGNED_OUT_RETRY_MS = 15_000;
/** `rpc.ping` cadence (news-gateway "Critical settings revisions": clients heartbeat every 10 s). */
export const PING_INTERVAL_MS = 10_000;
/** No inbound frame for this long: the socket is dead even if the OS has not noticed. */
export const SILENCE_TIMEOUT_MS = 30_000;

const unref = <T>(timer: T): T => {
  (timer as { unref?: () => void }).unref?.();
  return timer;
};

export const createGatewaySocket = (env: GatewayEnv): GatewaySocket => {
  const now = env.now ?? Date.now;
  const frameListeners = new Map<string, Set<(frame: GatewayFrame) => void>>();
  const statusListeners = new Set<(status: GatewayStatus) => void>();
  let status: GatewayStatus = 'closed';
  let socket: RelaySocket | undefined;
  let generation = 0;
  let running = false;
  let reconnectMs = RECONNECT_BASE_MS;
  let reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  let pingTimer: ReturnType<typeof setTimeout> | undefined;
  let lastInboundAt = 0;
  let rejectedToken: string | null = null;

  const setStatus = (next: GatewayStatus) => {
    if (next === status) return;
    status = next;
    for (const listener of [...statusListeners]) {
      try {
        listener(next);
      } catch (error) {
        console.error(`[autoStopGateway] status listener threw: ${(error as Error)?.message ?? String(error)}`);
      }
    }
  };

  const dropSocket = () => {
    generation += 1;
    clearTimeout(reconnectTimer);
    clearTimeout(pingTimer);
    reconnectTimer = undefined;
    pingTimer = undefined;
    const old = socket;
    socket = undefined;
    if (!old) return;
    old.onopen = old.onmessage = old.onclose = old.onerror = null;
    try {
      old.close();
    } catch {
      // already closed
    }
  };

  const scheduleReconnect = (fixed?: number) => {
    if (!running) return;
    clearTimeout(reconnectTimer);
    const delay = fixed ?? reconnectMs;
    if (fixed === undefined) reconnectMs = Math.min(reconnectMs * 2, RECONNECT_MAX_MS);
    reconnectTimer = unref(
      setTimeout(() => {
        reconnectTimer = undefined;
        connect();
      }, delay),
    );
  };

  const fail = (next: GatewayStatus, retryMs?: number) => {
    dropSocket();
    setStatus(next);
    scheduleReconnect(retryMs);
  };

  const schedulePing = (mine: number) => {
    clearTimeout(pingTimer);
    pingTimer = unref(
      setTimeout(() => {
        if (mine !== generation) return;
        if (now() - lastInboundAt >= SILENCE_TIMEOUT_MS) return fail('closed');
        try {
          socket?.send(JSON.stringify({ type: 'rpc.ping' }));
        } catch {
          return fail('closed');
        }
        schedulePing(mine);
      }, PING_INTERVAL_MS),
    );
  };

  const deliver = (frame: GatewayFrame) => {
    for (const [prefix, listeners] of frameListeners) {
      if (!frame.type.startsWith(prefix)) continue;
      for (const listener of [...listeners]) {
        try {
          listener(frame);
        } catch (error) {
          console.error(`[autoStopGateway] ${prefix} listener threw: ${(error as Error)?.message ?? String(error)}`);
        }
      }
    }
  };

  function connect() {
    if (!running || socket) return;
    dropSocket();
    const mine = generation;
    let token: string | null;
    try {
      token = env.getToken();
    } catch {
      token = null;
    }
    // a refused token is never retried; `login` writes a new one
    if (!token || token === rejectedToken) return fail(token ? 'auth_failed' : 'closed', SIGNED_OUT_RETRY_MS);
    setStatus('connecting');
    let created: RelaySocket;
    try {
      created = (env.createSocket ?? ((url: string) => new WebSocket(url) as unknown as RelaySocket))(
        env.url ?? DEFAULT_NEWS_WS_URL,
      );
    } catch {
      return fail('closed');
    }
    socket = created;
    lastInboundAt = now();
    created.onopen = () => {
      if (mine !== generation) return;
      created.send(JSON.stringify({ type: 'rpc.auth', token, source: 'cli' }));
      schedulePing(mine);
    };
    created.onmessage = (event) => {
      if (mine !== generation) return;
      lastInboundAt = now();
      let frame: unknown;
      try {
        frame = JSON.parse(String(event.data));
      } catch {
        return;
      }
      if (!frame || typeof frame !== 'object' || typeof (frame as { type?: unknown }).type !== 'string') return;
      const typed = frame as GatewayFrame;
      if (typed.type === 'rpc.auth') {
        if (typed.status === 'success') {
          reconnectMs = RECONNECT_BASE_MS;
          setStatus('authed');
        } else {
          rejectedToken = token;
          fail('auth_failed', SIGNED_OUT_RETRY_MS);
        }
        return;
      }
      deliver(typed);
    };
    created.onerror = () => {
      if (mine === generation) fail('closed');
    };
    created.onclose = () => {
      if (mine === generation) fail('closed');
    };
  }

  return {
    subscribeFrames: (prefix, onFrame) => {
      const listeners = frameListeners.get(prefix) ?? new Set();
      listeners.add(onFrame);
      frameListeners.set(prefix, listeners);
      return () => {
        listeners.delete(onFrame);
        if (listeners.size === 0 && frameListeners.get(prefix) === listeners) frameListeners.delete(prefix);
      };
    },
    subscribeStatus: (listener) => {
      statusListeners.add(listener);
      return () => statusListeners.delete(listener);
    },
    status: () => status,
    send: (frame) => {
      if (status !== 'authed' || !socket) return false;
      try {
        socket.send(JSON.stringify(frame));
        return true;
      } catch {
        return false;
      }
    },
    restart: () => {
      if (running) fail('closed', 0);
    },
    start: () => {
      if (running) return;
      running = true;
      reconnectMs = RECONNECT_BASE_MS;
      connect();
    },
    stop: () => {
      running = false;
      dropSocket();
      reconnectMs = RECONNECT_BASE_MS;
      setStatus('closed');
    },
  };
};
