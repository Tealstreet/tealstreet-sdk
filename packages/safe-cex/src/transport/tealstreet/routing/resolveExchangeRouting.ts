import type { ExchangeName } from '../../../types';
import type { ResolvedRouting, ResolvedWs } from '../../types';
import type { RestPool, WsStrategy } from './types';

import { buildRelayUrl } from '@tealstreet/http-over-websocket/src/tunnelEndpoints';
import { getPrivateProxyHost } from '../transportResolution';
import { getRoutingTable } from './routingTable';

// The single reader of the routing table. Given an exchange and the resolved
// transport options, returns the complete network packet path. This is what the
// golden master snapshots and what (in later epics) every consumer calls instead
// of hardcoding its own host. Pure and side-effect-free.

export interface RoutingOptions {
  tealstreetProxy?: boolean;
  proxyRegion?: string;
  bybitSiteId?: 'BRA_BTL';
  // lighter's WS proxy is gated by this separate flag, NOT tealstreetProxy.
  tealstreetWsRoute?: boolean;
  testnet?: boolean;
  applicationId?: string;
  tealstreetTunnel?: boolean;
}

// Reproduces getPrivateProxy: grvt's 'tiny' pool always wins; otherwise
// proxyRegion 'JA' forces the jp pool (the forceJa branch), else the declared pool.
const resolveRestPool = (declared: RestPool, proxyRegion?: string): RestPool =>
  declared === 'tiny' ? 'tiny' : proxyRegion === 'JA' ? 'jp' : declared;

const resolveWs = (strategy: WsStrategy | undefined, o: RoutingOptions, egress: 'jp' | 'sg'): ResolvedWs => {
  if (!strategy) return { tunnelled: false };
  const resolved = resolveWsKind(strategy, o);
  // Declared fallback candidates ride along only on a DIRECT resolution (see WsStrategy),
  // except a relay the strategy explicitly offers to tunnelled sockets too.
  if (resolved.tunnelled) {
    // Declared direct URLs bypass this channel's route whichever way it resolves.
    const tunnelled = strategy.directUrls ? { ...resolved, directUrls: strategy.directUrls } : resolved;
    return strategy.relayWhenTunnelled && strategy.relayUpstream
      ? { ...tunnelled, relay: buildRelayUrl(egress, strategy.relayUpstream) }
      : tunnelled;
  }
  const out = { ...resolved };
  if (strategy.initialSilentConnects !== undefined) out.initialSilentConnects = strategy.initialSilentConnects;
  if (strategy.ignoredMessages) out.ignoredMessages = strategy.ignoredMessages;
  if (strategy.directUrls) out.directUrls = strategy.directUrls;
  // These passthroughs and relays reach only the mainnet venue, while testnet dials its
  // own host: walking to one would stream production data, so testnet keeps retrying.
  if (o.testnet && strategy.mainnetOnly) {
    delete out.fallback;
    return out;
  }
  if (strategy.fallback && !out.fallback) out.fallback = strategy.fallback;
  if (strategy.relayUpstream) out.relay = buildRelayUrl(egress, strategy.relayUpstream);
  return out;
};

const resolveWsKind = (strategy: WsStrategy, o: RoutingOptions): ResolvedWs => {
  switch (strategy.kind) {
    case 'direct':
      return { tunnelled: false };
    case 'alwaysProxy':
      return { tunnelled: true, host: strategy.host };
    case 'proxyConditional':
      return o.tealstreetProxy ? { tunnelled: true, host: strategy.host } : { tunnelled: false };
    case 'mainnetProxyConditional':
      return o.tealstreetProxy && !o.testnet ? { tunnelled: true, host: strategy.host } : { tunnelled: false };
    case 'regionConditional':
      return o.tealstreetProxy
        ? { tunnelled: true, host: o.proxyRegion === 'JA' ? strategy.ja : strategy.other }
        : { tunnelled: false };
    case 'bybitBrazilConditional':
      return o.bybitSiteId === 'BRA_BTL' ? { tunnelled: true, host: strategy.host } : { tunnelled: false };
    case 'fallbackOnly':
      // Direct primary; the channel's runtime machine may switch to `fallback`.
      return { tunnelled: false, fallback: strategy.fallback };
    case 'wsRouteCandidates':
      return o.tealstreetWsRoute
        ? { tunnelled: true, host: strategy.proxy, ...(strategy.readonly ? { readonly: strategy.readonly } : {}) }
        : { tunnelled: false, ...(strategy.readonly ? { readonly: strategy.readonly } : {}) };
  }
};

export const resolveExchangeRouting = (exchange: ExchangeName, o: RoutingOptions = {}): ResolvedRouting => {
  const spec = getRoutingTable()[exchange];
  const howEgress = spec.howEgress === 'regionConditional' ? (o.proxyRegion === 'JA' ? 'jp' : 'sg') : spec.howEgress;
  // WOO checks the bound IP on login, including accounts whose REST uses HOW.
  const wsOptions = exchange === 'woo' && o.tealstreetTunnel ? { ...o, tealstreetProxy: true } : o;
  const wsPrivate = resolveWs(spec.ws?.private, wsOptions, howEgress);
  if (exchange === 'woo' && wsPrivate.host) {
    const relay = new URL(wsPrivate.host);
    const upstream = relay.searchParams.get('ts-relay');
    if (!upstream) throw new Error('WOO private relay upstream is missing');
    relay.searchParams.set('ts-relay', `${upstream}${o.applicationId ?? 'undefined'}`);
    wsPrivate.host = relay.toString();
  }
  return {
    restProxyHost: o.tealstreetProxy ? getPrivateProxyHost(resolveRestPool(spec.restPool, o.proxyRegion)) : '',
    howEgress,
    wsPublic: resolveWs(spec.ws?.public, o, howEgress),
    wsPrivate,
    wsBusiness: resolveWs(spec.ws?.business, o, howEgress),
    ...(spec.ws?.privateUta ? { wsPrivateUta: resolveWs(spec.ws.privateUta, o, howEgress) } : {}),
  };
};
