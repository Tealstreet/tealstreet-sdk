/**
 * Sends a Flowstack session's orders to Hyperliquid through Tealstreet's trade tunnel, which checks
 * them. The engine routes a request before it is written, so edits and cancels take it too; `/info`
 * reads go direct. An unreachable tunnel fails the request unsent: nothing falls back to direct.
 */
import type { HOWConnectionState } from '@tealstreet/safe-cex/src/httpOverWebsocket/axiosHttpOverWebsocketAdapter';
import type { TransportProvider } from '@tealstreet/safe-cex/src/transport/types';

import { withProxyTokenProvider } from '@tealstreet/safe-cex/src/accessToken';
import { createAxiosHttpOverWebsocketAdapter } from '@tealstreet/safe-cex/src/httpOverWebsocket/axiosHttpOverWebsocketAdapter';
import { getTransport } from '@tealstreet/safe-cex/src/transport/registry';

import { REFUSED_PAUSE_MS, TokenRefusedError } from './accessTokens';

type Tunnel = ReturnType<typeof createAxiosHttpOverWebsocketAdapter>;
type RequestConfig = Parameters<Tunnel['prepare']>[0];

const SIGN_IN_RETRY_MS = 10_000;
/** Short, because the tunnel asks for a new token only 30 s before the old one ends. */
const RENEWAL_RETRY_MS = 5_000;

export function createOrderRoute(
  getHostToken: () => string | Promise<string>,
  isFlowstack: () => boolean,
  onOpen: (open: boolean) => void,
) {
  /** Not known until a first attempt ends: a page must not read a connection still opening as blocked. */
  let open: boolean | undefined;
  let ended = false;
  let warming = false;
  let state: HOWConnectionState = 'closed';
  let retry: ReturnType<typeof setTimeout> | undefined;
  let renewalRetryAt = 0;
  const getToken = async (): Promise<string> => {
    try {
      return await getHostToken();
    } catch (error) {
      if (error instanceof TokenRefusedError) renewalRetryAt = performance.now() + REFUSED_PAUSE_MS;
      throw error;
    }
  };
  const setOpen = (now: boolean): void => {
    if (ended || now === open) return;
    open = now;
    onOpen(now);
  };
  const onState = (now: HOWConnectionState): void => {
    state = now;
    if (state !== 'open') setOpen(state === 'ready');
    else {
      if (open) setOpen(false);
      // Only a request signs in, so a connection that came back would stay unusable until the next order.
      warmUp();
    }
  };
  // Its own socket, shared by the client's accounts: the token belongs to this client alone.
  const tunnel = createAxiosHttpOverWebsocketAdapter({ region: 'JA', WebSocket: globalThis.WebSocket, onState });
  // The tunnel reads the token at each sign-in and renewal, so it always asks for a current one.
  const asClient =
    <T>(send: (config: RequestConfig) => T) =>
    (config: RequestConfig): T =>
      withProxyTokenProvider(getToken, () => send(config));
  const prepare = asClient(tunnel.prepare);
  const adapter = Object.assign(asClient(tunnel), {
    prepare,
    prepareLegacy: asClient(tunnel.prepareLegacy),
    tunnelLatency: tunnel.tunnelLatency,
    connectionDiagnostic: tunnel.connectionDiagnostic,
    hiddenTimerLateness: tunnel.hiddenTimerLateness,
    carries: ({ url }: { url: string }) => isFlowstack() && new URL(url).pathname !== '/info',
  });
  const base = getTransport({});
  const transport: TransportProvider = {
    ...base,
    name: `${base.name}+orders`,
    restAdapter: (context) => base.restAdapter(context) ?? adapter,
    wsRouting: (exchange, options) => ({ ...base.wsRouting(exchange, options), howEgress: 'jp' }),
  };
  /** Connects and signs in ahead of the next order. If that fails, the order itself says so. */
  function warmUp(): void {
    if (ended || warming || !isFlowstack()) return;
    warming = true;
    const request = { method: 'POST', url: 'https://api.hyperliquid.xyz/exchange', headers: {} };
    prepare(request as RequestConfig).then(
      (prepared) => {
        warming = false;
        prepared.cancel();
      },
      () => {
        warming = false;
        if (open === undefined) setOpen(false);
        // Open but not signed in, e.g. no token could be fetched. A refused token is not sent again
        // here, and a closed connection signs in when it opens.
        clearTimeout(retry);
        if (state === 'open' && !ended) retry = setTimeout(warmUp, SIGN_IN_RETRY_MS);
      },
    );
  }
  return {
    transport,
    warmUp,
    get open() {
      return open;
    },
    /** The client is closing: says so once, and nothing after. Orders already sent still finish. */
    end(): void {
      if (open) setOpen(false);
      ended = true;
      clearTimeout(retry);
    },
    /** For a page that slept: the open socket may be dead. An order still waiting for its answer ends unknown. */
    reconnect: tunnel.reconnect,
    /** Call when the exchange server has accepted a new token. */
    renew: (): void => tunnel.renew(true),
    /**
     * Call often. The tunnel asks for a new token only once, and there may have been none to give it then.
     * This tries again on its own, because the server connection may be down or already renewed.
     */
    retryRenewal(): void {
      const now = performance.now();
      if (ended || now < renewalRetryAt) return;
      renewalRetryAt = now + RENEWAL_RETRY_MS;
      tunnel.renew(false);
    },
    dispose: tunnel.dispose,
  };
}
