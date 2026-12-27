/**
 * Sends a Flowstack session's orders to Hyperliquid through Tealstreet's trade tunnel, which checks
 * them. The engine routes a request before it is written, so edits and cancels take it too; `/info`
 * reads go direct. An unreachable tunnel fails the request unsent: nothing falls back to direct.
 */
import type { TransportProvider } from '@tealstreet/safe-cex/src/transport/types';

import { withProxyTokenProvider } from '@tealstreet/safe-cex/src/accessToken';
import { createAxiosHttpOverWebsocketAdapter } from '@tealstreet/safe-cex/src/httpOverWebsocket/axiosHttpOverWebsocketAdapter';
import { getTransport } from '@tealstreet/safe-cex/src/transport/registry';

type Tunnel = ReturnType<typeof createAxiosHttpOverWebsocketAdapter>;
type RequestConfig = Parameters<Tunnel['prepare']>[0];

export function createOrderRoute(getToken: () => string | Promise<string>, isFlowstack: () => boolean) {
  // Its own socket, shared by the client's accounts: the token belongs to this client alone.
  const tunnel = createAxiosHttpOverWebsocketAdapter({ region: 'JA', WebSocket: globalThis.WebSocket });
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
  return {
    transport,
    /** Connects and signs in ahead of the first order. If that fails, the order itself says so. */
    warmUp(): void {
      if (!isFlowstack()) return;
      const request = { method: 'POST', url: 'https://api.hyperliquid.xyz/exchange', headers: {} };
      prepare(request as RequestConfig).then(
        (prepared) => prepared.cancel(),
        () => undefined,
      );
    },
    /** For a page that slept: the open socket may be dead. An order still waiting for its answer ends unknown. */
    reconnect: tunnel.reconnect,
    dispose: tunnel.dispose,
  };
}
