import type { Transport } from '@tealstreet/safe-cex-wasm/host';
import type { ExchangeName, ExchangeOptions } from '../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { directTransport } from './direct';
import { createEngineTransport } from './engine';
import { setDefaultTransport } from './registry';
import { tealstreetTransport } from './tealstreet/tealstreetTransport';
import { getPrivateProxyHost, getPublicCorsProxy } from './tealstreet/transportResolution';

const mocks = vi.hoisted(() => ({ token: vi.fn(async () => 'proxy-jwt') }));
vi.mock('../accessToken', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../accessToken')>()),
  getProxyToken: mocks.token,
  captureProxyTokenProvider: () => null,
  withProxyTokenProvider: (_provider: unknown, fn: () => unknown) => fn(),
  bindProxyTokenLookup: () => () => mocks.token(),
}));
vi.mock('../utils/runtime', () => ({ isNodeOrBunRuntime: () => false }));

const KLINES = 'https://open-api.bingx.com/openApi/swap/v3/quote/klines?symbol=BTC-USDT&interval=5m&limit=500';

const makeRaw = () => ({
  webSocketHeaders: true,
  now: vi.fn(() => 42),
  request: vi.fn<Transport['request']>().mockResolvedValue({ status: 200, body: new Uint8Array([123, 125]) }),
  connect: vi.fn<Transport['connect']>(() => ({ send: vi.fn(), close: vi.fn() })),
  setTimeout: vi.fn<Transport['setTimeout']>(),
  clearTimeout: vi.fn<Transport['clearTimeout']>(),
});

/** A worker mirror's chart source: keyless, public data only, the account's forced proxy flag. */
const chartSource = (extra: Partial<ExchangeOptions> = {}): ExchangeOptions => ({
  key: '',
  secret: '',
  transport: tealstreetTransport,
  publicDataOnly: true,
  tealstreetProxy: true,
  tealstreetTunnel: true,
  ...extra,
});

const sent = async (exchange: ExchangeName, options: ExchangeOptions, method = 'GET', url = KLINES) => {
  const raw = makeRaw();
  await createEngineTransport(exchange, options, raw).request({ method, url, headers: {} });
  expect(raw.request).toHaveBeenCalledOnce();
  return raw.request.mock.calls[0][0];
};

afterEach(() => {
  setDefaultTransport(directTransport);
  mocks.token.mockClear();
});

describe('a keyless public-data engine reads through the public CORS proxy, off the trading fleet', () => {
  describe.each(['Coinbase-Authorization', 'coinbase-authorization', 'COINBASE-AUTHORIZATION'])(
    'Coinbase credential alias %s',
    (header) => {
      const url = 'https://drb.coinbase.com/api/v2/public/get_instruments';

      it('refuses an automatic public request before raw I/O', async () => {
        const raw = makeRaw();
        const routed = createEngineTransport('coinbase', chartSource(), raw);
        try {
          await expect(
            routed.request({ method: 'POST', url, headers: { [header]: 'Bearer synthetic' } }),
          ).rejects.toThrow('refused: signed request to the public proxy');
          expect(raw.request).not.toHaveBeenCalled();
        } finally {
          routed.dispose?.();
        }
      });

      it('refuses a managed public request before preparation', async () => {
        const raw = makeRaw();
        const bind = vi.fn(() => ({
          ready: () => true,
          dispatch: async () => ({ status: 200, body: new Uint8Array() }),
        }));
        const prepareHttp = vi.fn(async () => ({ bind }));
        const routed = createEngineTransport('coinbase', chartSource(), { ...raw, prepareHttp });
        try {
          await expect(
            routed.prepareHttp!({
              request: 1,
              intent: 'public',
              method: 'POST',
              url,
              headers: { [header]: 'Bearer synthetic' },
            }),
          ).rejects.toThrow('refused: signed request to the public proxy');
          expect(prepareHttp).not.toHaveBeenCalled();
          expect(raw.request).not.toHaveBeenCalled();
        } finally {
          routed.dispose?.();
        }
      });

      it('refuses a credential added after managed preparation before raw binding', async () => {
        const raw = makeRaw();
        const dispatch = vi.fn(async () => ({ status: 200, body: new Uint8Array() }));
        const bind = vi.fn(() => ({ ready: () => true, dispatch }));
        const cancel = vi.fn();
        const routed = createEngineTransport('coinbase', chartSource(), {
          ...raw,
          prepareHttp: async () => ({ bind, cancel }),
        });
        const packet = { request: 1, method: 'POST', url, headers: {} };
        try {
          const prepared = await routed.prepareHttp!({ ...packet, intent: 'public' });
          expect(() => prepared.bind({ ...packet, headers: { [header]: 'Bearer synthetic' } })).toThrow(
            'refused: signed request to the public proxy',
          );
          expect(cancel).toHaveBeenCalledOnce();
          expect(bind).not.toHaveBeenCalled();
          expect(dispatch).not.toHaveBeenCalled();
          expect(raw.request).not.toHaveBeenCalled();
        } finally {
          routed.dispose?.();
        }
      });
    },
  );

  it.each([false, true])('sends Coinbase public reads off the trading fleet (tunnel=%s)', async (tealstreetTunnel) => {
    for (const method of ['POST', 'GET']) {
      const url = `https://drb.coinbase.com/api/v2/public/${method === 'POST' ? 'get_instruments' : 'get_tradingview_chart_data?instrument_name=BTC_USDC-PERPETUAL'}`;
      const body =
        method === 'POST'
          ? '{"method":"public/get_instruments","params":{"currency":"USDC"}}'
          : undefined;
      const packet = { method, url, headers: { 'Content-Type': 'application/json' }, ...(body ? { body } : {}) };
      const raw = makeRaw();
      const routed = createEngineTransport('coinbase', chartSource({ tealstreetTunnel }), raw);
      try {
        await routed.request(packet);
        expect(raw.request).toHaveBeenCalledOnce();
        expect(raw.request.mock.calls[0][0]).toMatchObject({ ...packet, url: `${getPublicCorsProxy()}/${url}` });
        expect(mocks.token).not.toHaveBeenCalled();
      } finally {
        routed.dispose?.();
      }
    }
  });

  it.each([false, true])(
    'prepares the native managed Coinbase catalogue POST publicly (tunnel=%s)',
    async (tealstreetTunnel) => {
      const dispatch = vi.fn(async () => ({ status: 200, body: new Uint8Array() }));
      const bind = vi.fn((_packet: Parameters<Transport['request']>[0]) => ({ ready: () => true, dispatch }));
      const raw = { ...makeRaw(), prepareHttp: async () => ({ bind }) };
      const routed = createEngineTransport('coinbase', chartSource({ tealstreetTunnel }), raw);
      const packet = {
        request: 1,
        method: 'POST',
        url: 'https://drb.coinbase.com/api/v2/public/get_instruments',
        headers: { 'Content-Type': 'application/json' },
        body: '{"method":"public/get_instruments","params":{"currency":"USDC"}}',
      };
      try {
        const prepared = await routed.prepareHttp!({ ...packet, intent: 'public' });
        await prepared.bind(packet).dispatch();
        expect(bind.mock.calls[0]?.[0]).toMatchObject({ ...packet, url: `${getPublicCorsProxy()}/${packet.url}` });
        expect(dispatch).toHaveBeenCalledOnce();
        expect(mocks.token).not.toHaveBeenCalled();
      } finally {
        routed.dispose?.();
      }
    },
  );

  it('keeps direct Coinbase reads direct and refuses credentials on the explicit public route', async () => {
    const url = 'https://drb.coinbase.com/api/v2/public/get_instruments';
    expect(
      (await sent('coinbase', chartSource({ tealstreetProxy: false, tealstreetTunnel: false }), 'POST', url)).url,
    ).toBe(url);
    const fullAccount = chartSource({
      publicDataOnly: false,
      key: 'synthetic-key',
      secret: 'synthetic-secret',
      tealstreetTunnel: false,
    });
    expect((await sent('coinbase', fullAccount, 'POST', url)).url).toBe(`${getPrivateProxyHost('asia')}/${url}`);
    const raw = makeRaw();
    const routed = createEngineTransport('coinbase', chartSource(), raw);
    try {
      await expect(
        routed.request({ route: 'publicCors', method: 'POST', url, headers: { Authorization: 'Bearer synthetic' } }),
      ).rejects.toThrow('refused: signed request to the public proxy');
      expect(raw.request).not.toHaveBeenCalled();
    } finally {
      routed.dispose?.();
    }
  });

  it('sends BingX chart history through the public proxy without the proxy token', async () => {
    const request = await sent('bingx', chartSource());
    expect(request.url).toBe(`${getPublicCorsProxy()}/${KLINES}`);
    expect(Object.keys(request.headers).some((name) => name.toLowerCase() === 'authorization')).toBe(false);
    expect(mocks.token).not.toHaveBeenCalled();
  });

  it('keeps a keyed engine and a full account on the exchange proxy', async () => {
    const exchangeProxy = getPrivateProxyHost('asia');
    for (const options of [
      chartSource({ key: 'venue-key', secret: 'venue-secret' }),
      chartSource({ publicDataOnly: false }),
    ]) {
      const request = await sent('bingx', { ...options, tealstreetTunnel: false });
      expect(request.url.startsWith(`${exchangeProxy}/`), JSON.stringify(options.key)).toBe(true);
    }
  });

  it('never moves a venue with its own direct public reads onto the public proxy', async () => {
    const request = await sent('hyperliquid', chartSource(), 'GET', 'https://api.hyperliquid.xyz/info');
    expect(request.url.startsWith(`${getPublicCorsProxy()}/`)).toBe(false);
  });

  // /api/public_proxy is a host allowlist: Crypto.com and BloFin demo are not on it (403).
  it('keeps a venue or host the public proxy refuses on the exchange proxy', async () => {
    const exchangeProxy = getPrivateProxyHost('asia');
    for (const [exchange, url] of [
      ['cryptocom', 'https://api.crypto.com/exchange/v1/public/get-candlestick?instrument_name=BTCUSD-PERP'],
      ['blofin', 'https://demo-trading-openapi.blofin.com/api/v1/market/candles?instId=BTC-USDT'],
    ] as const) {
      const request = await sent(exchange, chartSource({ tealstreetTunnel: false }), 'GET', url);
      expect(request.url, exchange).toBe(`${exchangeProxy}/${url}`);
    }
    const mainnet = 'https://openapi.blofin.com/api/v1/market/candles?instId=BTC-USDT';
    expect((await sent('blofin', chartSource(), 'GET', mainnet)).url).toBe(`${getPublicCorsProxy()}/${mainnet}`);
  });

  // A signed-out page has no token for the exchange proxy, and the public proxy does not carry these hosts.
  describe.each([
    ['krakenspot', 'https://api.kraken.com/0/public/OHLC?pair=XBTUSD&interval=5'],
    ['okxdemo', 'https://openapi.okx.com/api/v5/market/candles?instId=BTC-USDT-SWAP&bar=5m'],
  ] as const)('%s, which answers browsers', (exchange, url) => {
    it('is read directly, without the proxy token, only while the engine has no key', async () => {
      for (const tealstreetTunnel of [true, false]) {
        const request = await sent(exchange, chartSource({ tealstreetTunnel }), 'GET', url);
        expect(request.url).toBe(url);
        expect(Object.keys(request.headers).some((name) => name.toLowerCase() === 'authorization')).toBe(false);
      }
      expect(mocks.token).not.toHaveBeenCalled();
      const keyed = chartSource({ key: 'venue-key', secret: 'venue-secret', tealstreetTunnel: false });
      expect((await sent(exchange, keyed, 'GET', url)).url).toBe(`${getPrivateProxyHost('asia')}/${url}`);
    });

    it('moves to the exchange proxy once the browser cannot reach it', async () => {
      const urls: string[] = [];
      const bind = vi.fn((packet: Parameters<Transport['request']>[0]) => ({
        ready: () => true,
        dispatch: async () => {
          urls.push(packet.url);
          if (packet.url === url) throw new TypeError('Failed to fetch');
          return { status: 200, body: new Uint8Array() };
        },
      }));
      const raw = { ...makeRaw(), prepareHttp: async () => ({ bind }) };
      const routed = createEngineTransport(exchange, chartSource({ tealstreetTunnel: false }), raw);
      const read = async (request: number) => {
        const packet = { request, method: 'GET', url, headers: {} };
        return (await routed.prepareHttp!({ ...packet, intent: 'public' })).bind(packet).dispatch();
      };
      try {
        await expect(read(1)).rejects.toThrow(TypeError);
        await read(2);
        expect(urls).toEqual([url, `${getPrivateProxyHost('asia')}/${url}`]);
      } finally {
        routed.dispose?.();
      }
    });
  });

  it('reads Binance spot through the public proxy without waiting for a proxy token, whatever the flags', async () => {
    const url = 'https://api.binance.com/api/v3/klines?symbol=BTCUSDT&interval=5m&limit=500';
    for (const tealstreetProxy of [true, false]) {
      const request = await sent('binancespot', chartSource({ tealstreetProxy, tealstreetTunnel: false }), 'GET', url);
      expect(request.url).toBe(`${getPublicCorsProxy()}/${url}`);
    }
    expect(mocks.token).not.toHaveBeenCalled();
  });

  // A tunnel-only account's chart source has no tunnel on MEXC or BingX (public data only), so
  // it reads through the public proxy too; only a plain direct account stays direct.
  it('moves a tunnel-only account off the trading fleet and keeps a direct account direct', async () => {
    const mexc = 'https://api.mexc.com/api/v3/klines?symbol=BTCUSDT&interval=5m&limit=500';
    for (const [exchange, url] of [
      ['mexc', mexc],
      ['bingx', KLINES],
    ] as const) {
      const tunnelOnly = await sent(exchange, chartSource({ tealstreetProxy: false }), 'GET', url);
      expect(tunnelOnly.url, exchange).toBe(`${getPublicCorsProxy()}/${url}`);
      const direct = chartSource({ tealstreetProxy: false, tealstreetTunnel: false });
      expect((await sent(exchange, direct, 'GET', url)).url, exchange).toBe(url);
    }
  });

  // BingX tunnels unless the account switches it off (usesTunnel), so an unset flag is not direct.
  it('follows the venue tunnel default when the account leaves the flag unset', async () => {
    const unset = chartSource({ tealstreetProxy: false, tealstreetTunnel: undefined });
    expect((await sent('bingx', unset)).url).toBe(`${getPublicCorsProxy()}/${KLINES}`);
    const mexc = 'https://api.mexc.com/api/v3/klines?symbol=BTCUSDT&interval=5m&limit=500';
    expect((await sent('mexc', unset, 'GET', mexc)).url).toBe(mexc);
  });

  it('routes a managed public read (the chart path) the same way', async () => {
    const dispatch = vi.fn(async () => ({ status: 200, body: new Uint8Array() }));
    const bind = vi.fn((_packet: Parameters<Transport['request']>[0]) => ({ ready: () => true, dispatch }));
    const routed = createEngineTransport('bingx', chartSource(), { ...makeRaw(), prepareHttp: async () => ({ bind }) });
    const packet = { request: 1, method: 'GET', url: KLINES, headers: {} };
    try {
      const prepared = await routed.prepareHttp!({ ...packet, intent: 'public' });
      await prepared.bind(packet).dispatch();
      expect(bind.mock.calls[0]?.[0]).toMatchObject({ url: `${getPublicCorsProxy()}/${KLINES}` });
      expect(dispatch).toHaveBeenCalledOnce();
      expect(mocks.token).not.toHaveBeenCalled();
    } finally {
      routed.dispose?.();
    }
  });

  it('still refuses a credentialed request toward the public proxy before any I/O', async () => {
    const raw = makeRaw();
    const routed = createEngineTransport('bingx', chartSource(), raw);
    await expect(
      routed.request({ method: 'GET', url: `${KLINES}&timestamp=1&signature=abc`, headers: {} }),
    ).rejects.toThrow('refused: signed request to the public proxy');
    expect(raw.request).not.toHaveBeenCalled();
  });
});
