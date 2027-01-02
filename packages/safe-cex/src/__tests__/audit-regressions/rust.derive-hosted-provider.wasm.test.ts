// Derive signing through the remote signer: a keyless engine asks the device holding
// the session key, which rebuilds every digest from the statement it is sent.
import type { Signer } from '@tealstreet/safe-cex-wasm/host';
import type { ExchangeOptions, RemoteSignerRequest } from '../../types';

import { afterEach, expect, it, vi } from 'vitest';

import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { createRemoteSignerProvider, remoteSignerAlgorithms } from '../../exchanges/rust/remoteSignerProvider';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { prepareRecordedHttp } from '../support/managedHttp';

const now = 1_796_221_963_877;
const WALLET = '0x1111111111111111111111111111111111111111';
// The public disposable signing-vector key; it controls no account.
const KEY = `0x${'ab'.repeat(32)}`;
const SESSION = '0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6';
const identity = { credential: 'origin/credential', signing: 'origin/signing', publicCredential: SESSION };
const MARKET =
  '{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.01","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}';
const PLACED =
  '{"result":{"order":{"order_id":"o-7","subaccount_id":9,"instrument_name":"ETH-PERP","direction":"buy","order_type":"limit","order_status":"open","time_in_force":"gtc","amount":"0.5","filled_amount":"0","limit_price":"2900.5","label":"caller-7","trigger_price":null,"trigger_type":null,"last_update_timestamp":1796221963877},"trades":[]}}';
const live: Array<{ dispose(): void }> = [];
afterEach(() => {
  live.splice(0).forEach((owner) => owner.dispose());
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport();
});

/** The browser holding the session key, answering ws-auth requests on its own clock. */
function device() {
  setWasmEngineLoader(loadNodeEngine);
  const io = vi.fn(() => {
    throw new Error('No network on the signing device');
  });
  setRustEngineTransport(() => ({
    now: () => now,
    prepareHttp: prepareRecordedHttp,
    request: io,
    connect: io,
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
  }));
  const exchange = new RustEngineExchange(
    'derive',
    { key: SESSION, secret: KEY, applicationId: WALLET, subaccount: '9' } as ExchangeOptions,
    new FrameStore(),
  );
  live.push(exchange);
  return { exchange, io };
}

function remote() {
  const browser = device();
  const sign = vi.fn((request: RemoteSignerRequest) => browser.exchange.signWsAuth(request));
  const provider = createRemoteSignerProvider({
    exchangeName: 'derive',
    identities: { primary: identity },
    remoteSigner: { sign, isAvailable: () => true, onAvailabilityChange: () => () => {} },
  });
  return { browser, sign, provider };
}

/** Answers as the provider would, with the statement hash's first byte flipped on
 * the work `tamper` selects: a signer that hashed some other statement. */
const otherStatement =
  (provider: Signer, tamper: (operations: number) => boolean): Signer =>
  async (request, context) => {
    const result = await provider(request, context);
    if (request.operations[0]?.kind !== 'sha256' || !tamper(request.operations.length)) return result;
    const [hash, ...rest] = result.values;
    return { ...result, values: [[hash[0] ^ 1, ...hash.slice(1)], ...rest] };
  };

type Packet = { method: string; url: string; headers: Record<string, string>; body?: string };

/** One Derive account, locally keyed or keyless behind `signer`, through startup and a limit order. */
async function run(signer?: Signer) {
  const { EngineHost } = await import('@tealstreet/safe-cex-wasm/host');
  const { WasmEngine } = await loadNodeEngine();
  const engine = new WasmEngine(
    'derive',
    JSON.stringify({
      ...(signer
        ? { signing: { primary: { credential: identity.credential, signing: identity.signing } }, remoteSigning: true }
        : { secret: KEY }),
      key: SESSION,
      applicationId: WALLET,
      subaccount: '9',
    }),
  );
  const packets: Packet[] = [];
  const sent: string[] = [];
  const host = new EngineHost(
    engine,
    {
      now: () => now,
      prepareHttp: prepareRecordedHttp,
      request: async ({ method, url, headers, body }) => {
        packets.push({ method, url, headers, body });
        const data = url.endsWith('/public/get_all_instruments')
          ? `{"result":{"instruments":[${MARKET}],"pagination":{"count":1,"num_pages":1}}}`
          : url.endsWith('/public/get_tickers')
            ? '{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"2999","a":"3001","M":"3000","I":"3000","f":"0.0000125","minp":"2940.004","maxp":"3059.996","stats":{"p":"0.01"}}}}}'
            : url.endsWith('/private/get_subaccount')
              ? '{"result":{"subaccount_id":9,"subaccount_value":"10000","initial_margin":"8000","positions":[],"open_orders":[]}}'
              : url.endsWith('/private/get_trigger_orders')
                ? '{"result":{"subaccount_id":9,"orders":[]}}'
                : url.endsWith('/private/order')
                  ? PLACED
                  : '{"result":[]}';
        return { status: 200, headers: '', body: new TextEncoder().encode(data) };
      },
      connect: (url, handlers) => {
        queueMicrotask(() => handlers.onOpen());
        return {
          send: (text) => {
            if (handlers.channel === 'private') sent.push(text);
            if (text.includes('"public/login"'))
              queueMicrotask(() => handlers.onMessage('{"id":"login","result":[9]}'));
          },
          close: () => {},
        };
      },
      setTimeout: () => 0,
      clearTimeout: () => {},
    },
    {},
    {
      ownsEngine: true,
      entropy: (count) => new Uint8Array(count).fill(7),
      signingEntropy: (count) => new Uint8Array(count).fill(7),
      ...(signer ? { signer, signerAlgorithms: remoteSignerAlgorithms('derive') } : {}),
    },
  );
  live.push(host);
  if (signer) await host.prepareAddressSetup();
  host.start();
  return { host, packets, sent };
}

const started = async ({ packets }: Awaited<ReturnType<typeof run>>) =>
  vi.waitFor(() => expect(packets.some(({ url }) => url.endsWith('/private/get_trigger_orders'))).toBe(true));

const place = (host: Awaited<ReturnType<typeof run>>['host']) =>
  host.command({
    op: 'placeOrders',
    orders: [{ symbol: 'ETHUSDC', type: 'limit', side: 'buy', amount: 0.5, price: 2900.5, clientOrderId: 'caller-7' }],
  });

it('a keyless account signs its login and orders through the device, as local custody does', async () => {
  const runs: Array<{ startup: Packet[]; sent: string[]; order: Packet }> = [];
  const { browser, sign, provider } = remote();
  for (const signer of [undefined, provider]) {
    const account = await run(signer);
    await started(account);
    await vi.waitFor(() => expect(account.sent.some((text) => text.includes('"public/login"'))).toBe(true));
    const startup = account.packets.slice();
    await expect(place(account.host)).resolves.toEqual(['o-7']);
    const order = account.packets.find(({ url }) => url.endsWith('/private/order'));
    if (!order) throw new Error('no order request');
    runs.push({ startup, sent: account.sent.slice(), order });
  }
  // Startup reads and the socket login are the same bytes.
  expect(runs[1].startup).toEqual(runs[0].startup);
  expect(runs[1].sent).toEqual(runs[0].sent);
  // The order differs only in its nonce, so in the signature over it.
  const [local, hosted] = runs.map(({ order }) => ({ ...order, body: JSON.parse(order.body ?? '{}') }));
  const { nonce, signature, ...rest } = hosted.body;
  expect({ ...hosted, body: rest }).toEqual({
    ...local,
    body: { ...local.body, nonce: undefined, signature: undefined },
  } as never);
  expect(hosted.headers['X-DeriveWallet']).toBe(WALLET);
  expect(rest).toMatchObject({ subaccount_id: 9, label: 'caller-7' });
  expect(rest.signer.toLowerCase()).toBe(SESSION);
  // That signature is the device's own over the statement it was sent for this order.
  const statement = sign.mock.calls
    .map(([request]) => request.wsAuth)
    .findLast((auth) => auth?.outputFormat === 'derive-order');
  expect(JSON.parse(statement?.toSign ?? '{}')).toMatchObject({ kind: 'derive-order/1', owner: WALLET });
  // The nonce is past 2^53, so it is compared as its text.
  expect(statement?.toSign).toContain(`"nonce":${nonce},`);
  const again = await browser.exchange.signWsAuth({
    id: 'again',
    type: 'ws-auth',
    exchangeName: 'derive',
    wsAuth: statement!,
  });
  expect(again.wsAuthSignature?.slice(42, 42 + 130)).toBe(signature.slice(2, 132));
  const formats = sign.mock.calls.map(([request]) => request.wsAuth?.outputFormat);
  expect(formats[0]).toBe('derive-address');
  expect(formats).toContain('derive-login');
  expect(sign.mock.calls.every(([request]) => request.exchangeName === 'derive')).toBe(true);
  expect(JSON.stringify(sign.mock.calls)).not.toContain(KEY.slice(2));
  expect(JSON.stringify(sign.mock.calls)).not.toContain('origin/');
});

it('a login answered over another statement sends no signed read', async () => {
  const { sign, provider } = remote();
  const account = await run(otherStatement(provider, (operations) => operations === 3));
  await vi.waitFor(() =>
    expect(sign).toHaveBeenCalledWith(
      expect.objectContaining({ wsAuth: expect.objectContaining({ outputFormat: 'derive-login' }) }),
    ),
  );
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(account.packets.some(({ url }) => url.endsWith('/public/get_all_instruments'))).toBe(true);
  expect(account.packets.filter(({ url }) => url.includes('/private/'))).toEqual([]);
  expect(account.sent.some((text) => text.includes('"public/login"'))).toBe(false);
});

it('an order answered over another statement is refused before it is sent', async () => {
  const { sign, provider } = remote();
  const account = await run(otherStatement(provider, (operations) => operations === 4));
  await started(account);
  const failure = await place(account.host).catch((error: unknown) => error);
  expect(failure).toMatchObject({ outcome: 'notSent' });
  expect(sign).toHaveBeenLastCalledWith(
    expect.objectContaining({ wsAuth: expect.objectContaining({ outputFormat: 'derive-order' }) }),
  );
  expect(account.packets.filter(({ url }) => url.endsWith('/private/order'))).toEqual([]);
});

it('the device refuses statements it could not have produced', async () => {
  const { exchange, io } = device();
  const login = JSON.stringify({ kind: 'derive-login/1', owner: WALLET, timestamp: now });
  for (const [toSign, outputFormat] of [
    [login.replace(WALLET, '0x2222222222222222222222222222222222222222'), 'derive-login'],
    [login.replace(`${now}`, `${now - 120_000}`), 'derive-login'],
    [login.replace('}', ',"timestamp":1}'), 'derive-login'],
    [login, 'derive-order'],
    [`0x${'cd'.repeat(32)}`, 'derive-login'],
    ['0x2222222222222222222222222222222222222222', 'derive-address'],
  ] as const) {
    const result = await exchange.signWsAuth({
      id: 'refused',
      type: 'ws-auth',
      exchangeName: 'derive',
      wsAuth: { toSign, outputFormat },
    });
    expect(result.wsAuthSignature, `${outputFormat} ${toSign}`).toBeUndefined();
    expect(result.error).toBeTruthy();
  }
  const signed = await exchange.signWsAuth({
    id: 'ok',
    type: 'ws-auth',
    exchangeName: 'derive',
    wsAuth: { toSign: login, outputFormat: 'derive-login' },
  });
  expect(signed.wsAuthSignature).toMatch(new RegExp(`^${SESSION}[0-9a-f]{130}$`, 'i'));
  expect(io).not.toHaveBeenCalled();
});
