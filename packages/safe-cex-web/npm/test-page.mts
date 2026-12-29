// The packed client, with its released engine, in a page whose every connection is a stub that
// gives recorded answers. Nothing leaves this process.
import type { Market, Order, Position, Ticker } from '@tealstreet/safe-cex/src/types';

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { consumerFrame } from '@tealstreet/safe-cex/src/__tests__/cutover/consumerFrame';
import {
  DEFAULT_BUILDER_FEE_TENTHS_BPS,
  TEALSTREET_BUILDER_ADDRESS_MAINNET,
} from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.builderFee';
import { ethers } from 'ethers';

import { createMockMarket } from '../src/cosigned/testMarket.fixture';

const PACKAGE = path.join(path.dirname(fileURLToPath(import.meta.url)), 'dist/package');
export const VENUE = 'https://api.hyperliquid.xyz';
export const DEFAULT_BUILDER = {
  b: TEALSTREET_BUILDER_ADDRESS_MAINNET.toLowerCase(),
  f: DEFAULT_BUILDER_FEE_TENTHS_BPS,
};
const TUNNEL = 'fsjnpy143pbz-tyo.tealstreet.io';

// One row of Hyperliquid's `metaAndAssetCtxs`.
const UNIVERSE = { szDecimals: 5, name: 'BTC', maxLeverage: 40, marginTableId: 56 };
const CONTEXT = {
  ...{ funding: '0.0000125', openInterest: '30000.0', prevDayPx: '60000.0', dayNtlVlm: '1000000.0', premium: '0.0' },
  ...{
    oraclePx: '60000.0',
    markPx: '60000.0',
    midPx: '60000.5',
    impactPxs: ['60000.0', '60001.0'],
    dayBaseVlm: '16.0',
  },
};

const RESTING = {
  ...{ coin: 'BTC', oid: 100, side: 'B', limitPx: '50000.0', origSz: '0.01', sz: '0.01', timestamp: 1 },
  ...{ orderType: 'Limit', tif: 'Gtc', reduceOnly: false, isTrigger: false, isPositionTpsl: false },
  ...{ triggerPx: '0.0', triggerCondition: 'N/A', children: [], cloid: null },
};

/** Who the page asked for anything over HTTP, and the actions Hyperliquid was sent that way. */
export const hosts = new Set<string>();
export const actions: any[] = [];

/** Who approved each API wallet, by its lower-case address. */
export const approvals = new Map<string, string>();
/** What Hyperliquid answers when asked about an address, unless a test changes that. */
export const venue = {
  /** What its answer to an order waits for. */
  answers: undefined as Promise<void> | undefined,
  userRole(user: string): object {
    const owner = approvals.get(user.toLowerCase());
    return owner ? { role: 'agent', data: { user: owner } } : { role: 'missing' };
  },
};

/** The venue's answers: it accepts every order, and its clock is this machine's. */
function answer(url: URL, body: any): unknown {
  if (url.pathname === '/exchange') {
    actions.push(body.action);
    if (body.action.cancels) return { status: 'ok', response: { type: 'cancel', data: { statuses: ['success'] } } };
    const orders = body.action.orders ?? body.action.modifies;
    const statuses = orders?.map((_: unknown, index: number) => ({ resting: { oid: 100 + index } }));
    return { status: 'ok', response: { type: 'order', data: { statuses } } };
  }
  if (body.type === 'exchangeStatus') return { time: Date.now(), specialStatuses: null };
  if (body.type === 'userRole') return venue.userRole(body.user);
  if (body.type === 'maxBuilderFee') return DEFAULT_BUILDER.f;
  if (body.type === 'metaAndAssetCtxs') return [{ universe: [UNIVERSE], marginTables: [] }, [CONTEXT]];
  if (body.type === 'perpDexs') return [null];
  if (body.type === 'frontendOpenOrders') return [RESTING];
  if (body.type === 'orderStatus')
    return { status: 'order', order: { order: RESTING, status: 'open', statusTimestamp: 1 } };
  if (body.type === 'l2Book') {
    const level = (px: string) => [{ px, sz: '1.0', n: 1 }];
    return { coin: 'BTC', time: Date.now(), levels: [level('60000.0'), level('60001.0')] };
  }
  return [];
}

const page = globalThis as any;
page.window = page;
// Marks a browser: the tunnel client then tries both its ports and can declare an outage.
Object.assign(page, { self: page, WorkerGlobalScope: class {} });
page.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
  const request = input instanceof Request ? input : undefined;
  const url = new URL(request?.url ?? String(input));
  if (url.protocol === 'file:')
    return new Response(readFileSync(fileURLToPath(url)), { headers: { 'Content-Type': 'application/wasm' } });
  hosts.add(url.origin);
  assert.equal(url.origin, VENUE, `the page asked ${url.origin}`);
  const body = JSON.parse(request ? await request.text() : String(init?.body));
  const answered = answer(url, body);
  if (url.pathname === '/exchange') await venue.answers;
  return Response.json(answered);
};
page.XMLHttpRequest = class {
  open(_: string, url: string) {
    hosts.add(new URL(url).origin);
    throw new Error(`unexpected request to ${url}`);
  }
};

class Socket extends EventTarget {
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  readonly OPEN = 1;
  readyState = 0;
  constructor(readonly url: string) {
    super();
    setTimeout(() => {
      if (tunnel.unreachable && new URL(url).hostname === TUNNEL) {
        tunnel.failed.push(new URL(url).port);
        return this.close(1006);
      }
      const toTunnel = new URL(url).hostname === TUNNEL;
      this.readyState = 1;
      if (toTunnel) tunnel.open.add(this);
      this.dispatchEvent(new Event('open'));
      if (toTunnel) this.receive({ type: 'serverTime', serverTime: Date.now() });
    });
  }
  receive(message: object) {
    setTimeout(() => this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(message) })));
  }
  send(raw: string) {
    const message = JSON.parse(raw);
    if (new URL(this.url).hostname === TUNNEL) tunnel.take(this, message);
    else serve(this, message);
  }
  close(code = 1000) {
    if (this.readyState === 3) return;
    this.readyState = 3;
    tunnel.open.delete(this);
    setTimeout(() => this.dispatchEvent(Object.assign(new Event('close'), { code, reason: '', wasClean: true })));
  }
}

const market = { ...createMockMarket(), id: 'BTC', symbol: 'BTC-PERP', info: { hyperliquidId: 0 } } as Market;
export const restingOrder = {
  ...{ id: '100', symbol: 'BTC-PERP', side: 'buy', type: 'limit', status: 'open' },
  ...{ price: 50_000, amount: 0.01, filled: 0, remaining: 0.01, reduceOnly: false },
} as Order;
export const ticker = {
  ...{ id: 'BTC', symbol: 'BTC-PERP', bid: 60_000, ask: 60_001, last: 60_000, mark: 60_000, index: 60_000 },
  ...{ percentage: 0, fundingRate: 0, volume: 0, quoteVolume: 0, openInterest: 0 },
} as Ticker;

export const account = {
  orders: [restingOrder],
  positions: [] as Position[],
  balance: { used: 0, free: 1, total: 1, upnl: 0 },
};
const LOADED = { markets: true, tickers: true, balance: true, orders: true, positions: true, positionsComplete: true };

/** The hosted server: every account it was sent, and what it knows of each when asked for a snapshot. */
export const server = {
  loaded: LOADED as object,
  /** Everything the page sent, in order. */
  frames: [] as { socket: Socket; t: string; d: any }[],
  inits: [] as { socket: Socket; accountName: string; instanceId: string; seq: number }[],
  /** Sends the latest registration a frame that says how complete the account's data is. */
  frame(loaded: object, { snapshot = false, skip = 0 } = {}) {
    const to = this.inits.at(-1)!;
    to.seq += 1 + skip;
    const facts = { ...(snapshot && { markets: [market], tickers: [ticker] }), ...account, loaded };
    const symbols = [market.symbol];
    const data = Buffer.from(consumerFrame(facts as never, undefined, false, symbols)).toString('base64');
    const { accountName, instanceId, seq } = to;
    to.socket.receive({ t: 'msg', d: { op: 'frame', accountName, instanceId, seq, snapshot, data } });
  },
  /** False leaves an account waiting for its snapshot. */
  answers: true,
};

function serve(socket: Socket, { t, d }: any) {
  assert.equal(new URL(socket.url).host, 'server.test');
  server.frames.push({ socket, t, d });
  if (t === 'ping') socket.receive({ t: 'pong', d });
  if (t !== 'init') return;
  assert.equal(d.hyperliquidBuilder, undefined, 'the page sent the server another builder');
  server.inits.push({ socket, accountName: d.accountName, instanceId: d.instanceId, seq: 0 });
  if (server.answers) server.frame(server.loaded, { snapshot: true });
}

/** The trade tunnel: it accepts every token and passes orders on, unless a test changes that. */
export const tunnel = {
  unreachable: false,
  /** The ports of the dials that failed. */
  failed: [] as string[],
  /** The connections open now, including one that has sent nothing yet. */
  open: new Set<Socket>(),
  /** The connection that last sent something, which may have closed since. */
  socket: undefined as Socket | undefined,
  tokens: [] as string[],
  requests: [] as { url: string; action: any }[],
  /** What it does with a request once it has arrived. */
  handle: undefined as ((socket: Socket, nonce: string) => void) | undefined,
  take(socket: Socket, { type, token, nonce, arg }: any) {
    this.socket = socket;
    if (type === 'rpc.auth') {
      this.tokens.push(token);
      socket.receive({ type });
    }
    if (type !== 'rpc.http') return;
    const body = JSON.parse(arg.data);
    this.requests.push({ url: arg.url, action: body.action });
    if (this.handle) this.handle(socket, nonce);
    else {
      const reply = answer(new URL(arg.url), body);
      actions.pop();
      this.reply(socket, nonce, { status: 200, headers: {}, data_raw: JSON.stringify(reply) });
    }
  },
  reply: (socket: Socket, nonce: string, data: object) => socket.receive({ type: 'rpc.http', nonce, data }),
};
page.WebSocket = Socket;

const { createCosignedClient } = await import(pathToFileURL(path.join(PACKAGE, 'index.js')).href);
const { hyperliquid } = await import(pathToFileURL(path.join(PACKAGE, 'hyperliquid.js')).href);

export const openClient = (getToken: () => string, options = {}) =>
  createCosignedClient({ url: 'wss://server.test/account', getToken, venues: [hyperliquid], ...options });

/** The options of a made-up account, with an API wallet it has approved. */
export function approvedAccount() {
  const agent = ethers.Wallet.createRandom();
  const applicationId = ethers.Wallet.createRandom().address;
  approvals.set(agent.address.toLowerCase(), applicationId.toLowerCase());
  return { key: agent.address, secret: agent.privateKey, applicationId };
}

/** Adds an account and waits until it can trade. */
export async function trader(client: ReturnType<typeof openClient>, accountName: string, choice: object = {}) {
  const { exchange, ready } = await client.addAccount({
    accountName,
    exchangeName: 'hyperliquid',
    options: { ...approvedAccount(), ...choice },
  });
  await ready;
  return exchange;
}

export const limitBuy = { symbol: 'BTC-PERP', side: 'buy', type: 'limit', amount: 0.01, price: 50_000 };
