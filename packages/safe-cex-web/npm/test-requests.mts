// Runs the packed client, with its released engine, against recorded answers and checks the order
// requests it really sends. Nothing leaves this process:
//   node --import tsx test-requests.mts
import type { Market } from '@tealstreet/safe-cex/src/types';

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
const VENUE = 'https://api.hyperliquid.xyz';
const DEFAULT_BUILDER = { b: TEALSTREET_BUILDER_ADDRESS_MAINNET.toLowerCase(), f: DEFAULT_BUILDER_FEE_TENTHS_BPS };
const OTHER_BUILDER = `0x${'2'.repeat(40)}`;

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

const hosts = new Set<string>();
const actions: any[] = [];

/** The venue's answers: it accepts every order, and its clock is this machine's. */
function answer(url: URL, body: any): unknown {
  if (url.pathname === '/exchange') {
    actions.push(body.action);
    const statuses = body.action.orders?.map((_: unknown, index: number) => ({ resting: { oid: 100 + index } }));
    return { status: 'ok', response: { type: body.action.type, data: { statuses } } };
  }
  if (body.type === 'exchangeStatus') return { time: Date.now(), specialStatuses: null };
  if (body.type === 'maxBuilderFee') return DEFAULT_BUILDER.f;
  if (body.type === 'metaAndAssetCtxs') return [{ universe: [UNIVERSE], marginTables: [] }, [CONTEXT]];
  if (body.type === 'perpDexs') return [null];
  return [];
}

const page = globalThis as any;
page.window = page;
page.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
  const request = input instanceof Request ? input : undefined;
  const url = new URL(request?.url ?? String(input));
  if (url.protocol === 'file:')
    return new Response(readFileSync(fileURLToPath(url)), { headers: { 'Content-Type': 'application/wasm' } });
  hosts.add(url.origin);
  assert.equal(url.origin, VENUE, `the page asked ${url.origin}`);
  const body = JSON.parse(request ? await request.text() : String(init?.body));
  return Response.json(answer(url, body));
};
page.XMLHttpRequest = class {
  open(_: string, url: string) {
    hosts.add(new URL(url).origin);
    throw new Error(`unexpected request to ${url}`);
  }
};

/** The hosted server: one snapshot with the market for each account. */
page.WebSocket = class extends EventTarget {
  static readonly CLOSING = 2;
  readonly OPEN = 1;
  readyState = 0;
  constructor(readonly url: string) {
    super();
    assert.equal(new URL(url).host, 'server.test');
    setTimeout(() => {
      this.readyState = 1;
      this.dispatchEvent(new Event('open'));
    });
  }
  send(raw: string) {
    const { t, d } = JSON.parse(raw);
    if (t !== 'init') return;
    assert.equal(d.hyperliquidBuilder, undefined, 'the page sent the server another builder');
    const markets: Market[] = [
      { ...createMockMarket(), id: 'BTC', symbol: 'BTC-PERP', info: { hyperliquidId: 0 } } as Market,
    ];
    const data = Buffer.from(consumerFrame({ markets })).toString('base64');
    const { accountName, instanceId } = d;
    const frame = { t: 'msg', d: { op: 'frame', accountName, instanceId, seq: 1, snapshot: true, data } };
    setTimeout(() => this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(frame) })));
  }
  close() {
    this.readyState = 3;
  }
};

const { createCosignedClient } = await import(pathToFileURL(path.join(PACKAGE, 'index.js')).href);
const { hyperliquid } = await import(pathToFileURL(path.join(PACKAGE, 'hyperliquid.js')).href);
const client = createCosignedClient({
  url: 'wss://server.test/account',
  getToken: () => 'token',
  venues: [hyperliquid],
});

async function placed(accountName: string, choice: object) {
  const agent = ethers.Wallet.createRandom();
  const options = { key: agent.address, secret: agent.privateKey, applicationId: ethers.Wallet.createRandom().address };
  const { exchange, ready } = await client.addAccount({
    accountName,
    exchangeName: 'hyperliquid',
    options: { ...options, ...choice },
  });
  await ready;
  actions.length = 0;
  const order = { symbol: 'BTC-PERP', side: 'buy', type: 'limit', amount: 0.01, price: 50_000, reduceOnly: false };
  await exchange.placeOrder(order);
  assert.equal(actions.length, 1);
  assert.equal(actions[0].type, 'order');
  return actions[0];
}

const timer = setTimeout(() => {
  console.error('Timed out');
  process.exit(1);
}, 45_000);
for (const [exchangeName, why] of [
  ['hyperliquidspot', /enableSpotMarkets: true/],
  ['bybit', /does not offer bybit/],
] as const) {
  const refused = client.addAccount({ accountName: 'Other', exchangeName, options: { key: '', secret: '' } });
  await assert.rejects(refused, { message: why, outcome: 'notSent' });
}
const plain = await placed('Plain', {});
assert.deepEqual(plain.builder, DEFAULT_BUILDER);
assert.equal(plain.orders[0].b, true);
for (const [name, choice] of Object.entries({
  exempt: { builderFeeExempt: true },
  builder: { hyperliquidBuilder: { address: OTHER_BUILDER, feeTenthsBps: 1 } },
}))
  assert.deepEqual((await placed(name, choice)).builder, DEFAULT_BUILDER, `${name} changed the builder`);
assert.deepEqual([...hosts], [VENUE]);
clearTimeout(timer);
client.close();
console.log('Every order carries the default builder and fee, and only Hyperliquid was asked for anything');
process.exit(0);
